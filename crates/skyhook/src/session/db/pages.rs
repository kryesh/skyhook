//! A session's history a page at a time, read by index: an agent's transcript by
//! ordinal with what presenting it reads, the jobs of an owner or a parent, and
//! every agent's summary.

use std::{ops::ControlFlow, sync::Arc};

use super::{
    decode::*,
    encode::{agent_row, json},
    message::Scope,
    *,
};
use skyhook_base::job::JobId;
use skyhook_display::identity::{AgentId, SessionId};
use skyhook_display::session::RequestSeq;
use skyhook_display::session::{
    AgentOutline, AgentSummary, AgentsPage, Answer, EntryKind, EventRecord, Message, MessageRole,
    Page, PageFacts, RecordSeq, SessionEvent, SortedPage, SortedStart, TranscriptPage,
};
use skyhook_display::{
    Direction, JobAt, JobColumn, JobValue, RequestAt, RequestColumn, RequestValue,
};

/// How many entries `agent`'s transcript holds: the ordinal its next one takes.
pub(super) fn transcript_length(db: &Db, agent: i64) -> DbResult<u64> {
    let next = db.query_row(
        "SELECT coalesce(max(agent_ordinal) + 1, 0) FROM entry WHERE agent = ?1",
        params![agent],
        |row| Ok(u64_of(row.get(0)?)),
    )?;
    Ok(next.unwrap_or_default())
}

/// The four index scans: from either end and past a bound in either direction.
/// In a sorted list the key breaks ties, in the same direction as the column.
macro_rules! paged_sql {
    ($select:literal, $filter:literal, $key:literal, $bound:literal) => {
        paged_sql!(@ concat!($select, " WHERE ", $filter), $key, $bound)
    };
    (request $(, $column:literal)?) => {
        paged_sql!(sorted "request", "request_state WHERE agent = ?1" $(, $column)?)
    };
    (job $(, $column:literal)?) => {
        paged_sql!(sorted "job", "job_status WHERE agent = ?1 AND root" $(, $column)?)
    };
    (sorted $key:literal, $from:literal $(, $column:literal)?) => {
        paged_sql!(@ concat!("SELECT ", $key, $(", ", $column,)? " FROM ", $from),
            $key, "?2" $(, $column)?)
    };
    (@ $select:expr, $key:literal, $bound:literal) => {
        [
            concat!($select, " ORDER BY ", $key),
            concat!($select, " AND ", $key, " > ", $bound, " ORDER BY ", $key),
            concat!($select, " AND ", $key, " < ", $bound, " ORDER BY ", $key, " DESC"),
            concat!($select, " ORDER BY ", $key, " DESC"),
        ]
    };
    // A tuple bound seeks only to the start of the ties: the key is the index's
    // implicit rowid. Seek directly into the ties, then past the tied value.
    // A second source without that index can use a tuple bound and merge in order.
    (@ $select:expr, $key:literal, $bound:literal, $column:literal $(, $merge:literal, $position:literal)?) => {
        [
            concat!($select, $($merge,)? " ORDER BY ", $column, ", ", $key),
            concat!($select, " AND ", $column, " = ?3 AND ", $key, " > ", $bound,
                " UNION ALL ", $select, " AND ", $column, " > ?3",
                $($merge, " AND ", $position, " > (?3, ", $bound, ")",)?
                " ORDER BY ", $column, ", ", $key),
            concat!($select, " AND ", $column, " = ?3 AND ", $key, " < ", $bound,
                " UNION ALL ", $select, " AND ", $column, " < ?3",
                $($merge, " AND ", $position, " < (?3, ", $bound, ")",)?
                " ORDER BY ", $column, " DESC, ", $key, " DESC"),
            concat!($select, $($merge,)? " ORDER BY ", $column, " DESC, ", $key, " DESC"),
        ]
    };
}

pub(super) use paged_sql;

/// Up to `limit` rows `page` reads, in ascending order, by whichever [`paged_sql!`] query
/// reads its way: each binds the page's bound, then `params`.
pub(super) fn paged<K: Sql<How>, How, T>(
    db: &Db,
    page: Page<K>,
    [first, after, before, last]: [&'static str; 4],
    params: Vec<Value>,
    limit: usize,
    map: impl FnMut(&Row) -> DbResult<T>,
) -> DbResult<Vec<T>> {
    let (sql, bound, descending) = match page {
        Page::First => (first, None, false),
        Page::After(key) => (after, Some(key), false),
        Page::Before(key) => (before, Some(key), true),
        Page::Last => (last, None, true),
    };
    let mut bound = params![bound];
    bound.extend(params);
    let mut rows = db.query_up_to(sql, bound, limit, map)?;
    if descending {
        rows.reverse();
    }
    Ok(rows)
}

/// A position in an agent's list, read from and bound to the very same index.
pub(super) trait Bound: Sized {
    type Key: Copy;
    type Column: Copy;

    fn queries(
        column: Self::Column,
        stopped: Option<i64>,
        params: &mut Vec<Value>,
    ) -> [&'static str; 4];
    fn bind(self, agent: i64) -> (Self::Column, Vec<Value>);
    fn key(row: &Row) -> DbResult<Self::Key>;
    fn at(column: Self::Column, key: Self::Key, row: &Row) -> DbResult<Self>;
}

/// Return keys in display order and the boundary in scan order. Only the last row
/// scanned for the page needs its sort value decoded; one more says to continue.
pub(super) fn sorted_keys<B: Bound>(
    db: &Db,
    agent: i64,
    sorted: SortedPage<B::Column, B>,
    limit: usize,
    stopped: Option<i64>,
) -> DbResult<(Vec<B::Key>, Option<B>)> {
    let reverse = matches!(sorted.start, SortedStart::Before(_) | SortedStart::Last(_));
    let descending = (sorted.direction == Direction::Descending) != reverse;
    let bounded = matches!(sorted.start, SortedStart::Before(_) | SortedStart::After(_));
    let (column, mut params) = match sorted.start {
        SortedStart::First(column) | SortedStart::Last(column) => (column, params![agent]),
        SortedStart::Before(at) | SortedStart::After(at) => at.bind(agent),
    };
    let [first, after, before, last] = B::queries(column, stopped, &mut params);
    let sql = match (bounded, descending) {
        (false, false) => first,
        (true, false) => after,
        (true, true) => before,
        (false, true) => last,
    };
    let mut keys = Vec::new();
    let mut boundary = None;
    let mut more = false;
    db.scan(sql, params, |row| -> DbResult<_> {
        if keys.len() == limit {
            more = true;
            return Ok(ControlFlow::Break(()));
        }
        let key = B::key(row)?;
        keys.push(key);
        if keys.len() == limit {
            boundary = Some(B::at(column, key, row)?);
        }
        Ok(ControlFlow::Continue(()))
    })?;
    if reverse {
        keys.reverse();
    }
    Ok((keys, boundary.filter(|_| more)))
}

/// The generated time columns index a missing time as -1.
fn time(row: &Row) -> DbResult<Option<i64>> {
    let millis = row.get::<i64>(1)?;
    Ok((millis != -1).then_some(millis))
}

impl Bound for RequestAt {
    type Key = RequestSeq;
    type Column = RequestColumn;

    fn queries(
        column: RequestColumn,
        stopped: Option<i64>,
        params: &mut Vec<Value>,
    ) -> [&'static str; 4] {
        match column {
            RequestColumn::Number => paged_sql!(request),
            // Only the agent's pending request moves when the session stops.
            // Its missing duration locates it directly in request_state_took.
            RequestColumn::State if stopped.is_some() => paged_sql!(@
                "SELECT request, phase FROM request_state WHERE agent = ?1 AND took_millis IS NOT NULL",
                "request", "?2", "phase",
                " UNION ALL SELECT request, 'interrupted' AS stopped FROM request_state \
                 WHERE agent = ?1 AND took = -1", "(stopped, request)"),
            RequestColumn::State => paged_sql!(request, "phase"),
            RequestColumn::Attempts => paged_sql!(request, "attempts"),
            RequestColumn::Input => paged_sql!(request, "input"),
            RequestColumn::Output => paged_sql!(request, "output"),
            RequestColumn::Took => {
                let Some(at) = stopped else {
                    return paged_sql!(request, "took");
                };
                params.push(at.sql());
                paged_sql!(@ "SELECT request, took FROM request_state WHERE agent = ?1 AND took >= 0",
                    "request", "?2", "took",
                    " UNION ALL SELECT request, CAST(max(0, ? - e.created_millis) AS INTEGER) AS elapsed \
                     FROM request_state s JOIN entry e ON e.seq = s.request \
                     WHERE s.agent = ?1 AND s.took = -1", "(elapsed, request)")
            }
        }
    }

    fn bind(self, agent: i64) -> (RequestColumn, Vec<Value>) {
        let column = self.value.kind();
        let request = self.request;
        let params = match self.value {
            RequestValue::Number => params![agent, request],
            RequestValue::State(state) => params![agent, request, state],
            RequestValue::Attempts(n) | RequestValue::Input(n) | RequestValue::Output(n) => {
                params![agent, request, n]
            }
            RequestValue::Took(took) => params![agent, request, took.unwrap_or(-1)],
        };
        (column, params)
    }

    fn key(row: &Row) -> DbResult<RequestSeq> {
        Ok(entry(row)?.request())
    }

    fn at(column: RequestColumn, request: RequestSeq, row: &Row) -> DbResult<Self> {
        let value = match column {
            RequestColumn::Number => RequestValue::Number,
            RequestColumn::State => RequestValue::State(enum_column(row, 1)?),
            RequestColumn::Attempts => RequestValue::Attempts(row.get(1)?),
            RequestColumn::Input => RequestValue::Input(row.get(1)?),
            RequestColumn::Output => RequestValue::Output(row.get(1)?),
            RequestColumn::Took => RequestValue::Took(time(row)?),
        };
        Ok(Self { request, value })
    }
}

/// Up to `limit` consecutive entries of `agent`'s transcript at `page`, by ordinal,
/// with the records presenting them reads.
pub(in crate::session) fn transcript(
    db: &Db,
    session: SessionId,
    agent: &AgentId,
    page: Page<u64>,
    limit: usize,
) -> DbResult<TranscriptPage> {
    transcript_page(db, session, agent, agent_row(db, agent)?, page, limit)
}

fn transcript_page(
    db: &Db,
    session: SessionId,
    agent: &AgentId,
    row: Option<i64>,
    page: Page<u64>,
    limit: usize,
) -> DbResult<TranscriptPage> {
    let Some(row) = row else {
        return Ok(TranscriptPage {
            first: 0,
            records: Vec::new(),
            facts: PageFacts::default(),
        });
    };
    let entries = paged(
        db,
        page,
        paged_sql!(
            "SELECT seq, agent_ordinal FROM entry",
            "agent = ?2",
            "agent_ordinal",
            "?1"
        ),
        params![row],
        limit,
        |row| Ok((entry(row)?, u64_of(row.get(1)?))),
    )?;
    let first = match (entries.first(), page) {
        (Some((_, ordinal)), _) => *ordinal,
        (None, Page::After(ordinal)) => ordinal.saturating_add(1),
        // Nothing before a bound, or at all, starts at 0.
        (None, _) => 0,
    };
    let seqs: Vec<_> = entries.into_iter().map(|(seq, _)| seq).collect();
    let records = decode_records(db, session, Scope::Only(&seqs))?;
    let facts = facts(db, agent, row, &records)?;
    Ok(TranscriptPage {
        first,
        records,
        facts,
    })
}

/// Up to `limit` consecutive entries of `agent`'s transcript from the entry `record`
/// is, found by key, and the page they are: from its first where `record` is no entry
/// of the agent's.
pub(in crate::session) fn transcript_at(
    db: &Db,
    session: SessionId,
    agent: &AgentId,
    record: RecordSeq,
    limit: usize,
) -> DbResult<(Page<u64>, TranscriptPage)> {
    let row = agent_row(db, agent)?;
    let ordinal = match row {
        Some(row) => db.query_row(
            "SELECT agent_ordinal FROM entry WHERE seq = ?1 AND agent = ?2",
            params![record, row],
            |row| Ok(u64_of(row.get(0)?)),
        )?,
        None => None,
    };
    let page = match ordinal {
        Some(ordinal) if ordinal > 0 => Page::After(ordinal - 1),
        _ => Page::First,
    };
    Ok((page, transcript_page(db, session, agent, row, page, limit)?))
}

/// What presenting `records`, entries of `agent`, reads beyond them.
fn facts(db: &Db, agent: &AgentId, row: i64, records: &[Arc<EventRecord>]) -> DbResult<PageFacts> {
    let (Some(first), Some(last)) = (records.first(), records.last()) else {
        return Ok(PageFacts::default());
    };
    let mut assistant = Vec::new();
    let mut tools = Vec::new();
    let mut requests = Vec::new();
    let mut failed = Vec::new();
    for record in records {
        let entries = match record.event {
            SessionEvent::MessageCommitted {
                message: Message::Assistant(_),
            } => &mut assistant,
            SessionEvent::MessageCommitted {
                message: Message::Tool(_),
            } => &mut tools,
            SessionEvent::ModelRequested { .. } => &mut requests,
            SessionEvent::AgentFailed { .. } => &mut failed,
            _ => continue,
        };
        entries.push(record.sequence);
    }
    let assistant = json(&assistant)?;
    let mut facts = PageFacts::default();
    let answers = db.query(
        "SELECT a.answer, a.request, t.created_millis FROM answer_turn a \
         LEFT JOIN entry t ON t.seq = a.turn WHERE a.answer IN (SELECT value FROM json_each(?1))",
        params![assistant.clone()],
        |row| {
            let request = sequence(row.get(1)?).request();
            let answer = Answer {
                request,
                turn: row.get(2)?,
            };
            Ok((entry(row)?.message(), answer))
        },
    )?;
    // Only the last request before this page can still change. Include it if this
    // page moved it to its phase or superseded it, even without an assistant reply.
    let previous = db.query_row(
        "SELECT request FROM request_state WHERE request = (\
           SELECT request FROM request_state WHERE agent = ?1 AND request < ?2 \
           ORDER BY request DESC LIMIT 1) AND (?4 OR phased BETWEEN ?2 AND ?3)",
        params![row, first.sequence, last.sequence, !requests.is_empty()],
        entry,
    )?;
    requests.extend(previous);
    requests.extend(
        answers
            .iter()
            .map(|(_, answer)| RecordSeq::from(answer.request)),
    );
    facts.answers = answers.into_iter().collect();
    facts.requests = super::requests::requests_at(db, agent, &requests)?;
    // A call's result and the job it started name it by its item.
    macro_rules! calls {
        ($join:literal) => {
            concat!(
                "SELECT mc.entry, c.call_id, ",
                $join,
                " WHERE mc.entry IN (SELECT value FROM json_each(?1))"
            )
        };
    }
    // Also follow results back to earlier calls without jobs. During catch-up
    // they settle retained calls, whose provider ids can since have been reused.
    let results = db.query(
        concat!(
            calls!(
                "rc.entry FROM message_commit mc JOIN assistant_item i ON i.message = mc.message \
                 JOIN tool_call c ON c.item = i.id JOIN tool_result r ON r.call = c.item \
                 JOIN message_commit rc ON rc.message = r.message"
            ),
            " UNION ALL SELECT mc.entry, c.call_id, rc.entry FROM message_commit rc \
             JOIN tool_result r ON r.message = rc.message JOIN tool_call c ON c.item = r.call \
             JOIN assistant_item i ON i.id = c.item JOIN message_commit mc ON mc.message = i.message \
             WHERE rc.entry IN (SELECT value FROM json_each(?2)) AND mc.entry < ?3 \
             AND NOT EXISTS (SELECT 1 FROM job WHERE origin_call = c.item)"
        ),
        params![assistant.clone(), json(&tools)?, first.sequence],
        |row| {
            Ok((
                (entry(row)?.message(), row.get::<String>(1)?),
                sequence(row.get(2)?),
            ))
        },
    )?;
    // Reuse committed results on this page. Only earlier or later entries need a read.
    let mut missing = Vec::new();
    for (call, sequence) in results {
        match records.binary_search_by_key(&sequence, |record| record.sequence) {
            Ok(at) => {
                if let SessionEvent::MessageCommitted {
                    message: Message::Tool(result),
                } = &records[at].event
                {
                    facts.results.insert(call, result.clone());
                }
            }
            Err(_) => missing.push((call, sequence.message())),
        }
    }
    if !missing.is_empty() {
        let commits: Vec<_> = missing.iter().map(|(_, seq)| *seq).collect();
        let mut read = message::committed(db, &commits)?;
        for (call, seq) in missing {
            if let Some(Message::Tool(result)) = read.remove(&seq) {
                facts.results.insert(call, result);
            }
        }
    }
    facts.admitted = (db.query(
        calls!(
            "j.id FROM message_commit mc JOIN assistant_item i ON i.message = mc.message \
             JOIN tool_call c ON c.item = i.id JOIN job j ON j.origin_call = c.item"
        ),
        params![assistant],
        |row| Ok((entry(row)?.message(), row.get::<String>(1)?)),
    )?)
    .into_iter()
    .collect();
    facts.reported = (db.query(
        "SELECT entry FROM failed_turn WHERE entry IN (SELECT value FROM json_each(?1))",
        params![json(&failed)?],
        entry,
    )?)
    .into_iter()
    .collect();
    Ok(facts)
}

impl Bound for JobAt {
    type Key = JobId;
    type Column = JobColumn;

    fn queries(
        column: JobColumn,
        stopped: Option<i64>,
        params: &mut Vec<Value>,
    ) -> [&'static str; 4] {
        match column {
            JobColumn::Number => paged_sql!(job),
            JobColumn::Tool => paged_sql!(sorted "id", "job WHERE agent = ?1 AND root", "tool"),
            JobColumn::State if stopped.is_some() => paged_sql!(@
                "SELECT job, state FROM job_status WHERE agent = ?1 AND root AND terminal",
                "job", "?2", "state",
                " UNION ALL SELECT job, 'interrupted' AS stopped FROM job_status \
                 INDEXED BY job_status_live WHERE NOT terminal AND agent = ?1 AND root",
                "(stopped, job)"),
            JobColumn::State => paged_sql!(job, "state"),
            JobColumn::Started => paged_sql!(job, "started"),
            JobColumn::Took(now) => {
                // Unstarted roots keep their indexed -1. Merge only the live timers,
                // measured at the same instant as RunTiming::duration on the client.
                params.push(stopped.unwrap_or(now).sql());
                paged_sql!(@ "SELECT job, took FROM job_status WHERE agent = ?1 AND root \
                              AND (took >= 0 OR first_run_millis IS NULL)", "job", "?2", "took",
                    " UNION ALL SELECT job, CAST(max(0, ? - first_run_millis) AS INTEGER) AS elapsed \
                     FROM job_status INDEXED BY job_status_live WHERE NOT terminal AND agent = ?1 \
                     AND root AND first_run_millis IS NOT NULL AND ended_millis IS NULL",
                    "(elapsed, job)")
            }
        }
    }

    fn bind(self, agent: i64) -> (JobColumn, Vec<Value>) {
        let column = self.value.column();
        let job = self.job;
        let params = match self.value {
            JobValue::Number => params![agent, job],
            JobValue::State(state) => params![agent, job, state],
            JobValue::Tool(tool) => params![agent, job, tool],
            JobValue::Started(millis) | JobValue::Took { millis, .. } => {
                params![agent, job, millis.unwrap_or(-1)]
            }
        };
        (column, params)
    }

    fn key(row: &Row) -> DbResult<JobId> {
        job(row.get(0)?)
    }

    fn at(column: JobColumn, job: JobId, row: &Row) -> DbResult<Self> {
        let value = match column {
            JobColumn::Number => JobValue::Number,
            JobColumn::Tool => JobValue::Tool(row.get(1)?),
            JobColumn::State => JobValue::State(enum_column(row, 1)?),
            JobColumn::Started => JobValue::Started(time(row)?),
            JobColumn::Took(now) => JobValue::Took {
                now,
                millis: time(row)?,
            },
        };
        Ok(Self { job, value })
    }
}

/// The jobs an owner created that nest under no parent, in the page's order.
pub(in crate::session) fn root_jobs(
    db: &Db,
    owner: &AgentId,
    sorted: SortedPage<JobColumn, JobAt>,
    limit: usize,
    stopped: Option<i64>,
) -> DbResult<(Vec<JobId>, Option<JobAt>)> {
    let Some(row) = agent_row(db, owner)? else {
        return Ok((Vec::new(), None));
    };
    sorted_keys(db, row, sorted, limit, stopped)
}

/// Up to `limit` of `parent`'s children at `page`, in id order.
pub(in crate::session) fn child_jobs(
    db: &Db,
    parent: JobId,
    page: Page<JobId>,
    limit: usize,
) -> DbResult<Vec<JobId>> {
    paged(
        db,
        page,
        paged_sql!("SELECT id FROM job", "parent = ?2", "id", "?1"),
        params![parent],
        limit,
        |row| job(row.get(0)?),
    )
}

/// The newest `limit` jobs `owner` created but those `except` names, in id order,
/// and how many older ones there are.
pub(in crate::session) fn newest_jobs(
    db: &Db,
    owner: &AgentId,
    except: &[JobId],
    limit: usize,
) -> DbResult<(Vec<JobId>, usize)> {
    let Some(row) = agent_row(db, owner)? else {
        return Ok((Vec::new(), 0));
    };
    let except = json(&except)?;
    let params = || params![row, EntryKind::JobCreated, &except];
    // The creating commit assigns ids in entry order, so the owner's creation
    // index already gives the newest jobs first when read backwards.
    let mut jobs = db.query_up_to(
        "SELECT j.id FROM entry e JOIN job j ON j.created = e.seq \
         WHERE e.agent = ?1 AND e.kind = ?2 AND j.id NOT IN (SELECT value FROM json_each(?3)) \
         ORDER BY e.seq DESC",
        params(),
        limit,
        |row| job(row.get(0)?),
    )?;
    jobs.reverse();
    if jobs.is_empty() || jobs.len() < limit {
        return Ok((jobs, 0));
    }
    // Probe the excluded ids once rather than testing every creation against them.
    let listed = db.query_row(
        "SELECT (SELECT count(*) FROM entry e JOIN job j ON j.created = e.seq \
                 WHERE e.agent = ?1 AND e.kind = ?2) \
              - (SELECT count(*) FROM job j CROSS JOIN entry e ON e.seq = j.created \
                 WHERE e.agent = ?1 AND e.kind = ?2 AND j.id IN (SELECT value FROM json_each(?3)))",
        params(),
        |row| Ok(usize::try_from(row.get::<i64>(0)?).unwrap_or_default()),
    )?;
    let older = listed.map_or(0, |listed| listed - jobs.len());
    Ok((jobs, older))
}

/// Every agent the session started, as [`AgentSummary`] describes it.
pub(in crate::session) fn agent_summaries(db: &Db, session: SessionId) -> DbResult<AgentsPage> {
    let through = counters(db)?.newest;
    let agents = agent_paths(db, session, Scope::All)?;
    // Its brief is the first user message it was given with text.
    let rows = db.query(
        "SELECT s.agent, e.seq, s.profiled, s.granted, s.todos, s.ended, \
           (SELECT u.seq FROM entry u JOIN message_commit c ON c.entry = u.seq \
            JOIN message m ON m.id = c.message \
            WHERE u.agent = s.agent AND u.kind = ?2 AND m.role = ?3 AND EXISTS \
              (SELECT 1 FROM user_part p WHERE p.message = m.id AND p.kind = ?4) \
            ORDER BY u.seq LIMIT 1), \
           t.created_millis, d.created_millis, b.created_millis \
         FROM agent_state s \
         JOIN entry e ON e.agent = s.agent AND e.kind = ?1 \
         LEFT JOIN entry t ON t.seq = s.finished LEFT JOIN entry d ON d.seq = s.finished_entry \
         LEFT JOIN entry b ON b.seq = s.turn ORDER BY s.agent",
        params![
            EntryKind::AgentStarted,
            EntryKind::MessageCommitted,
            MessageRole::User,
            skyhook_display::session::UserPartKind::Text
        ],
        |row| {
            let mut records: Vec<_> = (1..=6)
                .filter_map(|at| row.get::<Option<i64>>(at).transpose())
                .map(|seq| Ok(sequence(seq?)))
                .collect::<DbResult<_>>()?;
            records.sort_unstable();
            records.dedup();
            let since = row.get::<Option<i64>>(7)?;
            let finished = since.zip(row.get::<Option<i64>>(8)?);
            let agent = agents.get(&row.get(0)?).cloned();
            let agent = agent.ok_or_else(|| corrupt("an agent's state names no agent"))?;
            Ok((agent, records, finished, row.get(9)?))
        },
    )?;
    let mut wanted: Vec<_> = rows
        .iter()
        .flat_map(|(_, records, ..)| records.clone())
        .collect();
    wanted.sort_unstable();
    wanted.dedup();
    let decoded = decode_with_agents(db, session, Scope::Only(&wanted), Some(&agents))?;
    let by_seq: std::collections::HashMap<_, _> = (decoded.iter())
        .map(|record| (record.sequence, record))
        .collect();
    let agents = (rows.into_iter())
        .map(|(agent, records, finished, turn)| {
            let records = records.iter().filter_map(|seq| by_seq.get(seq).copied());
            let outline = AgentOutline::folded(records.map(|record| &**record));
            let outline = outline.ok_or_else(|| corrupt("an agent's state reads no start"))?;
            Ok(AgentSummary {
                agent,
                outline,
                finished,
                turn,
            })
        })
        .collect::<DbResult<_>>()?;
    Ok(AgentsPage { through, agents })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{db::tests::Fixture, tests::job_created};
    use skyhook_display::job::{JobRole, JobState};

    #[test]
    fn a_page_settles_an_earlier_request_even_after_the_next_request_replaces_it() {
        use crate::session::tests::{attempt, context, requested};
        use skyhook_display::session::{
            AttemptFailure, AttemptRef, Failure, ModelPurpose, RequestPhase,
        };

        let mut fixture = Fixture::new();
        let root = fixture.start("/w");
        let context = fixture.one(
            root.clone(),
            context(ModelPurpose::Agent, "test", "test", "go"),
        );
        let request = fixture.one(root.clone(), requested(context)).request();
        fixture.one(root.clone(), attempt(request, 1));
        let failure = Failure::Other("unavailable".into());
        let failed = SessionEvent::ModelFailed {
            attempt: AttemptRef {
                request,
                attempt: 1,
            },
            failure: AttemptFailure::Final(failure.clone()),
        };
        let ended = SessionEvent::AgentFailed { failure };
        let seqs = fixture
            .commit(vec![(root.clone(), failed), (root.clone(), ended)])
            .unwrap();
        let next = fixture.one(root.clone(), requested(context));

        // Catch-up can start at the failure, or just after it if the old live
        // request was still the only copy of its final phase.
        let read = |first, size| {
            transcript_at(&fixture.db, root.session(), &root, first, size)
                .unwrap()
                .1
                .facts
        };
        let missed = read(seqs[0], 2);
        assert!(missed.reported.contains(&seqs[1]));
        let row = &missed.requests[&request];
        assert!(matches!(
            row.phase,
            RequestPhase::Failed {
                attempt: Some(1),
                ..
            }
        ));
        assert_eq!(row, &read(next, 1).requests[&request]);
    }

    #[test]
    fn a_result_without_a_job_settles_a_call_on_an_earlier_page() {
        use crate::session::db::tests::{call, result};
        use crate::session::tests::committed;

        let mut fixture = Fixture::new();
        let root = fixture.start("/w");
        let calls = Message::Assistant(vec![call("a", "read")]);
        let message = fixture.one(root.clone(), committed(calls)).message();
        fixture.one(root.clone(), result("a", "read", Vec::new()));
        let page = transcript(&fixture.db, root.session(), &root, Page::Last, 1).unwrap();
        assert_eq!(page.facts.results[&(message, "a".into())].name, "read");
    }

    /// An agent's brief is the text of the first message it was given with any: one of
    /// attachments alone is passed over, as is all it was given after.
    #[test]
    fn an_agents_brief_is_the_first_message_it_was_given_with_text() {
        use skyhook_display::session::{Message, UserPart};
        use skyhook_media::{AttachmentRef, TextRef};
        let mut fixture = Fixture::new();
        let root = fixture.start("/w");
        let (file, blob) = (Some("notes.txt".into()), fixture.blob(b"notes"));
        let attachment = AttachmentRef::Text(TextRef { file, blob });
        let given = |part| SessionEvent::MessageCommitted {
            message: Message::User(vec![part]),
        };
        let told = |text: &str| given(UserPart::Text { text: text.into() });
        fixture.one(root.clone(), given(UserPart::Attachment { attachment }));
        fixture.one(root.clone(), told("find the bug"));
        fixture.one(root.clone(), told("and fix it"));
        let page = agent_summaries(&fixture.db, root.session()).unwrap();
        let briefs: Vec<_> = (page.agents.iter())
            .map(|agent| agent.outline.brief.as_deref())
            .collect();
        assert_eq!(briefs, [Some("find the bug")]);
    }

    #[test]
    fn newest_jobs_lists_and_counts_the_same_creations() {
        use crate::session::tests::child_started;
        use skyhook_tools::target::ExecutionLocation;

        let mut fixture = Fixture::new();
        let root = fixture.start("/w");
        let child = root.child(1);
        let [launch, script, nested, foreign, last, unknown] =
            [1, 2, 3, 4, 5, 6].map(|id| JobId::new(id).unwrap());
        fixture.one(root.clone(), job_created(launch, JobRole::Agent));
        let location = ExecutionLocation::root("/w".into());
        fixture.one(child.clone(), child_started(Some(launch), location));
        fixture.one(root.clone(), job_created(script, JobRole::Script));
        let mut spec = crate::tests::job_spec("nested");
        spec.parent = Some(script);
        fixture.one(
            root.clone(),
            SessionEvent::JobCreated {
                job: nested,
                spec: spec.into(),
            },
        );
        fixture.one(child, job_created(foreign, JobRole::Tool));
        let seq = fixture.one(root.clone(), job_created(last, JobRole::Tool));

        let read =
            |except: &[JobId], limit| newest_jobs(&fixture.db, &root, except, limit).unwrap();
        let except = [script, script, foreign, unknown];
        assert_eq!(read(&except, 0), (vec![], 0));
        assert_eq!(read(&except, 2), (vec![nested, last], 1));
        for limit in [3, usize::MAX] {
            assert_eq!(read(&except, limit), (vec![launch, nested, last], 0));
        }

        // A job can reference an entry of the wrong kind despite the foreign key.
        fixture
            .db
            .execute(
                "UPDATE entry SET kind = ?1 WHERE seq = ?2",
                params![EntryKind::Status, seq],
            )
            .unwrap();
        assert_eq!(read(&[], 2), (vec![script, nested], 1));
        assert_eq!(read(&[last], 2), (vec![script, nested], 1));
    }

    /// Following the returned boundaries partitions each order, ties included, from
    /// either end. An exact last page needs no further read.
    #[test]
    fn job_pages_partition_each_order_from_either_end() {
        use JobState::{Completed, Queued, Running};
        use SortedStart::{After, Before, First, Last};
        let mut fixture = Fixture::new();
        let root = fixture.start("/w");
        // Job 2 ties the running jobs 1 and 6 at the page's instant. A clock
        // step back gives job 5 the same zero duration as job 3.
        let jobs = [
            (Running, None),
            (Completed, Some(110_i64)),
            (Completed, Some(100)),
            (Completed, Some(120)),
            (Completed, Some(98)),
            (Running, None),
            (Queued, None),
            (Queued, None),
        ];
        for (id, (state, ended)) in (1..).zip(jobs) {
            let job = JobId::new(id).unwrap();
            let role = if id == 2 {
                JobRole::Script
            } else {
                JobRole::Tool
            };
            fixture.one(root.clone(), job_created(job, role));
            let started = (state != Queued).then_some(100_i64);
            let status = "INSERT INTO job_status (job, agent, root, state, terminal, invocation, \
                background, cancel_recorded, first_run_millis, ended_millis, resident) \
              SELECT id, agent, root, ?2, ?3, 0, 0, 0, ?4, ?5, 0 FROM job WHERE id = ?1";
            let values = params![job, state, state.is_terminal(), started, ended];
            fixture.db.execute(status, values).unwrap();
        }
        let live = skyhook_display::JobHeading::ALL
            .iter()
            .map(|heading| (heading.at(110), None));
        let stopped = [JobColumn::State, JobColumn::Took(110)].map(|column| (column, Some(130)));
        for (column, stopped) in live.chain(stopped) {
            let ascending = match column {
                JobColumn::Number => [1, 2, 3, 4, 5, 6, 7, 8],
                JobColumn::Started => [7, 8, 1, 2, 3, 4, 5, 6],
                JobColumn::Tool => [2, 1, 3, 4, 5, 6, 7, 8],
                JobColumn::State if stopped.is_some() => [2, 3, 4, 5, 1, 6, 7, 8],
                JobColumn::Took(_) if stopped.is_some() => [7, 8, 3, 5, 2, 4, 1, 6],
                JobColumn::State => [2, 3, 4, 5, 7, 8, 1, 6],
                JobColumn::Took(_) => [7, 8, 3, 5, 1, 2, 6, 4],
            };
            for direction in [Direction::Ascending, Direction::Descending] {
                let mut order = ascending.map(|id| JobId::new(id).unwrap());
                if direction == Direction::Descending {
                    order.reverse();
                }
                for limit in 1..=order.len() + 1 {
                    let read = |start| {
                        let sorted = SortedPage { direction, start };
                        root_jobs(&fixture.db, &root, sorted, limit, stopped).unwrap()
                    };
                    let mut page = Some(First(column));
                    for chunk in order.chunks(limit) {
                        let (jobs, next) = read(page.unwrap());
                        assert_eq!(jobs, chunk);
                        page = next.map(After);
                    }
                    assert!(page.is_none());
                    let mut page = Some(Last(column));
                    for chunk in order.rchunks(limit) {
                        let (jobs, next) = read(page.unwrap());
                        assert_eq!(jobs, chunk);
                        page = next.map(Before);
                    }
                    assert!(page.is_none());
                }
            }
        }
    }
}
