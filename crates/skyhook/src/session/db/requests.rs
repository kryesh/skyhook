//! Model requests, their attempts and outcomes, turn failures, compaction, and the
//! state rows the request fold writes.

use std::{
    collections::{BTreeMap, HashMap},
    num::NonZeroU64,
};

use super::{decode::*, encode::*, message::Messages, pages::sorted_keys, *};
use crate::db::failure_at;
use skyhook_display::identity::AgentId;
use skyhook_display::session::ResponseOutcome;
use skyhook_display::{RequestAt, RequestColumn};
use skyhook_display::{
    provider::protocol::{ItemKind, ReasoningSpan, Usage},
    session::{
        AttemptFailure, AttemptRef, CompactionCheckpoint, CompactionFailure, CompactionFault,
        CompactionTrigger, CompletedOutcome, Failure, FailureKind, FailureRun, FaultKind,
        MessageRole, ProfileSnapshot, RequestNumber, RequestPhase, RequestRecord, RequestRow,
        RequestSeq, RetryDelay, SessionEvent, SortedPage, TodoItem, requests::PhaseKind,
    },
};

impl Encoder {
    /// Write each request's row as the request fold leaves it, in the transaction of
    /// the records that changed it.
    pub(super) fn write_requests(
        &mut self,
        db: &Db,
        requests: &BTreeMap<RequestSeq, RequestRecord>,
    ) -> DbResult<()> {
        for (request, record) in requests {
            write_request(db, *request, record, self.agent(db, &record.agent)?)?;
        }
        Ok(())
    }
}

/// Write `request`'s row in place. Each column a list of requests sorts on is set only
/// where its value moved, so only the indexes of what moved are written: how long it
/// took moves only with its phase, and its phase with the columns the row's rules tie to
/// it, so each statement leaves a row those rules admit.
fn write_request(db: &Db, request: RequestSeq, record: &RequestRecord, agent: i64) -> DbResult<()> {
    let phase = &record.phase;
    let (message, reported) = match phase {
        RequestPhase::Open { message, usage, .. } => (*message, *usage),
        RequestPhase::Completed { reply, usage, .. } => (*reply, *usage),
        RequestPhase::Requested
        | RequestPhase::Retrying { .. }
        | RequestPhase::Failed { .. }
        | RequestPhase::Interrupted { .. } => (None, None),
    };
    let (usage, counts) = (record.usage, reported.unwrap_or_default());
    let (kind, took) = (phase.kind(), record.took_millis());
    let tied = || {
        params![
            phase.last_attempt(),
            message,
            reported.is_some(),
            counts.input_tokens,
            counts.cached_input_tokens,
            counts.cache_write_input_tokens,
            counts.output_tokens
        ]
    };
    let mut moved = params![request, kind, took];
    moved.extend(tied());
    db.execute(
        "UPDATE request_state SET phase = ?2, took_millis = ?3, attempt = ?4, message = ?5, \
           reported = ?6, reported_input_tokens = ?7, reported_cached_input_tokens = ?8, \
           reported_cache_write_input_tokens = ?9, reported_output_tokens = ?10 \
         WHERE request = ?1 AND took_millis IS NOT ?3",
        moved,
    )?;
    let mut moved = params![request, kind];
    moved.extend(tied());
    db.execute(
        "UPDATE request_state SET phase = ?2, attempt = ?3, message = ?4, reported = ?5, \
           reported_input_tokens = ?6, reported_cached_input_tokens = ?7, \
           reported_cache_write_input_tokens = ?8, reported_output_tokens = ?9 \
         WHERE request = ?1 AND phase IS NOT ?2",
        moved,
    )?;
    let mut row = params![
        request,
        agent,
        record.number.0.get(),
        kind,
        record.phased,
        record.attempts,
        usage.input_tokens,
        usage.cached_input_tokens,
        usage.cache_write_input_tokens,
        usage.output_tokens,
        took
    ];
    row.extend(tied());
    db.execute(
        "INSERT INTO request_state (request, agent, number, phase, phased, attempts, \
           input_tokens, cached_input_tokens, cache_write_input_tokens, output_tokens, \
           took_millis, attempt, message, reported, reported_input_tokens, \
           reported_cached_input_tokens, reported_cache_write_input_tokens, \
           reported_output_tokens) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, \
           ?18) \
         ON CONFLICT (request) DO UPDATE SET phased = ?5, cached_input_tokens = ?8, \
           cache_write_input_tokens = ?9, attempt = ?12, message = ?13, reported = ?14, \
           reported_input_tokens = ?15, reported_cached_input_tokens = ?16, \
           reported_cache_write_input_tokens = ?17, reported_output_tokens = ?18",
        row,
    )?;
    let sorted = [
        (
            "UPDATE request_state SET attempts = ?2 WHERE request = ?1 AND attempts IS NOT ?2",
            params![request, record.attempts],
        ),
        (
            "UPDATE request_state SET input_tokens = ?2 \
             WHERE request = ?1 AND input_tokens IS NOT ?2",
            params![request, usage.input_tokens],
        ),
        (
            "UPDATE request_state SET output_tokens = ?2 \
             WHERE request = ?1 AND output_tokens IS NOT ?2",
            params![request, usage.output_tokens],
        ),
    ];
    for (sql, params) in sorted {
        db.execute(sql, params)?;
    }
    Ok(())
}

/// The usage counts selected from column `at` on.
pub(super) fn usage_at(row: &Row, at: i32) -> DbResult<Usage> {
    Ok(Usage {
        input_tokens: row.get(at)?,
        cached_input_tokens: row.get(at + 1)?,
        cache_write_input_tokens: row.get(at + 2)?,
        output_tokens: row.get(at + 3)?,
    })
}

/// What a row's open or completed attempt reported, selected as `reported` and its
/// counts from column `at` on.
pub(super) fn reported_at(row: &Row, at: i32) -> DbResult<Option<Usage>> {
    let reported = row.get::<bool>(at)?;
    reported.then(|| usage_at(row, at + 1)).transpose()
}

/// Requests' rows `s`, each with its requesting entry `e`, filtered by `$filter`, as
/// [`request_record`] reads them. The mode an agent made a request in is its latest
/// mode entry at or before it. Merge the two ordered `entry_agent_kind` scans:
/// `kind IN (...)` sorts all earlier switches again for every request.
macro_rules! request_rows {
    ($filter:literal) => {
        concat!(
            "SELECT e.seq, e.created_millis, r.context, c.purpose, c.profile, r.history_through, \
               s.phase, s.phased, p.created_millis, s.attempts, s.attempt, s.message, \
               f.failure, f.provider, f.detail, f.retry_millis, x.fault, x.detail, \
               s.input_tokens, s.cached_input_tokens, s.cache_write_input_tokens, \
               s.output_tokens, s.reported, s.reported_input_tokens, \
               s.reported_cached_input_tokens, s.reported_cache_write_input_tokens, \
               s.reported_output_tokens, e.agent, s.number, \
               (SELECT mode_name FROM ( \
                  SELECT m.mode_name, me.seq FROM entry me JOIN agent_mode m ON m.entry = me.seq \
                  WHERE me.agent = e.agent AND me.kind = 'agent_started' AND me.seq <= e.seq \
                  UNION ALL \
                  SELECT m.mode_name, me.seq FROM entry me JOIN agent_mode m ON m.entry = me.seq \
                  WHERE me.agent = e.agent AND me.kind = 'mode_changed' AND me.seq <= e.seq \
                  ORDER BY seq DESC LIMIT 1)) \
             FROM entry e JOIN request_state s ON s.request = e.seq \
             JOIN model_request r ON r.entry = e.seq JOIN model_context c ON c.entry = r.context \
             JOIN entry p ON p.seq = s.phased LEFT JOIN failure f ON f.entry = s.phased \
             LEFT JOIN compaction_failure x ON x.entry = s.phased ",
            $filter
        )
    };
}

/// Up to `limit` of `agent`'s requests at `sorted`'s page, in its order, as the request
/// fold leaves them.
pub(in crate::session) fn requests(
    db: &Db,
    agent: &AgentId,
    sorted: SortedPage<RequestColumn, RequestAt>,
    limit: usize,
) -> DbResult<(Vec<RequestRow>, Option<RequestAt>)> {
    let Some(row) = agent_row(db, agent)? else {
        return Ok((Vec::new(), None));
    };
    let (keys, next) = sorted_keys(db, row, sorted, limit)?;
    let seqs: Vec<RecordSeq> = keys.iter().map(|&request| request.into()).collect();
    let mut read = requests_at(db, agent, &seqs)?;
    let rows = keys
        .into_iter()
        .map(|request| {
            let record = read.remove(&request);
            Ok((
                request,
                record.ok_or_else(|| corrupt("a listed request has no row"))?,
            ))
        })
        .collect::<DbResult<_>>()?;
    Ok((rows, next))
}

/// `agent`'s requests at `requests`, as the request fold leaves them.
pub(super) fn requests_at(
    db: &Db,
    agent: &AgentId,
    requests: &[RecordSeq],
) -> DbResult<BTreeMap<RequestSeq, RequestRecord>> {
    if requests.is_empty() {
        return Ok(BTreeMap::new());
    }
    let ids = json(&requests)?;
    let profiles = contract::profiles_for(
        db,
        &Scope::Only(ids.clone()),
        message::Owner::Related(
            "WHERE p.id IN (SELECT c.profile FROM model_request r \
             JOIN model_context c ON c.entry = r.context WHERE r.entry {keys})",
        ),
    )?;
    let sql = request_rows!("WHERE e.seq IN (SELECT value FROM json_each(?1))");
    let mut rows = db.query(sql, params![&ids], |row| {
        request_record(row, agent, &profiles)
    })?;
    retried(db, &mut rows, ids)?;
    Ok(rows.into_iter().collect())
}

/// Which request of each agent its state row names.
#[derive(Clone, Copy)]
pub(super) enum Named {
    Latest,
    /// A gauge still showing a request other than the latest.
    OtherGauge,
}

/// The request of each agent `agents` names by row that its state row names `which`,
/// as the request fold leaves it.
pub(super) fn named_requests(
    db: &Db,
    agents: &HashMap<i64, AgentId>,
    profiles: &HashMap<i64, ProfileSnapshot>,
    which: Named,
) -> DbResult<Vec<(RequestSeq, RequestRecord)>> {
    let sql = match which {
        Named::Latest => request_rows!("JOIN agent_state g ON g.request = e.seq"),
        Named::OtherGauge => {
            request_rows!("JOIN agent_state g ON g.gauged = e.seq WHERE g.gauged IS NOT g.request")
        }
    };
    let mut requests = db.query(sql, Vec::new(), |row| {
        let agent = agents.get(&row.get::<i64>(27)?);
        let agent = agent.ok_or_else(|| corrupt("a request names no agent"))?;
        request_record(row, agent, profiles)
    })?;
    let ids: Vec<_> = requests.iter().map(|(request, _)| *request).collect();
    retried(db, &mut requests, json(&ids)?)?;
    Ok(requests)
}

/// Read each of `records`' retried runs from their rows.
fn retried(db: &Db, records: &mut [(RequestSeq, RequestRecord)], ids: String) -> DbResult<()> {
    let mut records: HashMap<_, _> = (records.iter_mut())
        .map(|(request, record)| (*request, record))
        .collect();
    if records.is_empty() {
        return Ok(());
    }
    // Each run's attempts in order, its first carrying the run's failure.
    db.scan(
        "SELECT r.request, r.first, r.last, a.attempt, f.failure, f.provider, f.detail, \
           f.retry_millis \
         FROM retried_run r \
         JOIN model_attempt a ON a.request = r.request AND a.attempt BETWEEN r.first AND r.last \
         JOIN attempt_outcome o ON o.attempt = a.entry JOIN failure f ON f.entry = o.entry \
         WHERE r.request IN (SELECT value FROM json_each(?1)) \
         ORDER BY r.request, r.first, a.attempt",
        params![ids],
        |row| {
            let request = sequence(row.get(0)?).request();
            let (first, attempt) = (row.get::<u64>(1)?, row.get::<u64>(3)?);
            let delay = row.get::<Option<u64>>(7)?;
            let delay = delay.ok_or_else(|| corrupt("a retried attempt names no delay"))?;
            let delay = RetryDelay::from(std::time::Duration::from_millis(delay));
            let record = records
                .get_mut(&request)
                .ok_or_else(|| corrupt("a run names no request"))?;
            if attempt == first {
                let Failure::Provider(message, kind) = failure_at(row, 4)? else {
                    return Err(corrupt("only a model's provider failure retries"));
                };
                record.retried.push(FailureRun {
                    failure: kind.error(message),
                    first,
                    last: row.get(2)?,
                    delays: Vec::new(),
                });
            }
            let run = record
                .retried
                .last_mut()
                .ok_or_else(|| corrupt("a run's attempt precedes its first"))?;
            run.delays.push(delay);
            Ok(std::ops::ControlFlow::Continue(()))
        },
    )
}

/// A request of `agent` selected by [`request_rows`].
fn request_record(
    row: &Row,
    agent: &AgentId,
    profiles: &HashMap<i64, ProfileSnapshot>,
) -> DbResult<(RequestSeq, RequestRecord)> {
    let unlike = || corrupt("a request's row does not match its phase");
    let (attempt, at) = (row.get::<Option<u64>>(10)?, row.get::<i64>(8)?);
    let reported = reported_at(row, 22)?;
    let failure = || match optional_enum_column::<FailureKind>(row, 12)? {
        Some(_) => Ok(failure_at(row, 12)?.into()),
        None => fault_at(row, 16).map(Into::into),
    };
    let phase = match enum_column(row, 6)? {
        PhaseKind::Requested => RequestPhase::Requested,
        PhaseKind::Open => RequestPhase::Open {
            attempt: attempt.ok_or_else(unlike)?,
            message: message_at(row, 11)?,
            usage: reported,
        },
        PhaseKind::Retrying => match (failure_at(row, 12)?, row.get::<Option<u64>>(15)?) {
            (Failure::Provider(message, kind), Some(delay)) => RequestPhase::Retrying {
                attempt: attempt.ok_or_else(unlike)?,
                failure: kind.error(message),
                due: at.saturating_add_unsigned(delay),
            },
            _ => return Err(unlike()),
        },
        PhaseKind::Failed => RequestPhase::Failed {
            attempt,
            failure: failure()?,
            at,
        },
        PhaseKind::Interrupted => RequestPhase::Interrupted { attempt, at },
        PhaseKind::Completed => RequestPhase::Completed {
            attempt: attempt.ok_or_else(unlike)?,
            at,
            usage: reported,
            reply: message_at(row, 11)?,
        },
    };
    let profile = profiles.get(&row.get(4)?);
    let number = NonZeroU64::new(row.get(28)?).ok_or_else(|| corrupt("a request is numbered 0"))?;
    let record = RequestRecord {
        agent: agent.clone(),
        number: RequestNumber(number),
        context: sequence(row.get(2)?),
        purpose: enum_column(row, 3)?,
        profile: profile
            .cloned()
            .ok_or_else(|| corrupt("a context names no profile"))?,
        mode: row
            .get::<Option<String>>(29)?
            .map(|mode| mode.parse())
            .transpose()
            .map_err(|_| corrupt("a request's mode is not a mode name"))?,
        through: message_at(row, 5)?,
        requested_millis: row.get(1)?,
        attempts: row.get(9)?,
        usage: usage_at(row, 18)?,
        retried: Vec::new(),
        phase,
        phased: sequence(row.get(7)?),
    };
    Ok((sequence(row.get(0)?).request(), record))
}

impl Encoder {
    pub(super) fn request(&mut self, db: &Db, entry: Entry, event: &SessionEvent) -> DbResult<()> {
        let seq = entry.seq;
        match event {
            SessionEvent::ModelRequested {
                context,
                checkpoint,
                through,
                from,
                tail,
                history_lifetime,
            } => {
                db.execute(
                    "INSERT INTO model_request (entry, context, checkpoint, history_through, \
                     history_from, history_lifetime) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![
                        seq,
                        *context,
                        *checkpoint,
                        *through,
                        *from,
                        *history_lifetime
                    ],
                )?;
                for (position, message) in tail.iter().enumerate() {
                    let message = self.message(db, message)?;
                    db.execute(
                        "INSERT INTO model_request_tail (request, position, message) \
                         VALUES (?1, ?2, ?3)",
                        params![seq, position, message],
                    )?;
                }
                Ok(())
            }
            SessionEvent::Compaction { checkpoint } => self.compaction(db, seq, checkpoint),
            SessionEvent::ModelAttemptStarted(attempt) => db
                .execute(
                    "INSERT INTO model_attempt (entry, request, attempt) VALUES (?1, ?2, ?3)",
                    params![seq, attempt.request, attempt.attempt],
                )
                .map(drop),
            SessionEvent::ModelFailed { attempt, failure } => {
                outcome(db, seq, *attempt)?;
                let retry = match failure {
                    AttemptFailure::Final(_) => None,
                    AttemptFailure::Retrying { delay, .. } => Some(delay.millis()),
                };
                self::failure(db, seq, &failure.failure(), retry)
            }
            SessionEvent::AgentFailed { failure } => self::failure(db, seq, failure, None),
            SessionEvent::ModelAttemptInterrupted(attempt) => outcome(db, seq, *attempt),
            SessionEvent::ResponseCompleted {
                attempt,
                message,
                outcome: ended,
                reasoning,
            } => {
                outcome(db, seq, *attempt)?;
                let cut_reason = match ended {
                    CompletedOutcome::Cut(reason) => Some(*reason),
                    CompletedOutcome::Answer | CompletedOutcome::ToolUse => None,
                };
                let message = db
                    .query_row(
                        "SELECT c.message FROM message_commit c \
                         JOIN message m ON m.id = c.message \
                         WHERE c.entry = ?1 AND m.role = ?2",
                        params![*message, MessageRole::Assistant],
                        |row| Ok(row.get::<i64>(0)?),
                    )?
                    .ok_or_else(|| rejected("response message is not a committed message"))?;
                db.execute(
                    "INSERT INTO model_response (entry, message, outcome, cut_reason) \
                     VALUES (?1, ?2, ?3, ?4)",
                    params![seq, message, ended.kind(), cut_reason],
                )?;
                for span in reasoning {
                    let timed = db.execute(
                        "INSERT INTO reasoning_span (item, began, ended) \
                         SELECT id, ?3, ?4 FROM assistant_item \
                         WHERE message = ?1 AND provider_id = ?2 AND kind = ?5",
                        params![
                            message,
                            span.item.as_str(),
                            span.began,
                            span.ended,
                            ItemKind::Reasoning
                        ],
                    )?;
                    if timed == 0 {
                        return Err(rejected("a reasoning span names no reasoning item"));
                    }
                }
                Ok(())
            }
            SessionEvent::CompactionFailed { failure, error } => {
                compaction_failure(db, seq, failure, error)
            }
            SessionEvent::Usage { request, usage } => db
                .execute(
                    "INSERT INTO usage (entry, request, input_tokens, cached_input_tokens, \
                     cache_write_input_tokens, output_tokens) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![
                        seq,
                        *request,
                        usage.input_tokens,
                        usage.cached_input_tokens,
                        usage.cache_write_input_tokens,
                        usage.output_tokens
                    ],
                )
                .map(drop),
            _ => unreachable!("{} is not a request event", event.kind()),
        }
    }

    fn compaction(&mut self, db: &Db, seq: u64, checkpoint: &CompactionCheckpoint) -> DbResult<()> {
        let message = self.message(db, &checkpoint.message)?;
        outcome(db, seq, checkpoint.attempt)?;
        db.execute(
            "INSERT INTO compaction (entry, frontier, message, reported_tokens) \
             VALUES (?1, ?2, ?3, ?4)",
            params![
                seq,
                checkpoint.frontier,
                message,
                match checkpoint.trigger {
                    CompactionTrigger::Occupancy(tokens) => Some(tokens),
                    CompactionTrigger::Overflow => None,
                }
            ],
        )?;
        for source in &checkpoint.retained {
            db.execute(
                "INSERT INTO compaction_retained (compaction, source) VALUES (?1, ?2)",
                params![seq, *source],
            )?;
        }
        super::message::todos(db, "todo_item", "entry", seq, &checkpoint.todos)
    }
}

fn failure(db: &Db, seq: u64, failure: &Failure, retry_millis: Option<u64>) -> DbResult<()> {
    let (kind, provider, detail) = crate::db::failure_cells(failure);
    db.execute(
        "INSERT INTO failure (entry, failure, detail, provider, retry_millis) \
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![seq, kind, detail, provider, retry_millis],
    )
    .map(drop)
}

/// A compaction fault selected as (fault, detail) from column `at`.
fn fault_at(row: &Row, at: i32) -> DbResult<CompactionFault> {
    let fault = match (enum_column(row, at)?, row.get::<Option<String>>(at + 1)?) {
        (FaultKind::Truncated, None) => Some(CompactionFault::Truncated),
        (FaultKind::ToolCall, None) => Some(CompactionFault::ToolCall),
        (FaultKind::Continuation, Some(detail)) => Some(CompactionFault::Continuation(detail)),
        (FaultKind::UnknownJob, None) => Some(CompactionFault::UnknownJob),
        (FaultKind::HandoverOutput, None) => Some(CompactionFault::HandoverOutput),
        (FaultKind::Checkpoint, Some(detail)) => {
            detail.parse().ok().map(CompactionFault::Checkpoint)
        }
        (FaultKind::Interrupted, None) => Some(CompactionFault::Interrupted),
        (FaultKind::Overflowed, None) => Some(CompactionFault::Overflowed),
        (FaultKind::Summary, Some(detail)) => detail.parse().ok().map(CompactionFault::Summary),
        (FaultKind::Other, Some(detail)) => Some(CompactionFault::Other(detail)),
        _ => None,
    };
    fault.ok_or_else(|| corrupt("compaction fault detail does not match its kind"))
}

fn model_attempt(db: &Db, attempt: AttemptRef) -> DbResult<i64> {
    db.query_row(
        "SELECT entry FROM model_attempt WHERE request = ?1 AND attempt = ?2",
        params![attempt.request, attempt.attempt],
        |row| Ok(row.get::<i64>(0)?),
    )?
    .ok_or_else(|| {
        rejected(format!(
            "request {} has no attempt {}",
            attempt.request, attempt.attempt
        ))
    })
}

/// Record that `attempt` ended with entry `seq`.
fn outcome(db: &Db, seq: u64, attempt: AttemptRef) -> DbResult<()> {
    let attempt = model_attempt(db, attempt)?;
    db.execute(
        "INSERT INTO attempt_outcome (entry, attempt) VALUES (?1, ?2)",
        params![seq, attempt],
    )
    .map(drop)
}

/// A present attempt must exist on its request.
fn compaction_failure(
    db: &Db,
    seq: u64,
    failure: &CompactionFailure,
    fault: &CompactionFault,
) -> DbResult<()> {
    let attempt = failure
        .attempt()
        .map(|attempt| model_attempt(db, attempt))
        .transpose()?;
    let detail = match fault {
        CompactionFault::Continuation(detail) | CompactionFault::Other(detail) => {
            Some(detail.as_str())
        }
        CompactionFault::Checkpoint(reason) => Some(reason.as_str()),
        CompactionFault::Summary(kind) => Some(kind.as_str()),
        CompactionFault::Truncated
        | CompactionFault::ToolCall
        | CompactionFault::UnknownJob
        | CompactionFault::HandoverOutput
        | CompactionFault::Interrupted
        | CompactionFault::Overflowed => None,
    };
    db.execute(
        "INSERT INTO compaction_failure (entry, request, attempt, fault, detail) \
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![seq, failure.request(), attempt, fault.kind(), detail],
    )
    .map(drop)
}

/// The attempt selected as (request, attempt) from column `at`.
fn attempt(row: &Row, at: i32) -> DbResult<AttemptRef> {
    Ok(AttemptRef {
        request: sequence(row.get(at)?).request(),
        attempt: row.get(at + 1)?,
    })
}

/// The attempt the outcome entry `seq` ended.
fn ended(outcomes: &mut HashMap<i64, AttemptRef>, seq: i64) -> DbResult<AttemptRef> {
    (outcomes.remove(&seq)).ok_or_else(|| corrupt(format!("entry {seq} ends no attempt")))
}

/// Requests, attempts and their outcomes, usage, failures and compaction.
pub(super) fn events(
    events: &mut Events,
    messages: &Messages,
    todos: &mut HashMap<i64, Vec<TodoItem>>,
) -> DbResult<()> {
    let db = events.db;
    let tails = grouped(
        db,
        events.scoped(
            "SELECT request, message FROM model_request_tail {scope} ORDER BY request, position",
            "request",
        ),
        |row| messages.message(row.get(1)?),
    )?;
    events.load(
        "SELECT entry, context, checkpoint, history_lifetime, history_through, history_from \
         FROM model_request {scope}",
        "entry",
        |row| {
            Ok(SessionEvent::ModelRequested {
                context: sequence(row.get(1)?),
                checkpoint: row.get::<Option<i64>>(2)?.map(sequence),
                through: message_at(row, 4)?,
                from: message_at(row, 5)?,
                tail: tails.get(&row.get::<i64>(0)?).cloned().unwrap_or_default(),
                history_lifetime: enum_column(row, 3)?,
            })
        },
    )?;
    let retained = grouped(
        db,
        events.scoped(
            "SELECT compaction, source FROM compaction_retained {scope} \
             ORDER BY compaction, source",
            "compaction",
        ),
        |row| Ok(sequence(row.get(1)?).message()),
    )?;
    // The attempt each outcome ended; what a kind's own row leaves ended interrupted.
    let mut outcomes = keyed(
        db,
        events.scoped(
            "SELECT o.entry, a.request, a.attempt FROM attempt_outcome o \
             JOIN model_attempt a ON a.entry = o.attempt {scope}",
            "o.entry",
        ),
        |row| attempt(row, 1),
    )?;
    events.load(
        "SELECT entry, frontier, message, reported_tokens FROM compaction {scope}",
        "entry",
        |row| {
            let seq = row.get::<i64>(0)?;
            Ok(SessionEvent::Compaction {
                checkpoint: CompactionCheckpoint {
                    frontier: sequence(row.get(1)?),
                    message: messages.message(row.get(2)?)?,
                    todos: take(todos, seq),
                    retained: retained.get(&seq).cloned().unwrap_or_default(),
                    attempt: ended(&mut outcomes, seq)?,
                    trigger: match row.get::<Option<u64>>(3)? {
                        Some(tokens) => CompactionTrigger::Occupancy(tokens),
                        None => CompactionTrigger::Overflow,
                    },
                },
            })
        },
    )?;
    let attempts = "SELECT entry, request, attempt FROM model_attempt {scope}";
    events.load(attempts, "entry", |row| {
        Ok(SessionEvent::ModelAttemptStarted(attempt(row, 1)?))
    })?;
    // A failure that ended an attempt is a model failure; any other, an agent's.
    events.load(
        "SELECT entry, failure, provider, detail, retry_millis FROM failure {scope}",
        "entry",
        |row| {
            let attempt = outcomes.remove(&row.get(0)?);
            Ok(
                match (attempt, failure_at(row, 1)?, row.get::<Option<u64>>(4)?) {
                    (None, failure, None) => SessionEvent::AgentFailed { failure },
                    (Some(attempt), failure, None) => SessionEvent::ModelFailed {
                        attempt,
                        failure: AttemptFailure::Final(failure),
                    },
                    (Some(attempt), Failure::Provider(message, kind), Some(millis)) => {
                        let delay = std::time::Duration::from_millis(millis).into();
                        SessionEvent::ModelFailed {
                            attempt,
                            failure: AttemptFailure::Retrying {
                                message,
                                kind,
                                delay,
                            },
                        }
                    }
                    _ => return Err(corrupt("only a model's provider failure retries")),
                },
            )
        },
    )?;
    let mut reasoning = grouped(
        events.db,
        events.scoped(
            "SELECT r.entry, i.provider_id, s.began, s.ended, i.kind FROM model_response r \
             JOIN assistant_item i ON i.message = r.message \
             JOIN reasoning_span s ON s.item = i.id {scope} ORDER BY r.entry, i.position",
            "r.entry",
        ),
        |row| {
            if enum_column::<ItemKind>(row, 4)? != ItemKind::Reasoning {
                return Err(corrupt(
                    "a reasoning span times an item that is not reasoning",
                ));
            }
            Ok(ReasoningSpan {
                item: parsed(row.get(1)?)?,
                began: row.get(2)?,
                ended: row.get(3)?,
            })
        },
    )?;
    events.load(
        "SELECT r.entry, m.entry, r.outcome, r.cut_reason FROM model_response r \
         JOIN message_commit m ON m.message = r.message {scope}",
        "r.entry",
        |row| {
            let entry = row.get(0)?;
            Ok(SessionEvent::ResponseCompleted {
                attempt: ended(&mut outcomes, entry)?,
                message: sequence(row.get(1)?).message(),
                outcome: match (enum_column(row, 2)?, optional_enum_column(row, 3)?) {
                    (ResponseOutcome::Answer, None) => CompletedOutcome::Answer,
                    (ResponseOutcome::ToolUse, None) => CompletedOutcome::ToolUse,
                    (ResponseOutcome::Cut, Some(reason)) => CompletedOutcome::Cut(reason),
                    _ => return Err(corrupt("response outcome does not match its cut reason")),
                },
                reasoning: take(&mut reasoning, entry),
            })
        },
    )?;
    for (entry, attempt) in outcomes {
        events.insert(entry, SessionEvent::ModelAttemptInterrupted(attempt))?;
    }
    events.load(
        "SELECT o.entry, o.request, a.attempt, o.fault, o.detail \
         FROM compaction_failure o LEFT JOIN model_attempt a ON a.entry = o.attempt {scope}",
        "o.entry",
        |row| {
            let request = row
                .get::<Option<i64>>(1)?
                .map(|request| sequence(request).request());
            let failure = match (request, row.get::<Option<u64>>(2)?) {
                (None, None) => CompactionFailure::BeforeRequest,
                (Some(request), None) => CompactionFailure::Requested(request),
                (Some(request), Some(attempt)) => {
                    CompactionFailure::Attempted(AttemptRef { request, attempt })
                }
                (None, Some(_)) => return Err(corrupt("compaction attempt has no request")),
            };
            Ok(SessionEvent::CompactionFailed {
                failure,
                error: fault_at(row, 3)?,
            })
        },
    )?;
    events.load(
        "SELECT entry, request, input_tokens, cached_input_tokens, cache_write_input_tokens, \
         output_tokens FROM usage {scope}",
        "entry",
        |row| {
            Ok(SessionEvent::Usage {
                request: sequence(row.get(1)?).request(),
                usage: usage_at(row, 2)?,
            })
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{
        db::tests::Fixture,
        tests::{attempt, profile, requested},
    };
    use skyhook_display::session::FaultKind;
    use skyhook_display::session::{EntryKind, ModelPurpose};
    use std::assert_matches;

    #[test]
    fn compaction_failures_name_their_own_attempt_and_a_fault_matching_its_detail() {
        let mut fixture = Fixture::new();
        let root = fixture.start("/w");
        let context = fixture.one(
            root.clone(),
            SessionEvent::ModelContext {
                context: crate::tests::model_context(ModelPurpose::Compaction, profile()),
            },
        );
        let mut started = Vec::new();
        for _ in 0..2 {
            let request = fixture.one(root.clone(), requested(context)).request();
            started.push((request, fixture.one(root.clone(), attempt(request, 1))));
        }
        let [(request, own), (_, other)] = started[..] else {
            unreachable!()
        };
        let (checkpoint, stale) = (FaultKind::Checkpoint, Some("stale_todos"));
        let failed = |seq: u64, attempt, detail: Option<&str>| {
            fixture.file(
                seq,
                EntryKind::CompactionFailed,
                &[
                    "INSERT INTO compaction_failure (entry, request, attempt, fault, detail) \
                   VALUES (?1, ?2, ?3, ?4, ?5)",
                ],
                params![request, attempt, checkpoint, detail],
            )
        };
        assert!(failed(100, other, stale).is_err());
        assert!(failed(101, own, Some("not_a_checkpoint_error")).is_err());
        failed(102, own, stale).unwrap();
        fixture.decode().unwrap();
        // A fault missing its detail is stored, but never decodes.
        failed(103, own, None).unwrap();
        assert_matches!(fixture.decode(), Err(DbError::Corrupt(_)));
    }

    /// Pages of requests sorted by their output tokens start where the page before
    /// ended, across requests that output alike and once the row a page ended on output
    /// more since, a request with no report counting none.
    #[test]
    fn pages_sorted_by_output_start_where_the_page_before_ended() {
        use skyhook_display::Direction;
        use skyhook_display::session::SortedStart::{After, First};
        let mut fixture = Fixture::new();
        let root = fixture.start("/w");
        let context = fixture.one(
            root.clone(),
            SessionEvent::ModelContext {
                context: crate::tests::model_context(ModelPurpose::Agent, profile()),
            },
        );
        let requests: Vec<_> = (0..4)
            .map(|_| fixture.one(root.clone(), requested(context)).request())
            .collect();
        let output = |at: usize, tokens: Option<i64>| {
            let set = "UPDATE request_state SET output_tokens = ?2 WHERE request = ?1";
            (fixture.db.execute(set, params![requests[at], tokens])).unwrap();
        };
        for (at, tokens) in [Some(7), None, Some(7), Some(3)].into_iter().enumerate() {
            output(at, tokens);
        }
        let read = |start| {
            let sorted = SortedPage {
                start,
                direction: Direction::Ascending,
            };
            let (rows, next) = super::requests(&fixture.db, &root, sorted, 2).unwrap();
            (
                rows.into_iter().map(|(seq, _)| seq).collect::<Vec<_>>(),
                next,
            )
        };
        let (first, next) = read(First(RequestColumn::Output));
        assert_eq!(first, [requests[1], requests[3]]);
        // The row that ended the page has moved past both tied rows since.
        output(3, Some(50));
        let (second, next) = read(After(next.unwrap()));
        assert_eq!(second, [requests[0], requests[2]]);
        let (last, next) = read(After(next.unwrap()));
        assert_eq!(last, [requests[3]]);
        assert!(next.is_none());
    }

    /// A request's retried failures read back from its rows in the runs the fold
    /// leaves, a run per change of failure with each attempt's delay, whether attempts
    /// commit apart or together; and with the mode its agent ran in when it was made.
    #[test]
    fn retried_failures_read_back_in_the_runs_the_fold_leaves() {
        use crate::session::tests::{committed, usage};
        use skyhook_display::{
            product::Presentation,
            provider::ProviderErrorKind::{RateLimited, Unavailable},
            session::Message,
        };
        let mut fixture = Fixture::new();
        let root = fixture.start("/w");
        let look: skyhook_display::config::mode::ModeName = "look".parse().unwrap();
        let capabilities = skyhook_display::tool::policy::CapabilitySet::empty();
        let definition = skyhook_display::config::mode::Edition {
            capabilities: capabilities.clone().try_into().unwrap(),
            instructions: None,
            hint: None,
        };
        let mode = skyhook_display::session::ModeSelection {
            name: look.clone(),
            definition: Some(definition),
        };
        fixture.one(
            root.clone(),
            SessionEvent::ModeChanged { mode, capabilities },
        );
        let context = fixture.one(
            root.clone(),
            SessionEvent::ModelContext {
                context: crate::tests::model_context(ModelPurpose::Agent, profile()),
            },
        );
        let request = fixture.one(root.clone(), requested(context)).request();
        let failures = [
            (Unavailable, "busy"),
            (Unavailable, "busy"),
            (RateLimited, "429"),
            (Unavailable, "busy"),
        ];
        let mut events = Vec::new();
        for (n, (kind, message)) in (1..).zip(failures) {
            let failed = SessionEvent::ModelFailed {
                attempt: AttemptRef {
                    request,
                    attempt: n,
                },
                failure: AttemptFailure::Retrying {
                    message: message.into(),
                    kind,
                    delay: std::time::Duration::from_secs(n).into(),
                },
            };
            events.extend([attempt(request, n), failed].map(|event| (root.clone(), event)));
        }
        // Each commit ends in a different phase or changes the length of a run.
        // Check the page at each cut, not only after later writes could repair it.
        let first = skyhook_display::session::Page::First;
        for length in [1, 1, 4, 1, 1] {
            fixture.commit(events.drain(..length).collect()).unwrap();
            let folded = crate::session::tests::fold(&fixture.records).requests;
            let (read, _) = requests(&fixture.db, &root, first.into(), 10).unwrap();
            assert_eq!(read, Vec::from_iter(folded));
            let row = &read[0].1;
            assert_eq!(row.mode.as_ref(), Some(&look));
            let n = failures.len() - events.len().div_ceil(2);
            let mut at = 1;
            let mut runs = row.retried.iter();
            for run in failures[..n].chunk_by(|a, b| a == b) {
                let read = runs.next().unwrap();
                let (kind, message) = run[0];
                let end = at + run.len() as u64;
                assert_eq!(read.failure, kind.error(message));
                assert_eq!((read.first, read.last), (at, end - 1));
                assert!(
                    read.delays
                        .iter()
                        .map(|d| d.millis())
                        .eq((at..end).map(|n| n * 1000))
                );
                at = end;
            }
            assert!(runs.next().is_none());
        }

        // The gauge follows the completed request even after it leaves the ledger.
        fixture.one(root.clone(), attempt(request, 5));
        let reported = SessionEvent::usage(request, usage(100, 20, 7)).unwrap();
        fixture.one(root.clone(), reported);
        let message = fixture.one(root.clone(), committed(Message::Assistant(Vec::new())));
        fixture.one(
            root.clone(),
            SessionEvent::ResponseCompleted {
                attempt: AttemptRef {
                    request,
                    attempt: 5,
                },
                message: message.message(),
                outcome: CompletedOutcome::Answer,
                reasoning: Vec::new(),
            },
        );
        let reopen =
            |fixture: &Fixture| opening(&fixture.db, root.session(), Presentation::Workbench);
        let check = |fixture: &Fixture, latest| {
            let read = reopen(fixture).unwrap();
            assert_eq!(read.context.get(&root).unwrap().tokens, 127);
            let folded = crate::session::tests::fold(&fixture.records).requests;
            assert!(read.ledger.iter().eq([(latest, &folded[&latest])]));
        };
        check(&fixture, request);
        let next = fixture.one(root.clone(), requested(context)).request();
        check(&fixture, next);

        // A historical gauge must still validate its retried failures.
        fixture
            .db
            .batch("UPDATE failure SET retry_millis = NULL")
            .unwrap();
        assert_matches!(reopen(&fixture).err(), Some(DbError::Corrupt(_)));
    }
}
