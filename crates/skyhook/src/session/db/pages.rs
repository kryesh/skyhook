//! A session's history a page at a time, read by index: an agent's transcript by
//! ordinal with what presenting it reads, the jobs of an owner or a parent, and
//! every agent's summary.

use skyhook_display::provider::protocol::Position;
use std::{collections::HashMap, ops::ControlFlow, sync::Arc};

use super::{
    decode::*,
    encode::{agent_row, json},
    message::Scope,
    *,
};
use crate::job::JobFilter;
use skyhook_base::job::JobId;
use skyhook_display::identity::{AgentId, SessionId};
use skyhook_display::session::RequestSeq;
use skyhook_display::session::{
    AgentOutline, AgentSummary, AgentsPage, Answer, ConversationPage, ConversationRecord,
    EntryKind, EventRecord, Message, MessageRole, Page, PageFacts, RecordSeq, SessionEvent,
    SortedPage, SortedStart, TranscriptPage,
};
use skyhook_display::{
    Direction, JobAt, JobColumn, JobValue, RequestAt, RequestColumn, RequestValue,
};

/// How many entries `agent`'s transcript holds: the ordinal its next one takes.
pub(super) fn transcript_length(db: &Db, agent: i64) -> DbResult<u64> {
    let next = db.select_one(
        "SELECT coalesce(max(agent_ordinal) + 1, 0) FROM entry WHERE agent = ?1",
        params![agent],
    )?;
    Ok(u64_of(next.unwrap_or_default()))
}

/// The four index scans: from either end and past a bound in either direction.
/// In a sorted list the key breaks ties, in the same direction as the column.
macro_rules! paged_sql {
    ($select:literal, $filter:literal, $key:literal) => {
        paged_sql!(@ concat!($select, " WHERE ", $filter), $key, "?")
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
/// reads its way: a bound, if present, follows `params`.
pub(super) fn paged<K: Sql<How>, How, T>(
    db: &Db,
    page: Page<K>,
    [first, after, before, last]: [&'static str; 4],
    mut params: Vec<Value>,
    limit: usize,
    map: impl FnMut(&Row) -> DbResult<T>,
) -> DbResult<Vec<T>> {
    let (sql, bound, descending) = match page {
        Page::First => (first, None, false),
        Page::After(key) => (after, Some(key), false),
        Page::Before(key) => (before, Some(key), true),
        Page::Last => (last, None, true),
    };
    if let Some(key) = bound {
        params.push(key.sql());
    }
    let mut rows = db.query_up_to(sql, params, limit, map)?;
    if descending {
        rows.reverse();
    }
    Ok(rows)
}

/// A position in an agent's list, read from and bound to the very same index.
pub(super) trait Bound: Sized {
    type Key: Copy + Cell;
    type Column: Copy;

    fn queries(
        column: Self::Column,
        stopped: Option<i64>,
        params: &mut Vec<Value>,
    ) -> [&'static str; 4];
    fn bind(self, agent: i64) -> (Self::Column, Vec<Value>);
    fn at(column: Self::Column, key: Self::Key, cells: &mut Cells<'_>) -> DbResult<Self>;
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
        let mut cells = Cells::of(row);
        let key = cells.read()?;
        keys.push(key);
        if keys.len() == limit {
            boundary = Some(B::at(column, key, &mut cells)?);
        }
        Ok(ControlFlow::Continue(()))
    })?;
    if reverse {
        keys.reverse();
    }
    Ok((keys, boundary.filter(|_| more)))
}

/// The generated time columns index a missing time as -1.
fn time(cells: &mut Cells<'_>) -> DbResult<Option<i64>> {
    let millis = cells.integer()?;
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

    fn at(column: RequestColumn, request: RequestSeq, cells: &mut Cells<'_>) -> DbResult<Self> {
        let value = match column {
            RequestColumn::Number => RequestValue::Number,
            RequestColumn::State => RequestValue::State(cells.read()?),
            RequestColumn::Attempts => RequestValue::Attempts(cells.read()?),
            RequestColumn::Input => RequestValue::Input(cells.read()?),
            RequestColumn::Output => RequestValue::Output(cells.read()?),
            RequestColumn::Took => RequestValue::Took(time(cells)?),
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
            "agent = ?1",
            "agent_ordinal"
        ),
        params![row],
        limit,
        |row| {
            let (seq, ordinal) = Cells::of(row).read()?;
            Ok((seq, u64_of(ordinal)))
        },
    )?;
    let first = first_ordinal(entries.first().map(|(_, ordinal)| *ordinal), page);
    let seqs: Vec<_> = entries.into_iter().map(|(seq, _)| seq).collect();
    let records = decode_records(db, session, Scope::Only(&seqs))?;
    let mut selected = Selected::default();
    for record in &records {
        let role = match &record.event {
            SessionEvent::MessageCommitted { message } => Some(message.kind()),
            _ => None,
        };
        selected.include(record.sequence, record.event.kind(), role);
    }
    let range = seqs.first().copied().zip(seqs.last().copied());
    let (facts, _) = selected.facts(db, agent, row, range, Some(&records))?;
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
        Some(row) => db
            .select_one(
                "SELECT agent_ordinal FROM entry WHERE seq = ?1 AND agent = ?2",
                params![record, row],
            )?
            .map(u64_of),
        None => None,
    };
    let page = match ordinal {
        Some(ordinal) if ordinal > 0 => Page::After(ordinal - 1),
        _ => Page::First,
    };
    Ok((page, transcript_page(db, session, agent, row, page, limit)?))
}

fn first_ordinal(first: Option<u64>, page: Page<u64>) -> u64 {
    match (first, page) {
        (Some(ordinal), _) => ordinal,
        (None, Page::After(ordinal)) => ordinal.saturating_add(1),
        // Nothing before a bound, or at all, starts at 0.
        (None, _) => 0,
    }
}

/// Read the index before choosing any payloads. A tool result has no row of
/// its own; only the call it answers can need its content, even across pages.
pub(in crate::session) fn conversation(
    db: &Db,
    agent: &AgentId,
    page: Page<u64>,
    limit: usize,
) -> DbResult<ConversationPage> {
    let Some(row) = agent_row(db, agent)? else {
        return Ok(ConversationPage {
            first: 0,
            records: Vec::new(),
            facts: PageFacts::default(),
        });
    };
    let mut selected = Selected::default();
    let mut users = Vec::new();
    let mut assistants = Vec::new();
    let mut other = Vec::new();
    let mut completed = Vec::new();
    enum Content {
        Position,
        Request,
        Job(JobId),
        User(i64),
        Assistant(i64),
        Status(String),
        Completed(i64, MessageSeq),
        Entry,
    }
    let entries = paged(
        db,
        page,
        paged_sql!(
            "SELECT e.seq, e.agent_ordinal, e.kind, e.created_millis, c.message, m.role, j.id, \
               CASE e.kind WHEN ?2 THEN (SELECT text FROM entry_text WHERE entry = e.seq) \
                 WHEN ?3 THEN (SELECT mc.entry FROM model_response r \
                   JOIN message_commit mc ON mc.message = r.message WHERE r.entry = e.seq) END \
             FROM entry e LEFT JOIN message_commit c ON c.entry = e.seq \
             LEFT JOIN message m ON m.id = c.message LEFT JOIN job j ON j.created = e.seq AND j.root",
            "e.agent = ?1",
            "e.agent_ordinal"
        ),
        params![row, EntryKind::Status, EntryKind::ResponseCompleted],
        limit,
        |row| {
            let mut cells = Cells::of(row);
            let (entry, ordinal, kind, millis) = cells.read()?;
            let seq = sequence(entry);
            let role = match kind {
                EntryKind::MessageCommitted => Some(Cells::from(row, 5).read()?),
                _ => None,
            };
            selected.include(seq, kind, role);
            let content = match (kind, role) {
                (EntryKind::ModelRequested, _) => Content::Request,
                (EntryKind::JobCreated, _) => match Cells::from(row, 6).read()? {
                    Some(id) => {
                        selected.jobs.push(seq);
                        Content::Job(id)
                    }
                    None => Content::Position,
                },
                (_, Some(MessageRole::User)) => {
                    let id = cells.integer()?;
                    users.push(id);
                    Content::User(id)
                }
                (_, Some(MessageRole::Assistant)) => {
                    let id = cells.integer()?;
                    assistants.push(id);
                    Content::Assistant(id)
                }
                (EntryKind::Status, _) => Content::Status(Cells::from(row, 7).read()?),
                (EntryKind::ResponseCompleted, _) => {
                    completed.push(entry);
                    Content::Completed(entry, Cells::from(row, 7).read()?)
                }
                (
                    EntryKind::AgentFailed | EntryKind::Compaction | EntryKind::CompactionFailed,
                    _,
                ) => {
                    other.push(seq);
                    Content::Entry
                }
                _ => Content::Position,
            };
            Ok((seq, u64_of(ordinal), millis, content))
        },
    )?;
    let first = first_ordinal(entries.first().map(|entry| entry.1), page);
    let range = entries
        .first()
        .zip(entries.last())
        .map(|(first, last)| (first.0, last.0));
    let (facts, first_admitted) = selected.facts(db, agent, row, range, None)?;
    let mut users = batch(&users, |scope| message::users(db, scope))?;
    let mut assistants = batch(&assistants, |scope| message::assistants(db, scope, false))?;
    let mut reasoning = batch(&completed, |scope| requests::reasoning(db, scope))?;
    let mut other = decode_records(db, agent.session(), Scope::Only(&other))?.into_iter();
    let mut records = Vec::with_capacity(entries.len());
    for (sequence, _, timestamp_millis, content) in entries {
        let entry = |event| {
            ConversationRecord::Entry(Arc::new(EventRecord {
                sequence,
                timestamp_millis,
                agent: agent.clone(),
                event,
            }))
        };
        records.push(match content {
            Content::Position => ConversationRecord::Position(sequence),
            Content::Request => ConversationRecord::Request(sequence),
            Content::Job(job) => ConversationRecord::Job(sequence, job),
            Content::Status(message) => entry(SessionEvent::Status { message }),
            Content::Completed(id, message) => ConversationRecord::Completed {
                sequence,
                message,
                at: timestamp_millis,
                reasoning: take(&mut reasoning, id),
            },
            Content::User(id) => entry(SessionEvent::MessageCommitted {
                message: Message::User(take(&mut users, id)),
            }),
            Content::Assistant(id) => ConversationRecord::Reply {
                sequence,
                items: Arc::new(take(&mut assistants, id)),
                first_admitted: first_admitted.get(&sequence).copied(),
            },
            Content::Entry => ConversationRecord::Entry(
                other
                    .next()
                    .ok_or_else(|| corrupt("missing conversation entry"))?,
            ),
        });
    }
    Ok(ConversationPage {
        first,
        records,
        facts,
    })
}

fn batch<T: Default>(ids: &[i64], load: impl FnOnce(&Scope<String>) -> DbResult<T>) -> DbResult<T> {
    if ids.is_empty() {
        return Ok(T::default());
    }
    load(&Scope::Only(ids).bind()?)
}

#[derive(Default)]
struct Selected {
    assistant: Vec<RecordSeq>,
    tools: Vec<RecordSeq>,
    requests: Vec<RecordSeq>,
    failed: Vec<RecordSeq>,
    jobs: Vec<RecordSeq>,
}

impl Selected {
    fn include(&mut self, sequence: RecordSeq, kind: EntryKind, role: Option<MessageRole>) {
        match (kind, role) {
            (EntryKind::ModelRequested, _) => self.requests.push(sequence),
            (EntryKind::AgentFailed, _) => self.failed.push(sequence),
            (EntryKind::MessageCommitted, Some(MessageRole::Assistant)) => {
                self.assistant.push(sequence)
            }
            (EntryKind::MessageCommitted, Some(MessageRole::Tool)) => self.tools.push(sequence),
            _ => (),
        }
    }

    /// Facts shared by both reads. Only the historical read has already decoded
    /// the tool messages themselves, and wants results even for admitted calls.
    fn facts(
        mut self,
        db: &Db,
        agent: &AgentId,
        row: i64,
        range: Option<(RecordSeq, RecordSeq)>,
        history: Option<&[Arc<EventRecord>]>,
    ) -> DbResult<(PageFacts, HashMap<RecordSeq, Position>)> {
        let mut first_admitted = HashMap::new();
        let Some((first, last)) = range else {
            return Ok((PageFacts::default(), first_admitted));
        };
        // Only the last request before this page can still change. Include it if this
        // page moved it to its phase or superseded it, even without an assistant reply.
        let previous = db.select_one::<RecordSeq>(
            "SELECT request FROM request_state WHERE request = (\
               SELECT request FROM request_state WHERE agent = ?1 AND request < ?2 \
               ORDER BY request DESC LIMIT 1) AND (?4 OR phased BETWEEN ?2 AND ?3)",
            params![row, first, last, !self.requests.is_empty()],
        )?;
        self.requests.extend(previous);
        let assistant = json(&self.assistant)?;
        let mut facts = PageFacts::default();
        if !self.assistant.is_empty() {
            db.scan(
                "SELECT a.answer, a.request, t.created_millis FROM answer_turn a \
                 LEFT JOIN entry t ON t.seq = a.turn WHERE a.answer IN (SELECT value FROM json_each(?1))",
                params![&assistant],
                |row| {
                    let (message, request, turn) = Cells::of(row).read()?;
                    let answer = Answer { request, turn };
                    self.requests.push(answer.request.into());
                    facts.answers.insert(message, answer);
                    DbResult::Ok(ControlFlow::Continue(()))
                },
            )?;
        }
        facts.requests = super::requests::requests_at(db, agent, &self.requests)?;
        // Match calls by item, never by a reusable provider id alone. The first
        // branch follows the page's calls forward. The other two follow a result
        // without a job, or the job itself, back to a call on an earlier page.
        if !self.assistant.is_empty() || !self.tools.is_empty() || !self.jobs.is_empty() {
            let mut missing = Vec::new();
            db.scan(
                "SELECT mc.entry, c.call_id, CASE WHEN j.id IS NOT NULL THEN i.position END, \
                   rc.entry, r.message FROM message_commit mc \
                 JOIN assistant_item i ON i.message = mc.message JOIN tool_call c ON c.item = i.id \
                 LEFT JOIN job j ON j.origin_call = c.item \
                 LEFT JOIN tool_result r ON r.call = c.item AND (?5 OR j.id IS NULL) \
                 LEFT JOIN message_commit rc ON rc.message = r.message \
                 WHERE mc.entry IN (SELECT value FROM json_each(?1)) \
                   AND (j.id IS NOT NULL OR rc.entry IS NOT NULL) \
                 UNION ALL SELECT mc.entry, c.call_id, NULL, rc.entry, r.message \
                 FROM message_commit rc JOIN tool_result r ON r.message = rc.message \
                 JOIN tool_call c ON c.item = r.call JOIN assistant_item i ON i.id = c.item \
                 JOIN message_commit mc ON mc.message = i.message \
                 WHERE rc.entry IN (SELECT value FROM json_each(?2)) AND mc.entry < ?4 \
                   AND NOT EXISTS (SELECT 1 FROM job WHERE origin_call = c.item) \
                 UNION ALL SELECT mc.entry, c.call_id, i.position, NULL, NULL \
                 FROM job j JOIN tool_call c ON c.item = j.origin_call \
                 JOIN assistant_item i ON i.id = c.item JOIN message_commit mc ON mc.message = i.message \
                 WHERE j.created IN (SELECT value FROM json_each(?3)) AND mc.entry < ?4",
                params![assistant, json(&self.tools)?, json(&self.jobs)?, first, history.is_some()],
                |row| {
                    let mut cells = Cells::of(row);
                    let at = cells.read::<RecordSeq>()?;
                    let call = (at.message(), cells.read::<String>()?);
                    let position = cells.read::<Option<i64>>()?;
                    let result = cells.read::<Option<RecordSeq>>()?;
                    if let Some(position) = position {
                        if history.is_none() && at >= first {
                            let position = message::position(position)?;
                            let leading = first_admitted.entry(at).or_insert(position);
                            *leading = (*leading).min(position);
                        }
                        if result.is_none() {
                            facts.admitted.insert(call);
                            return Ok(ControlFlow::Continue(()));
                        }
                        facts.admitted.insert(call.clone());
                    }
                    if let Some(sequence) = result {
                        if let Some(records) = history
                            && let Ok(at) = records.binary_search_by_key(&sequence, |record| record.sequence)
                            && let SessionEvent::MessageCommitted { message: Message::Tool(result) } = &records[at].event
                        {
                            facts.results.insert(call, result.clone());
                        } else {
                            missing.push((call, cells.integer()?));
                        }
                    }
                    DbResult::Ok(ControlFlow::Continue(()))
                },
            )?;
            if !missing.is_empty() {
                let ids: Vec<_> = missing.iter().map(|(_, id)| *id).collect();
                let mut read = message::results(db, &Scope::Only(json(&ids)?))?;
                for (call, id) in missing {
                    let result = read.remove(&id).ok_or_else(|| corrupt("missing result"))?;
                    facts.results.insert(call, result);
                }
            }
        }
        if !self.failed.is_empty() {
            facts.reported = db.select(
                "SELECT entry FROM failed_turn WHERE entry IN (SELECT value FROM json_each(?1))",
                params![json(&self.failed)?],
            )?.into_iter().collect();
        }
        Ok((facts, first_admitted))
    }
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

    fn at(column: JobColumn, job: JobId, cells: &mut Cells<'_>) -> DbResult<Self> {
        let value = match column {
            JobColumn::Number => JobValue::Number,
            JobColumn::Tool => JobValue::Tool(cells.read()?),
            JobColumn::State => JobValue::State(cells.read()?),
            JobColumn::Started => JobValue::Started(time(cells)?),
            JobColumn::Took(now) => JobValue::Took {
                now,
                millis: time(cells)?,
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
        paged_sql!("SELECT id FROM job", "parent = ?1", "id"),
        params![parent],
        limit,
        |row| Cells::of(row).read(),
    )
}

/// The newest matching jobs in id order, and how many older matches remain.
pub(in crate::session) fn newest_jobs(
    db: &Db,
    filter: &JobFilter,
    limit: usize,
) -> DbResult<(Vec<JobId>, usize)> {
    let owner = if let Some(agent) = &filter.owner {
        let Some(row) = agent_row(db, agent)? else {
            return Ok((Vec::new(), 0));
        };
        Some(row)
    } else {
        None
    };
    let through = filter.before.map_or(u64::MAX, |id| id.get() - 1);
    let mut older = 0;
    // Keep only the page. Seek backwards by id, then count below the page
    // only if it filled. Most older ids precede both the call and its script.
    let jobs = db.query(
        "WITH matching AS NOT MATERIALIZED (\
           SELECT id FROM job WHERE (?1 IS NULL OR agent = ?1) AND (?2 IS NULL OR tool = ?2) \
             AND (id < ?3 OR id NOT IN (SELECT value FROM json_each(?4)))), \
         page AS (SELECT id FROM matching WHERE id <= ?5 ORDER BY id DESC LIMIT ?6) \
         SELECT id, (SELECT count(*) FROM matching \
                     WHERE id < (SELECT min(id) FROM page HAVING count(*) = ?6)) \
         FROM page ORDER BY id",
        params![
            owner,
            filter.tool.as_ref(),
            filter.except.iter().min().map(|id| id.get()),
            json(&filter.except)?,
            through,
            limit
        ],
        |row| {
            let (job, count) = Cells::of(row).read::<(JobId, i64)>()?;
            older = usize::try_from(count).unwrap_or_default();
            Ok(job)
        },
    )?;
    Ok((jobs, older))
}

/// Every agent the session started, as [`AgentSummary`] describes it.
pub(in crate::session) fn agent_summaries(db: &Db, session: SessionId) -> DbResult<AgentsPage> {
    let through = counters(db)?.newest;
    let agents = agent_paths(db, session, Scope::All)?;
    // Its brief is the first user message it was given with text.
    let rows = db.query(
        "SELECT s.agent, e.seq, s.profiled, s.granted, s.todos, \
           CASE WHEN NOT EXISTS (SELECT 1 FROM job_transition r WHERE r.job = a.owner_job \
             AND r.state = ?5 AND r.entry > s.outcome_entry) THEN s.outcome_entry END, \
           (SELECT u.seq FROM entry u JOIN message_commit c ON c.entry = u.seq \
            JOIN message m ON m.id = c.message \
            WHERE u.agent = s.agent AND u.kind = ?2 AND m.role = ?3 AND EXISTS \
              (SELECT 1 FROM user_part p WHERE p.message = m.id AND p.kind = ?4) \
            ORDER BY u.seq LIMIT 1), \
           t.created_millis, d.created_millis, b.created_millis \
         FROM agent_state s JOIN agent a ON a.id = s.agent \
         JOIN entry e ON e.agent = s.agent AND e.kind = ?1 \
         LEFT JOIN entry t ON t.seq = s.finished LEFT JOIN entry d ON d.seq = s.finished_entry \
         LEFT JOIN entry b ON b.seq = s.turn ORDER BY s.agent",
        params![
            EntryKind::AgentStarted,
            EntryKind::MessageCommitted,
            MessageRole::User,
            skyhook_display::session::UserPartKind::Text,
            skyhook_display::job::JobTransition::Running
        ],
        |row| {
            let mut cells = Cells::of(row);
            let agent = agents.get(&cells.integer()?).cloned();
            let mut records = Vec::with_capacity(6);
            for _ in 0..6 {
                records.extend(cells.read::<Option<RecordSeq>>()?);
            }
            records.sort_unstable();
            records.dedup();
            let finished = cells.read::<Option<i64>>()?.zip(cells.read()?);
            let agent = agent.ok_or_else(|| corrupt("an agent's state names no agent"))?;
            Ok((agent, records, finished, cells.read()?))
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
        let ended = SessionEvent::AgentFailed {
            failure: failure.clone(),
        };
        let seqs = fixture
            .commit(vec![(root.clone(), failed), (root.clone(), ended)])
            .unwrap();
        let outlined = |fixture: &Fixture| {
            let page = agent_summaries(&fixture.db, root.session()).unwrap();
            page.agents[0].outline.failure.clone()
        };
        // Its agent reads as failed only until it asks again.
        assert_eq!(outlined(&fixture), Some(failure));
        let next = fixture.one(root.clone(), requested(context));
        assert_eq!(outlined(&fixture), None);

        // Catch-up can start at the failure, or just after it if the old live
        // request was still the only copy of its final phase.
        let read = |first, size| {
            let (bound, history) =
                transcript_at(&fixture.db, root.session(), &root, first, size).unwrap();
            let page = conversation(&fixture.db, &root, bound, size).unwrap();
            assert_eq!(page.facts, history.facts);
            page.facts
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

    /// A restarted job can fail before its child makes another request. Neither a
    /// live outline nor a fresh read should blame the previous invocation's provider.
    #[test]
    fn a_childs_failure_belongs_to_one_invocation() {
        use crate::session::tests::child_started;
        use skyhook_display::job::{JobEnd, JobTransition};
        use skyhook_display::provider::ProviderErrorKind;
        use skyhook_display::session::{Failure, Outlines};
        use skyhook_tools::target::ExecutionLocation;

        let mut fixture = Fixture::new();
        let root = fixture.start("/w");
        let child = root.child(1);
        let job = JobId::new(1).unwrap();
        let running = SessionEvent::JobStateChanged {
            job,
            state: JobTransition::Running,
        };
        let failed = SessionEvent::JobFinished {
            job,
            state: JobEnd::Failed,
            diagnostic: None,
            images: Vec::new(),
            outcome: None,
        };
        fixture.one(root.clone(), job_created(job, JobRole::Agent));
        fixture.one(root.clone(), running.clone());
        let location = ExecutionLocation::root("/w".into());
        fixture.one(child.clone(), child_started(Some(job), location));
        let failure = Failure::Provider("slow down".into(), ProviderErrorKind::RateLimited);
        fixture.one(
            child.clone(),
            SessionEvent::AgentFailed {
                failure: failure.clone(),
            },
        );
        fixture.one(root.clone(), failed.clone());
        let read = |fixture: &Fixture| {
            Outlines::read(agent_summaries(&fixture.db, root.session()).unwrap())
        };
        let mut live = read(&fixture);
        assert_eq!(live.untold(job, JobState::Failed), Some(&failure));

        fixture.one(root.clone(), running);
        fixture.one(root.clone(), failed);
        for record in &fixture.records {
            live.fold(record);
        }
        for outlines in [live, read(&fixture)] {
            assert_eq!(outlines.get(&child).unwrap().failure, None);
            assert_eq!(outlines.untold(job, JobState::Failed), None);
        }
    }

    /// A job takes over a call even across page boundaries. A later call can use
    /// the same provider id and still need its own original result.
    #[test]
    fn conversation_pages_settle_calls_without_repeating_job_content() {
        use crate::session::db::tests::{call, result};
        use crate::session::tests::committed;
        use skyhook_display::provider::protocol::{AssistantItem, ToolCall};
        use skyhook_display::session::{Fact, ModelCallOrigin, Presented, ResidentLedger};

        let mut fixture = Fixture::new();
        let agent = fixture.start("/w");
        let mut append = |event| fixture.one(agent.clone(), event);
        let text = AssistantItem::text("answer", 5, "working");
        let first = append(committed(Message::Assistant(vec![
            call("a", "read"),
            text.clone(),
        ])))
        .message();
        let job = JobId::new(1).unwrap();
        let mut spec = crate::tests::job_spec("read");
        spec.origin = Some(ModelCallOrigin {
            message: first,
            call_id: "a".into(),
        });
        append(SessionEvent::job_created(job, Arc::new(spec)));
        append(result("a", "read", Vec::new()));
        let write = ToolCall::new("a", "write", serde_json::json!({"path": "other"})).unwrap();
        let write = AssistantItem::tool_call("item-a", 0, write);
        let reused = append(committed(Message::Assistant(vec![write.clone()]))).message();
        append(result("a", "write", Vec::new()));

        let history =
            |size| transcript(&fixture.db, agent.session(), &agent, Page::Last, size).unwrap();
        let result = history(1).facts.results;
        let history = history(5);
        let page = conversation(&fixture.db, &agent, Page::Last, 5).unwrap();
        assert_eq!(page.first, history.first);
        assert_eq!(page.records.len(), history.records.len());
        let mut live = PageFacts::default();
        let mut ledger = ResidentLedger::default();
        for (saved, record) in page.records.iter().zip(&history.records) {
            assert_eq!(saved.sequence(), record.sequence);
            live.observe_conversation(record, ledger.fold(record).fact, None, |_| true);
        }
        assert_eq!(live, page.facts);
        let made = (first, "a".to_owned());
        let later = (reused, "a".to_owned());
        assert_eq!(history.facts.results[&made].name, "read");
        assert_eq!(page.facts.results.len(), 1);
        assert_eq!(result[&later].name, "write");
        assert_eq!(page.facts.results, result);
        let [read, unadmitted] = [0, 3].map(|at: usize| match page.records[at].presented() {
            Presented::Assistant(reply) => reply,
            _ => panic!("expected a reply at {at}"),
        });
        assert!(!read.answers());
        assert!(read.first().is_none());
        assert_eq!(read.items, [text]);
        assert_eq!(unadmitted.items, [write]);

        let facts = |at| conversation(&fixture.db, &agent, at, 1).unwrap().facts;
        let after = |offset| Page::After(page.first + offset);
        let admission = facts(after(0));
        assert!(admission.admitted.contains(&made));
        assert!(facts(after(1)).results.is_empty());
        assert!(facts(Page::Before(page.first + 1)).admitted.contains(&made));
        assert_eq!(facts(after(2)).results, result);
        assert_eq!(facts(Page::Last).results, result);
        // The result can be observed while a gap still hides the admission.
        let mut waiting = PageFacts::default();
        let answer = &history.records[2];
        waiting.observe_conversation(answer, Some(Fact::Answered(first)), None, |_| true);
        assert!(waiting.results.contains_key(&made));
        waiting.merge_conversation(admission);
        assert!(waiting.results.is_empty());
        fixture.assert_round_trip();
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
        fixture.one(root.clone(), SessionEvent::job_created(nested, spec.into()));
        fixture.one(child, job_created(foreign, JobRole::Tool));
        fixture.one(root.clone(), job_created(last, JobRole::Tool));

        let read = |before, except: &[JobId], limit| {
            let filter = JobFilter {
                before,
                except: except.to_vec(),
                ..JobFilter::owned(&root)
            };
            newest_jobs(&fixture.db, &filter, limit).unwrap()
        };
        let except = [script, script, foreign, unknown];
        assert_eq!(read(None, &except, 0), (vec![], 0));
        assert_eq!(read(None, &except, 2), (vec![nested, last], 1));
        assert_eq!(read(Some(nested), &except, 2), (vec![launch], 0));
        for limit in [3, usize::MAX] {
            assert_eq!(read(None, &except, limit), (vec![launch, nested, last], 0));
        }
        assert_eq!(read(Some(last), &[], 2), (vec![script, nested], 1));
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
