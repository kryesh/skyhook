//! Jobs: creation, transitions, finishes with their diagnostics and images,
//! deliveries to owners, and the status rows the job fold writes.

use super::{decode::*, diagnostic, encode::*, message::image_row, *};
use std::{collections::HashMap, sync::Arc};

use serde_json::Value;

use crate::job::{ChildStatus, JobStatus};
use skyhook_base::job::JobId;
use skyhook_display::identity::{AgentId, SessionId};
use skyhook_display::{
    job::{AgentProgress, Invocation, JobSpec, Outcome, RunTiming},
    provider::protocol::visible_text,
    session::{
        EntryKind, EventRecord, Handover, Message, ModelCallOrigin, RecordSeq, RecordedRun,
        SessionEvent,
    },
};
use skyhook_media::BlobDigest;

/// A job's status row, with the records its facts start from: its creation, its
/// latest finish while its state is a finish's, the commits of its answer and queued
/// replies, and what the invocation running now launched to change; and the child its
/// launch installed.
pub(crate) struct JobRow {
    pub(crate) id: JobId,
    pub(crate) created: Arc<EventRecord>,
    pub(crate) finish: Option<Arc<EventRecord>>,
    pub(crate) child: Option<AgentId>,
    pub(crate) status: JobStatus,
    pub(crate) messages: HashMap<MessageSeq, Arc<EventRecord>>,
    pub(crate) changing: Option<Arc<EventRecord>>,
}

/// Write each job's status as the job fold leaves it, in the transaction of the
/// records that changed it.
pub(in crate::session) fn write_status(
    db: &Db,
    jobs: impl Iterator<Item = (JobId, Option<JobStatus>, JobStatus)>,
) -> DbResult<()> {
    for (job, before, status) in jobs {
        let (first_run, ended) = match status.timing {
            RunTiming::Unstarted => (None, None),
            RunTiming::Since(since) => (Some(since), None),
            RunTiming::Took { since, until } => (Some(since), Some(until)),
        };
        let child = status.child.as_ref();
        let (answer, kind) = child.and_then(|child| child.answer).unzip();
        let progress = child.map(|child| (child.progress.turns, child.progress.tool_calls));
        let (turns, tool_calls) = progress.unzip();
        db.execute(
            "INSERT INTO job_status (job, agent, root, state, terminal, invocation, background, \
               cancel_recorded, pending, first_run_millis, ended_millis, answer, answer_kind, \
               turns, tool_calls, resident, changing) \
             SELECT id, agent, root, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15 \
             FROM job WHERE id = ?1 \
             ON CONFLICT (job) DO UPDATE SET invocation = ?4, background = ?5, \
               cancel_recorded = ?6, pending = ?7, answer = ?10, answer_kind = ?11, \
               turns = ?12, tool_calls = ?13, changing = ?15",
            params![
                job,
                status.state,
                status.state.is_terminal(),
                status.invocation.number(),
                status.background,
                status.cancel_recorded,
                status.pending,
                first_run,
                ended,
                answer,
                kind,
                turns,
                tool_calls,
                status.resident,
                status.changing.map(RecordSeq::get),
            ],
        )?;
        if let Some(before) = &before {
            // Setting an indexed column rewrites its index entries even unchanged.
            if before.state != status.state || before.resident != status.resident {
                db.execute(
                    "UPDATE job_status SET state = ?2, terminal = ?3, resident = ?4 WHERE job = ?1",
                    params![
                        job,
                        status.state,
                        status.state.is_terminal(),
                        status.resident
                    ],
                )?;
            }
            if before.timing != status.timing {
                db.execute(
                    "UPDATE job_status SET first_run_millis = ?2, ended_millis = ?3 WHERE job = ?1",
                    params![job, first_run, ended],
                )?;
            }
        }
        let Some(child) = child else {
            continue;
        };
        if let Some(previous) = before.and_then(|status| status.child) {
            if previous.replies == child.replies {
                continue;
            }
            db.execute("DELETE FROM job_reply WHERE job = ?1", params![job])?;
        }
        for &(message, stamp) in &child.replies {
            db.execute(
                "INSERT INTO job_reply (job, message, stamp) VALUES (?1, ?2, ?3)",
                params![job, message, stamp],
            )?;
        }
    }
    Ok(())
}

/// The commits of a job's answer and queued replies.
fn messages(status: &JobStatus) -> impl Iterator<Item = MessageSeq> + '_ {
    let child = status.child.iter();
    let replies = child.clone().flat_map(|child| &child.replies);
    let answer = child.filter_map(|child| child.answer);
    (replies.map(|(message, _)| *message)).chain(answer.map(|(message, _)| message))
}

/// The status rows of those of `jobs` that exist, in id order.
pub(in crate::session) fn job_rows(
    db: &Db,
    session: SessionId,
    jobs: &[JobId],
    agents: Option<&HashMap<i64, AgentId>>,
) -> DbResult<Vec<JobRow>> {
    let ids = json(&jobs.iter().map(|job| job.get()).collect::<Vec<_>>())?;
    let mut replies = grouped(
        db,
        Query {
            sql: "SELECT job, message, stamp FROM job_reply \
         WHERE job IN (SELECT value FROM json_each(?1)) ORDER BY job, stamp, message",
            params: params![ids.clone()],
        },
        |_, cells| Ok((cells.read()?, u64_of(cells.integer()?))),
    )?;
    let rows = db.query(
        "SELECT s.job, j.created, (SELECT max(f.entry) FROM job_finish f WHERE f.job = s.job), \
           a.child_index, s.state, s.invocation, s.background, s.cancel_recorded, s.pending, \
           s.first_run_millis, s.ended_millis, s.answer, s.answer_kind, s.turns, s.tool_calls, \
           s.resident, s.changing \
         FROM job_status s JOIN job j ON j.id = s.job LEFT JOIN agent a ON a.owner_job = s.job \
         WHERE s.job IN (SELECT value FROM json_each(?1)) ORDER BY s.job",
        params![ids],
        |row| {
            let mut cells = Cells::of(row);
            let id = cells.integer()?;
            let created = cells.read()?;
            let finish = cells.read::<Option<RecordSeq>>()?;
            let child_index = cells.read::<Option<u32>>()?;
            let state = cells.read::<skyhook_display::job::JobState>()?;
            let (invocation, background, cancel_recorded) = cells.read()?;
            let pending = cells.read::<Option<i64>>()?.map(u64_of);
            let timing = match cells.read()? {
                (None, _) => RunTiming::Unstarted,
                (Some(since), None) => RunTiming::Since(since),
                (Some(since), Some(until)) => RunTiming::Took { since, until },
            };
            let answer = cells.read::<Option<MessageSeq>>()?.zip(cells.read()?);
            let replies = take(&mut replies, id);
            let child = match cells.read()? {
                (Some(turns), Some(tool_calls)) => Some(ChildStatus {
                    progress: AgentProgress {
                        turns: u64_of(turns),
                        tool_calls: u64_of(tool_calls),
                    },
                    answer,
                    replies,
                }),
                _ => None,
            };
            let status = JobStatus {
                state,
                invocation: Invocation::nth(invocation),
                background,
                cancel_recorded,
                pending,
                timing,
                resident: cells.read()?,
                child,
                changing: cells.read()?,
            };
            let finish = finish.filter(|_| state.is_terminal());
            Ok((job(id)?, created, finish, child_index, status))
        },
    )?;
    let mut entries = Vec::new();
    for (_, created, finish, _, status) in &rows {
        entries.extend([*created].into_iter().chain(*finish).chain(status.changing));
        entries.extend(messages(status).map(RecordSeq::from));
    }
    entries.sort_unstable();
    entries.dedup();
    let records = decode_with_agents(db, session, Entries::Only(&entries), agents)?;
    let records: HashMap<_, _> = (records.into_iter())
        .map(|record| (record.sequence, record))
        .collect();
    let record = |entry: RecordSeq| {
        (records.get(&entry).cloned())
            .ok_or_else(|| corrupt(format!("job record {entry} is missing")))
    };
    rows.into_iter()
        .map(|(id, created, finish, child, status)| {
            let created = record(created)?;
            let child = child.map(|index| created.agent.child(index));
            let messages = messages(&status)
                .filter_map(|message| Some((message, records.get(&message.into())?.clone())))
                .collect();
            Ok(JobRow {
                id,
                created,
                finish: finish.map(record).transpose()?,
                child,
                changing: status.changing.map(record).transpose()?,
                status,
                messages,
            })
        })
        .collect()
}

impl Encoder {
    pub(super) fn job(&mut self, db: &Db, entry: Entry, event: &SessionEvent) -> DbResult<()> {
        let seq = entry.seq;
        match event {
            SessionEvent::JobCreated {
                job,
                spec,
                recorded,
            } => {
                let JobSpec {
                    parent,
                    origin,
                    tool,
                    role,
                    name,
                    arguments,
                    output_schema,
                    accepts_input,
                    background,
                    location,
                } = &**spec;
                let call = origin
                    .as_ref()
                    .map(|origin| {
                        db.select_one::<(i64, String)>(
                            "SELECT c.item, c.arguments FROM tool_call c \
                             JOIN assistant_item i ON i.id = c.item \
                             JOIN message_commit m ON m.message = i.message \
                             WHERE m.entry = ?1 AND c.call_id = ?2",
                            params![origin.message, &origin.call_id],
                        )?
                        .ok_or_else(|| rejected("job origin names no committed tool call"))
                    })
                    .transpose()?;
                let arguments = json(arguments)?;
                // Equal text decodes to the same arguments, their key order included.
                let (origin, arguments) = match call {
                    Some((call, called)) if called == arguments => (Some(call), None),
                    call => (call.map(|(call, _)| call), Some(arguments)),
                };
                let output_schema = output_schema
                    .as_ref()
                    .map(|schema| self.schema_blob(db, schema))
                    .transpose()?;
                let target = self.target(db, &location.target)?;
                db.execute(
                    "INSERT INTO job (id, created, agent, parent, origin_call, tool, name, role, \
                     arguments, output_schema, accepts_input, background, location_target, \
                     location_workspace, recorded_start_millis, recorded_end_millis) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, \
                             ?15, ?16)",
                    params![
                        job.get(),
                        seq,
                        entry.agent,
                        parent.map(|parent| parent.get()),
                        origin,
                        tool,
                        name.as_ref(),
                        *role,
                        arguments,
                        output_schema,
                        *accepts_input,
                        *background,
                        target,
                        location.workspace.as_str(),
                        recorded.map(|run| run.started),
                        recorded.map(|run| run.ended),
                    ],
                )
                .map(drop)
            }
            SessionEvent::JobStateChanged { job, state } => db
                .execute(
                    "INSERT INTO job_transition (entry, job, state) VALUES (?1, ?2, ?3)",
                    params![seq, job.get(), *state],
                )
                .map(drop),
            SessionEvent::JobFinished {
                job,
                state,
                diagnostic,
                images,
                outcome,
            } => {
                use skyhook_base::process::ExitStatus::{Exited, Terminated};
                db.execute(
                    "INSERT INTO job_finish (entry, job, state) VALUES (?1, ?2, ?3)",
                    params![seq, job.get(), *state],
                )?;
                if let Some(Outcome::Exit(status)) = outcome {
                    let (Exited(value) | Terminated(value)) = *status;
                    db.execute(
                        "INSERT INTO job_exit (finish, kind, value) VALUES (?1, ?2, ?3)",
                        params![seq, status.kind(), i64::from(value)],
                    )?;
                }
                if let Some(diagnostic) = diagnostic {
                    self.diagnostic(db, seq, diagnostic)?;
                }
                for (position, image) in images.iter().enumerate() {
                    image_row(db, "job_finish_image", "finish", seq, position, image)?;
                }
                Ok(())
            }
            SessionEvent::JobCancelRequested { job } => db
                .execute(
                    "INSERT INTO job_cancel (entry, job) VALUES (?1, ?2)",
                    params![seq, job.get()],
                )
                .map(drop),
            SessionEvent::JobClaimed { job }
            | SessionEvent::JobReleased { job }
            | SessionEvent::JobMessageReleased { job }
            | SessionEvent::JobInjected { job } => delivery(db, seq, job.get(), None, None),
            SessionEvent::JobMessageDelivered {
                job,
                source,
                notification,
            } => delivery(db, seq, job.get(), *notification, Some(*source)),
            _ => unreachable!("{} is not a job event", event.kind()),
        }
    }

    /// Store each shared schema once, in its original property order.
    fn schema_blob(&mut self, db: &Db, schema: &Arc<Value>) -> DbResult<BlobDigest> {
        let address = Arc::as_ptr(schema).addr();
        if let Some((_, digest)) = self.schemas.get(&address) {
            return Ok(*digest);
        }
        let bytes = json(schema)?.into_bytes();
        let digest = BlobDigest::of(&bytes);
        insert_blob(db, digest, bytes)?;
        // Reclaim one-off identities before growing, never on the shared path.
        if self.schemas.len() == self.schemas.capacity() {
            self.schemas
                .retain(|_, (schema, _)| schema.strong_count() != 0);
        }
        self.schemas
            .insert(address, (Arc::downgrade(schema), digest));
        Ok(digest)
    }
}

/// Output schemas by digest, each decoded once and shared by every job declaring it.
#[derive(Default)]
struct Schemas(HashMap<BlobDigest, Arc<Value>>);

impl Schemas {
    fn get(&mut self, db: &Db, digest: BlobDigest) -> DbResult<Arc<Value>> {
        if let Some(schema) = self.0.get(&digest) {
            return Ok(schema.clone());
        }
        let bytes = verified_blob(db, digest)?
            .map_err(|reason| corrupt(format!("job output schema {reason}")))?;
        let schema: Arc<Value> =
            Arc::new(serde_json::from_slice(&bytes).map_err(|error| corrupt(error.to_string()))?);
        self.0.insert(digest, schema.clone());
        Ok(schema)
    }
}

fn delivery(
    db: &Db,
    seq: u64,
    job: u64,
    notification: Option<MessageSeq>,
    source: Option<MessageSeq>,
) -> DbResult<()> {
    db.execute(
        "INSERT INTO job_delivery (entry, job, notification, source) VALUES (?1, ?2, ?3, ?4)",
        params![seq, job, notification, source],
    )
    .map(drop)
}

/// The entries that created those of `jobs` the agent of row `agent` created, with
/// their creations, in id order (an id is taken by the commit that creates it).
pub(super) fn creations(
    db: &Db,
    session: SessionId,
    jobs: &[JobId],
    agent: i64,
) -> DbResult<Vec<(RecordSeq, SessionEvent)>> {
    let jobs: Vec<_> = jobs.iter().map(|job| job.get()).collect();
    let entries = db.select::<RecordSeq>(
        // Driven by the jobs: by the agent, the planner walks its whole history.
        "SELECT j.created FROM job j CROSS JOIN entry e ON e.seq = j.created \
         WHERE j.id IN (SELECT value FROM json_each(?1)) AND e.agent = ?2",
        params![json(&jobs)?, agent],
    )?;
    let records = decode_records(db, session, Entries::Only(&entries))?;
    Ok((records.iter())
        .map(|record| (record.sequence, record.event.clone()))
        .collect())
}

/// Selects `$columns` then the arguments job `j` was created with, from `j` joined to its
/// origin call `c` and `$from`: a job keeps no copy of its call's arguments unless they
/// were repaired.
macro_rules! created {
    ($columns:literal, $from:literal) => {
        concat!(
            "SELECT ",
            $columns,
            ", coalesce(j.arguments, c.arguments) \
             FROM job j LEFT JOIN tool_call c ON c.item = j.origin_call ",
            $from
        )
    };
}

/// The jobs each compaction in scope handed over, in its order: the view journaled
/// with it and the arguments the job was created with.
pub(super) fn handover(events: &Events) -> DbResult<HashMap<i64, Vec<Handover>>> {
    let handed = created!(
        "h.compaction, h.view",
        "JOIN compaction_handover h ON h.job = j.id {scope} ORDER BY h.compaction, h.position"
    );
    grouped(
        events.db,
        events.scoped(handed, "h.compaction"),
        |_, cells| {
            Ok(Handover {
                view: parse_json(cells.text()?)?,
                arguments: parse_json(cells.text()?)?,
            })
        },
    )
}

fn prompt(arguments: &str) -> DbResult<String> {
    let launch: crate::agent::Brief = serde_json::from_str(arguments)
        .map_err(|error| corrupt(format!("agent job arguments: {error}")))?;
    Ok(launch.prompt)
}

/// Project each job's launch brief in `db`'s snapshot. Results follow `jobs`, with
/// `None` for jobs that did not launch a child. Only the projections are retained.
pub fn agent_job_briefs<T>(
    db: &Db,
    jobs: &[JobId],
    project: impl Fn(&str) -> T,
) -> DbResult<Vec<Option<T>>> {
    let mut briefs = Vec::with_capacity(jobs.len());
    briefs.resize_with(jobs.len(), || None);
    db.scan(
        created!(
            "i.key",
            "JOIN json_each(?1) i ON i.value = j.id WHERE j.role = 'agent'"
        ),
        params![json(&jobs)?],
        |row| -> DbResult<_> {
            let mut cells = Cells::of(row);
            let index = cells.read::<usize>()?;
            briefs[index] = Some(project(&prompt(cells.text()?)?));
            Ok(std::ops::ControlFlow::Continue(()))
        },
    )?;
    Ok(briefs)
}

/// `job`'s brief, and its latest run that saved output, when it launched a child agent,
/// read in `db`'s snapshot of the journal; none for another job.
pub(in crate::session) fn agent_job(
    db: &Db,
    job: JobId,
) -> DbResult<Option<(String, Option<crate::job::Run>)>> {
    let Some((generation, prompt)) = db.query_row(
        created!(
            "(SELECT max(generation) FROM job_output WHERE job = j.id)",
            "WHERE j.id = ?1 AND j.role = 'agent'"
        ),
        params![job],
        |row| {
            let mut cells = Cells::of(row);
            Ok((cells.read::<Option<u32>>()?, prompt(cells.text()?)?))
        },
    )?
    else {
        return Ok(None);
    };
    let run = generation.map(|generation| crate::job::Run(job, Invocation::nth(generation)));
    Ok(Some((prompt, run)))
}

/// What child job `job` told its owner, in the order it was delivered, each with when
/// the child committed it.
pub(in crate::session) fn replies(
    db: &Db,
    session: SessionId,
    job: JobId,
) -> DbResult<Vec<(i64, skyhook_display::job::AgentMessage)>> {
    let rows = db.select::<(RecordSeq, i64, _)>(
        "SELECT d.source, s.created_millis, j.name FROM job_delivery d \
         JOIN entry s ON s.seq = d.source JOIN job j ON j.id = d.job \
         WHERE d.job = ?1 AND d.source IS NOT NULL ORDER BY d.entry",
        params![job],
    )?;
    let sources: Vec<_> = rows.iter().map(|(source, ..)| *source).collect();
    let records = decode_records(db, session, Entries::Only(&sources))?;
    let texts: HashMap<_, _> = (records.iter())
        .filter_map(|record| match &record.event {
            SessionEvent::MessageCommitted {
                message: Message::Assistant(items),
            } => Some((record.sequence, visible_text(items))),
            _ => None,
        })
        .collect();
    (rows.into_iter())
        .map(|(source, at, name)| {
            let text = texts.get(&source).cloned();
            let text = text.ok_or_else(|| corrupt("a delivered reply is no assistant message"))?;
            let message = skyhook_display::job::AgentMessage {
                id: job,
                name,
                message: source.message(),
                text,
            };
            Ok((at, message))
        })
        .collect()
}

/// Job creations, transitions, finishes and deliveries.
pub(super) fn events(events: &mut Events) -> DbResult<()> {
    let db = events.db;
    let mut schemas = Schemas::default();
    let creations = created!(
        "j.created, j.id, j.parent, j.origin_call, m.entry, c.call_id, j.tool, j.name, j.role, \
         j.output_schema, j.accepts_input, j.background, t.name, j.location_workspace, \
         j.recorded_start_millis, j.recorded_end_millis",
        "JOIN target t ON t.id = j.location_target \
         LEFT JOIN assistant_item i ON i.id = c.item \
         LEFT JOIN message_commit m ON m.message = i.message {scope}"
    );
    events.load(creations, "j.created", |_, cells| {
        let (job, parent) = cells.read()?;
        let origin = match (cells.read::<Option<i64>>()?, cells.read()?, cells.read()?) {
            (None, _, _) => None,
            (Some(_), Some(message), Some(call_id)) => Some(ModelCallOrigin { message, call_id }),
            _ => return Err(corrupt("job origin call is not committed")),
        };
        let (tool, name, role) = cells.read()?;
        let output_schema = cells
            .read::<Option<BlobDigest>>()?
            .map(|digest| schemas.get(db, digest))
            .transpose()?;
        let (accepts_input, background, location) = cells.read()?;
        let recorded = cells
            .read::<Option<i64>>()?
            .zip(cells.read()?)
            .map(|(started, ended)| RecordedRun { started, ended });
        let spec = JobSpec {
            parent,
            origin,
            tool,
            name,
            role,
            output_schema,
            accepts_input,
            background,
            location,
            arguments: parse_json(cells.text()?)?,
        };
        Ok(SessionEvent::JobCreated {
            job,
            spec: Arc::new(spec),
            recorded,
        })
    })?;
    let transitions = "SELECT entry, job, state FROM job_transition {scope}";
    events.load(transitions, "entry", |_, cells| {
        Ok(SessionEvent::JobStateChanged {
            job: cells.read()?,
            state: cells.read()?,
        })
    })?;
    let diagnostics = diagnostic::load(events)?;
    let images = grouped(
        db,
        events.scoped(
            "SELECT f.finish, f.blob, length(b.bytes), f.format, f.file FROM job_finish_image f \
             JOIN blob b ON b.sha256 = f.blob {scope} ORDER BY f.finish, f.position",
            "f.finish",
        ),
        |_, cells| cells.read(),
    )?;
    let finishes = "SELECT f.entry, f.job, f.state, x.kind, x.value FROM job_finish f \
        LEFT JOIN job_exit x ON x.finish = f.entry {scope}";
    events.load(finishes, "f.entry", |seq, cells| {
        use skyhook_base::process::{ExitKind, ExitStatus};
        let (job, state) = cells.read()?;
        let exit = cells.read::<Option<ExitKind>>()?;
        let outcome = exit
            .map(|kind| {
                let value = cells.read::<i32>()?;
                Ok::<_, DbError>(Outcome::Exit(match kind {
                    ExitKind::Exited => ExitStatus::Exited(value),
                    ExitKind::Terminated => ExitStatus::Terminated(value),
                }))
            })
            .transpose()?;
        Ok(SessionEvent::JobFinished {
            job,
            state,
            diagnostic: diagnostics.get(&seq).cloned(),
            images: images.get(&seq).cloned().unwrap_or_default(),
            outcome,
        })
    })?;
    events.load(
        "SELECT entry, job FROM job_cancel {scope}",
        "entry",
        |_, cells| {
            let job = cells.read()?;
            Ok(SessionEvent::JobCancelRequested { job })
        },
    )?;
    events.load(
        "SELECT d.entry, e.kind, d.job, d.notification, d.source FROM job_delivery d \
         JOIN entry e ON e.seq = d.entry {scope}",
        "d.entry",
        |_, cells| {
            let (kind, job) = cells.read()?;
            Ok(match kind {
                EntryKind::JobClaimed => SessionEvent::JobClaimed { job },
                EntryKind::JobReleased => SessionEvent::JobReleased { job },
                EntryKind::JobMessageReleased => SessionEvent::JobMessageReleased { job },
                EntryKind::JobInjected => SessionEvent::JobInjected { job },
                EntryKind::JobMessageDelivered => SessionEvent::JobMessageDelivered {
                    job,
                    notification: cells.read()?,
                    source: cells
                        .read::<Option<MessageSeq>>()?
                        .ok_or_else(|| corrupt("message delivery has no source"))?,
                },
                kind => return Err(corrupt(format!("{kind} entry has a delivery row"))),
            })
        },
    )
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::{
        job::Run,
        session::{
            Command, CoreState, Plan, SessionError,
            db::OutputRows,
            tests::{attempt, job_created, profile, requested},
        },
        tests::TestRuntime,
    };
    use skyhook_display::job::JobRole;
    use skyhook_display::{
        job::{Invocation, JobEnd, JobTransition},
        provider::protocol::{AssistantItem, ToolCall},
        session::{Message, ModelPurpose},
    };
    use skyhook_tools::output::Presented;

    #[test]
    fn jobs_preserve_schema_order_across_rollback_without_retaining_call_schemas() {
        let mut fixture = crate::session::db::tests::Fixture::new();
        let root = fixture.start(".");
        let created = |id, schema| {
            let spec = JobSpec {
                output_schema: Some(schema),
                ..crate::tests::job_spec("read")
            };
            SessionEvent::job_created(JobId::new(id).unwrap(), Arc::new(spec))
        };
        let shared = Arc::new(json!({"properties": {"a": {}, "b": {}}}));
        let other = Arc::new(json!({"properties": {"b": {}, "a": {}}}));
        let expected = [shared.to_string(), other.to_string(), shared.to_string()];
        let released = Arc::downgrade(&other);
        fixture.one(root.clone(), created(1, shared.clone()));
        // The duplicate job rolls back the first write of `other`.
        fixture.reject(root.clone(), created(1, other.clone()));
        fixture.one(root.clone(), created(2, other));
        fixture.one(root, created(3, shared));
        fixture.records.clear();
        assert!(released.upgrade().is_none());
        let schemas: Vec<_> = fixture
            .decode()
            .unwrap()
            .iter()
            .filter_map(|record| {
                let SessionEvent::JobCreated { spec, .. } = &record.event else {
                    return None;
                };
                Some(spec.output_schema.as_ref().unwrap().to_string())
            })
            .collect();
        assert_eq!(schemas, expected);
    }

    /// An agent job yields the brief it was launched with, whether its model call or
    /// itself holds its arguments with whatever envelope they carry, and its latest run that
    /// saved output; another job yields none.
    #[tokio::test]
    async fn an_agent_jobs_brief_and_latest_run_are_read_from_the_journal() {
        let TestRuntime {
            root: _root,
            store,
            agent,
            ..
        } = TestRuntime::new().await;
        let append = async |event| store.append(agent.clone(), event).await.unwrap().sequence;
        let context = crate::tests::model_context(ModelPurpose::Agent, profile());
        let context = append(SessionEvent::ModelContext { context }).await;
        let request = append(requested(context)).await.request();
        append(attempt(request, 1)).await;
        let launch = json!({"prompt": "child request", "depth": 0, "name": "child-1", "bg": false});
        let call = ToolCall::new("call", "agent", launch.clone()).unwrap();
        let message = Message::Assistant(vec![AssistantItem::tool_call("item", 0, call)]);
        let message = append(SessionEvent::MessageCommitted { message }).await;
        let [called, scripted, script] = [1, 2, 3].map(|id| JobId::new(id).unwrap());
        let mut created = job_created(called, JobRole::Agent);
        if let SessionEvent::JobCreated { spec, .. } = &mut created {
            let spec = Arc::make_mut(spec);
            spec.origin = Some(ModelCallOrigin {
                message: message.message(),
                call_id: "call".into(),
            });
            spec.arguments = launch;
        }
        append(created).await;
        let mut created = job_created(scripted, JobRole::Agent);
        if let SessionEvent::JobCreated { spec, .. } = &mut created {
            Arc::make_mut(spec).arguments = json!({"prompt": "script request"});
        }
        append(created).await;
        append(job_created(script, JobRole::Script)).await;
        let finish = async |generation, reply: &str| {
            let rows = OutputRows {
                run: Run(called, Invocation::nth(generation)),
                result: Some(json!({ "reply": reply }).to_string()),
                captures_complete: true,
                inspection: false,
                fields: Vec::new(),
                staged: Vec::new(),
                files: Vec::new(),
                presented: Presented::new(),
            };
            let finished = SessionEvent::JobFinished {
                job: called,
                state: JobEnd::Completed,
                diagnostic: None,
                images: Vec::new(),
                outcome: None,
            };
            let entries = vec![(agent.clone(), finished)];
            let plan =
                |_: &CoreState| Ok::<_, SessionError>(Plan::journal(entries).saving([Ok(rows)]));
            store.commit(Command::Journal, plan).await.unwrap();
        };
        finish(0, "first").await;
        append(SessionEvent::JobStateChanged {
            job: called,
            state: JobTransition::Running,
        })
        .await;
        finish(1, "done").await;
        let read = |job| {
            let read = store.test_read(|db| agent_job(db, job)).unwrap();
            read.map(|(prompt, run)| (prompt, run.map(Run::key)))
        };
        assert_eq!(read(called), Some(("child request".into(), Some((1, 1)))));
        assert_eq!(read(scripted), Some(("script request".into(), None)));
        assert_eq!(read(script), None);
        let jobs = [scripted, script, called, scripted];
        let briefs = store
            .test_read(|db| agent_job_briefs(db, &jobs, str::to_owned))
            .unwrap();
        assert_eq!(
            briefs.iter().map(Option::as_deref).collect::<Vec<_>>(),
            [
                Some("script request"),
                None,
                Some("child request"),
                Some("script request")
            ]
        );
    }
}
