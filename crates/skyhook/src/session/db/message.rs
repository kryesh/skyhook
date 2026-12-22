//! Blobs and messages: committed conversation content and the runtime parts within it.

use std::{borrow::Cow, collections::HashMap};

use super::{decode::*, encode::*, *};
use skyhook_base::path::TargetPath;
use skyhook_display::{
    job::{AgentMessage, AgentProgress},
    provider::protocol::{
        AssistantItem, ItemKind, Position, Provenance, Replay, TextBlock, ToolCall, ToolResult,
    },
    session::{
        HostCursor, HostEvent, JobEvent, JobEventKind, Message, MessageRole, RuntimeState,
        SessionEvent, StateJob, StateJobKind, TodoItem, UserPart, UserPartKind,
    },
};
use skyhook_media::{AttachmentRef, BlobDigest, BlobRef, ImageRef, TextRef};

impl Encoder {
    /// Insert a message committed by the entry's agent; a tool result binds to that agent's
    /// latest committed call of the same id that has no result yet.
    pub(super) fn message_for(
        &mut self,
        db: &Db,
        entry: Entry,
        message: &Message,
    ) -> DbResult<i64> {
        let Message::Tool(result) = message else {
            return self.message(db, message, entry.todos);
        };
        let (call, name) = db
            .query_row(
                "SELECT c.item, c.name FROM tool_call c \
                 JOIN assistant_item i ON i.id = c.item \
                 JOIN message_commit m ON m.message = i.message \
                 JOIN entry e ON e.seq = m.entry \
                 WHERE e.agent = ?1 AND c.call_id = ?2 \
                 AND NOT EXISTS (SELECT 1 FROM tool_result r WHERE r.call = c.item) \
                 ORDER BY m.entry DESC LIMIT 1",
                params![entry.agent, &result.call_id],
                |row| Ok((row.get::<i64>(0)?, row.get::<String>(1)?)),
            )?
            .ok_or_else(|| rejected("tool result answers no open committed call"))?;
        if name != result.name {
            return Err(rejected("tool result name differs from its call"));
        }
        let message = message_row(db, MessageRole::Tool)?;
        tool_result(db, message, call, result)?;
        Ok(message)
    }

    pub(super) fn message(
        &mut self,
        db: &Db,
        message: &Message,
        todos: Option<RecordSeq>,
    ) -> DbResult<i64> {
        if let Message::Tool(_) = message {
            return Err(rejected(
                "tool results are only stored as committed agent messages",
            ));
        }
        let id = message_row(db, message.kind())?;
        match message {
            Message::User(parts) => {
                for (position, part) in parts.iter().enumerate() {
                    let (text, attachment) = match part {
                        UserPart::Text { text }
                        | UserPart::ParentInput { text }
                        | UserPart::Compaction { text } => (Some(text), None),
                        UserPart::Attachment { attachment } => (None, Some(attachment)),
                        UserPart::JobEvents { .. } => (None, None),
                    };
                    let (blob, format, file) = match attachment {
                        Some(AttachmentRef::Text(text)) => {
                            (Some(&text.blob), None, text.file.clone())
                        }
                        Some(AttachmentRef::Image(image)) => {
                            (Some(&image.blob), Some(image.format), image.file.clone())
                        }
                        None => (None, None, None),
                    };
                    let blob = blob.map(|blob| blob.sha256.to_bytes().to_vec());
                    let row = db.insert(
                        "INSERT INTO user_part (message, position, kind, text, blob, \
                         image_format, file) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                        params![id, position, part.kind(), text, blob, format, file],
                    )?;
                    if let UserPart::JobEvents { events } = part {
                        job_events(db, row, events)?;
                    }
                }
            }
            Message::Assistant(items) => {
                for item in items {
                    assistant_item(db, id, item)?;
                }
            }
            Message::State(state) => self.state(db, id, state, todos)?,
            Message::Tool(_) => {}
        }
        Ok(id)
    }

    fn state(
        &mut self,
        db: &Db,
        message: i64,
        state: &RuntimeState,
        todos: Option<RecordSeq>,
    ) -> DbResult<()> {
        if state.todos.is_empty() != todos.is_none() {
            return Err(rejected("state todos do not match their edition reference"));
        }
        let target = self.target(db, &state.location.target)?;
        db.execute(
            "INSERT INTO message_state (message, time, location_target, location_workspace, host, todos) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                message,
                state.time.timestamp_millis(),
                target,
                state.location.workspace.as_str(),
                state
                    .host
                    .as_ref()
                    .map(skyhook_base::newtype::Prose::as_str),
                todos
            ],
        )?;
        self.state_jobs(db, message, &state.jobs, None, &mut 0)
    }

    /// Jobs in pre-order, each child naming its parent's position.
    fn state_jobs(
        &mut self,
        db: &Db,
        message: i64,
        jobs: &[StateJob],
        parent: Option<u64>,
        next: &mut u64,
    ) -> DbResult<()> {
        for job in jobs {
            let position = *next;
            *next += 1;
            let target = job
                .target
                .as_ref()
                .map(|target| self.target(db, target))
                .transpose()?;
            let (tool, progress) = match &job.kind {
                StateJobKind::Agent { progress } => (None, Some(*progress)),
                StateJobKind::Tool { tool } => (Some(tool), None),
            };
            db.execute(
                "INSERT INTO message_state_job (message, position, parent_position, job, tool, \
                 name, state, target, workspace, age_seconds, turns, tool_calls) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                params![
                    message,
                    position,
                    parent,
                    job.job.get(),
                    tool,
                    job.name.as_ref(),
                    job.state,
                    target,
                    job.workspace.as_str(),
                    job.age_seconds,
                    progress.map(|progress| progress.turns),
                    progress.map(|progress| progress.tool_calls),
                ],
            )?;
            self.state_jobs(db, message, &job.children, Some(position), next)?;
        }
        Ok(())
    }
}

fn message_row(db: &Db, role: MessageRole) -> DbResult<i64> {
    db.insert("INSERT INTO message (role) VALUES (?1)", params![role])
}

fn job_events(db: &Db, part: i64, events: &[JobEvent]) -> DbResult<()> {
    for (position, event) in events.iter().enumerate() {
        match event {
            JobEvent::Message(message) => {
                db.execute(
                    "INSERT INTO user_part_job_event (part, position, kind, job, name, \
                     source, text) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    params![
                        part,
                        position,
                        JobEventKind::Message,
                        message.id.get(),
                        message.name.as_ref(),
                        message.message,
                        &message.text
                    ],
                )?;
            }
            JobEvent::Job(view) => {
                let job = view
                    .id
                    .ok_or_else(|| rejected("job event view names no job"))?;
                db.execute(
                    "INSERT INTO user_part_job_event (part, position, kind, job, view) \
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![part, position, JobEventKind::Job, job.get(), json(view)?],
                )?;
            }
            JobEvent::Host(host) => {
                db.execute(
                    "INSERT INTO user_part_job_event (part, position, kind, cursor, view) \
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![
                        part,
                        position,
                        JobEventKind::Host,
                        host.through.get(),
                        json(&host.view)?
                    ],
                )?;
            }
            JobEvent::Edited { paths } => {
                db.execute(
                    "INSERT INTO user_part_job_event (part, position, kind) VALUES (?1, ?2, ?3)",
                    params![part, position, JobEventKind::Edited],
                )?;
                for (ordinal, path) in paths.iter().enumerate() {
                    db.execute(
                        "INSERT INTO user_part_job_event_path (part, position, ordinal, path) \
                         VALUES (?1, ?2, ?3, ?4)",
                        params![part, position, ordinal, path.as_str()],
                    )?;
                }
            }
        }
    }
    Ok(())
}

fn assistant_item(db: &Db, message: i64, item: &AssistantItem) -> DbResult<()> {
    let id = db.insert(
        "INSERT INTO assistant_item (message, position, provider_id, kind) \
         VALUES (?1, ?2, ?3, ?4)",
        params![message, item.position().get(), item.id(), item.kind()],
    )?;
    if let Some(replay) = item.replay() {
        db.execute(
            "INSERT INTO reasoning_replay (item, format, model, scope, payload, binding) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                id,
                replay.provenance.format,
                &replay.provenance.model,
                &replay.provenance.scope,
                json(&replay.payload)?,
                replay.binding
            ],
        )?;
    }
    match item {
        AssistantItem::Text { blocks, .. } | AssistantItem::Reasoning { blocks, .. } => {
            for block in blocks {
                db.execute(
                    "INSERT INTO assistant_block (item, position, provider_id, text) \
                     VALUES (?1, ?2, ?3, ?4)",
                    params![id, block.position.get(), &block.id, block.text.clone()],
                )?;
            }
        }
        AssistantItem::ToolCall { call, .. } => {
            db.execute(
                "INSERT INTO tool_call (item, call_id, name, arguments) VALUES (?1, ?2, ?3, ?4)",
                params![id, call.id(), call.name(), json(call.arguments())?],
            )?;
        }
    }
    Ok(())
}

fn tool_result(db: &Db, message: i64, call: i64, result: &ToolResult) -> DbResult<()> {
    db.execute(
        "INSERT INTO tool_result (message, call, result, is_error) VALUES (?1, ?2, ?3, ?4)",
        params![message, call, json(&result.result)?, result.is_error],
    )?;
    for (position, image) in result.images.iter().enumerate() {
        image_row(
            db,
            "tool_result_image",
            "result",
            message as u64,
            position,
            image,
        )?;
    }
    Ok(())
}

pub(super) fn image_row(
    db: &Db,
    table: &str,
    owner: &str,
    id: u64,
    position: usize,
    image: &ImageRef,
) -> DbResult<()> {
    let blob = image.blob.sha256.to_bytes().to_vec();
    db.execute(
        format!(
            "INSERT INTO {table} ({owner}, position, blob, format, file) VALUES (?1, ?2, ?3, ?4, ?5)"
        ),
        params![id, position, blob, image.format, image.file.clone()],
    )?;
    Ok(())
}

pub(super) fn todos(db: &Db, entry: u64, items: &[TodoItem]) -> DbResult<()> {
    for (position, item) in items.iter().enumerate() {
        db.execute(
            "INSERT INTO todo_item (entry, position, text, status) VALUES (?1, ?2, ?3, ?4)",
            params![entry, position, &item.text, item.status],
        )?;
    }
    Ok(())
}

type Editions = HashMap<i64, Vec<TodoItem>>;

pub(super) fn editions(db: &Db, scope: &Scope<String>, owner: Owner) -> DbResult<Editions> {
    let query = scope.query(
        "SELECT entry, text, status FROM todo_item {scope} ORDER BY entry, position",
        owner,
    );
    grouped(db, query, |row| {
        Ok(TodoItem {
            text: parsed(row.get(1)?)?,
            status: enum_column(row, 2)?,
        })
    })
}

/// A state job row before its children are attached: position, parent position, job.
type StateJobRow = (u64, Option<u64>, StateJob);

#[derive(Default)]
pub(super) struct Messages(HashMap<i64, Message>);

fn blob(sha256: Vec<u8>, bytes: u64) -> DbResult<BlobRef> {
    Ok(BlobRef {
        sha256: BlobDigest::from_bytes(crate::db::bytes(sha256)?),
        bytes,
    })
}

/// An image slot selected as (blob, length(blob bytes), format, file) from column `at`.
pub(super) fn image(row: &Row, at: i32) -> DbResult<ImageRef> {
    Ok(ImageRef {
        blob: blob(row.get(at)?, row.get(at + 1)?)?,
        format: enum_column(row, at + 2)?,
        file: row.get(at + 3)?,
    })
}

pub(super) fn position(value: i64) -> DbResult<Position> {
    u32::try_from(value)
        .map(Position::from)
        .map_err(|_| corrupt("position does not fit"))
}

/// The jobs under `parent` from pre-order `rows`, each followed by its descendants.
fn state_tree(
    rows: &mut std::iter::Peekable<impl Iterator<Item = StateJobRow>>,
    parent: Option<u64>,
) -> Vec<StateJob> {
    let mut jobs = Vec::new();
    while let Some((position, _, job)) = rows.next_if(|(_, above, _)| *above == parent) {
        jobs.push(StateJob {
            children: state_tree(rows, Some(position)),
            ..job
        });
    }
    jobs
}

fn state_job(row: &Row) -> DbResult<StateJobRow> {
    let progress = (row.get::<Option<u64>>(10)?, row.get::<Option<u64>>(11)?);
    let kind = match (row.get::<Option<String>>(4)?, progress) {
        (None, (Some(turns), Some(tool_calls))) => StateJobKind::Agent {
            progress: AgentProgress { turns, tool_calls },
        },
        (Some(tool), (None, None)) => StateJobKind::Tool { tool },
        _ => return Err(corrupt("state job progress does not match its tool")),
    };
    Ok((
        row.get::<u64>(1)?,
        row.get::<Option<u64>>(2)?,
        StateJob {
            job: job(row.get(3)?)?,
            kind,
            name: parsed_at(row, 5)?,
            state: enum_column(row, 6)?,
            target: parsed_at(row, 7)?,
            workspace: row.get::<String>(8)?.into(),
            age_seconds: row.get(9)?,
            children: Vec::new(),
        },
    ))
}

/// The event a row of `user_part_job_event` holds, an edited one with its paths, which
/// it takes from `edited`, where they are held by part and position.
fn job_event(row: &Row, edited: &mut HashMap<(i64, i64), Vec<TargetPath>>) -> DbResult<JobEvent> {
    Ok(match enum_column(row, 1)? {
        JobEventKind::Message => JobEvent::Message(AgentMessage {
            id: job(row.get(2)?)?,
            name: parsed_at(row, 3)?,
            message: message_at(row, 4)?.ok_or_else(|| corrupt("child message has no source"))?,
            text: row
                .get::<Option<String>>(5)?
                .ok_or_else(|| corrupt("child message has no text"))?,
        }),
        JobEventKind::Job => JobEvent::Job(Box::new(parse_json(
            &row.get::<Option<String>>(6)?
                .ok_or_else(|| corrupt("job view has no document"))?,
        )?)),
        JobEventKind::Host => JobEvent::Host(HostEvent {
            through: HostCursor::try_from(
                (row.get::<Option<i64>>(7)?).ok_or_else(|| corrupt("host event has no cursor"))?,
            )
            .map_err(|error| corrupt(error.to_string()))?,
            view: parse_json(
                &row.get::<Option<String>>(6)?
                    .ok_or_else(|| corrupt("host event has no view"))?,
            )?,
        }),
        JobEventKind::Edited => JobEvent::Edited {
            paths: (edited.remove(&(row.get(0)?, row.get(8)?)))
                .ok_or_else(|| corrupt("an edited event names no file"))?,
        },
    })
}

/// The messages committed at `commits`, by commit.
pub(in crate::session) fn committed(
    db: &Db,
    commits: &[MessageSeq],
) -> DbResult<HashMap<MessageSeq, Message>> {
    let rows = db.query(
        "SELECT entry, message FROM message_commit \
         WHERE entry IN (SELECT value FROM json_each(?1))",
        params![json(&commits)?],
        |row| Ok((sequence(row.get(0)?).message(), row.get::<i64>(1)?)),
    )?;
    let ids: Vec<_> = rows.iter().map(|(_, id)| *id).collect();
    let mut messages = Messages::load(db, &ids)?;
    rows.into_iter()
        .map(|(commit, id)| Ok((commit, messages.take(id)?)))
        .collect()
}

/// The rows a load reassembles: every one, or those of the listed keys.
pub(in crate::session) enum Scope<T> {
    All,
    Only(T),
}

impl<K: serde::Serialize> Scope<&[K]> {
    /// Encode once for all statements reading this batch.
    pub(super) fn bind(self) -> DbResult<Scope<String>> {
        Ok(match self {
            Self::All => Scope::All,
            Self::Only(ids) => Scope::Only(json(&ids)?),
        })
    }
}

/// What ties a table's rows to their keys, directly or through another table.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum Owner {
    Column(&'static str),
    Related(&'static str),
}

impl Scope<String> {
    /// Which sets of rows a nonempty scope needs decoded. Each column tests
    /// membership by key, without reading the bodies of unrelated rows. An
    /// archive decodes every table without probing it first.
    pub(super) fn present<const N: usize>(
        &self,
        db: &Db,
        sql: &'static str,
    ) -> DbResult<[bool; N]> {
        let Self::Only(ids) = self else {
            return Ok([true; N]);
        };
        let mut present = [false; N];
        db.query_row(sql, params![ids], |row| {
            for (i, found) in present.iter_mut().enumerate() {
                *found = row.get(i as i32)?;
            }
            Ok(())
        })?;
        Ok(present)
    }

    pub(super) fn query(&self, sql: &'static str, owner: Owner) -> Query {
        match self {
            Self::All => scoped(sql, None).into(),
            Self::Only(ids) => Query {
                sql: scoped(sql, Some(owner)),
                params: params![ids],
            },
        }
    }
}

/// `sql` with `{scope}` replaced by a filter keeping the rows `owner` ties to a key in
/// scope, or by nothing. Each is built once per process, so that a connection keeps
/// its statement as it keeps static SQL; there are as many as the templates and
/// owners the session's reads name.
fn scoped(sql: &'static str, owner: Option<Owner>) -> &'static str {
    use std::sync::{LazyLock, Mutex, PoisonError};
    type Built = HashMap<(&'static str, Option<Owner>), &'static str>;
    static BUILT: LazyLock<Mutex<Built>> = LazyLock::new(Mutex::default);
    const SCOPED: &str = "IN (SELECT value FROM json_each(?1))";
    let mut built = BUILT.lock().unwrap_or_else(PoisonError::into_inner);
    built.entry((sql, owner)).or_insert_with(|| {
        let filter = match owner {
            None => String::new(),
            Some(Owner::Column(column)) => format!("WHERE {column} {SCOPED}"),
            Some(Owner::Related(filter)) => filter.replace("{keys}", SCOPED),
        };
        Box::leak(sql.replace("{scope}", &filter).into_boxed_str())
    })
}

impl Messages {
    pub(super) fn referenced(events: &Events, todos: &Editions) -> DbResult<Self> {
        if matches!(events.scope, Scope::All) {
            return Self::decode(events.db, Scope::All, Some(todos));
        }
        let query = events.scoped(
            "SELECT message FROM message_commit {scope} \
             UNION ALL SELECT message FROM compaction {scope} \
             UNION ALL SELECT t.message FROM model_request_tail t \
             WHERE t.request IN (SELECT entry FROM model_request {scope})",
            "entry",
        );
        let ids = events
            .db
            .query(query.sql, query.params, |row| Ok(row.get(0)?))?;
        Self::load(events.db, &ids)
    }

    pub(super) fn load(db: &Db, ids: &[i64]) -> DbResult<Self> {
        if ids.is_empty() {
            return Ok(Self::default());
        }
        Self::decode(db, Scope::Only(ids).bind()?, None)
    }

    fn decode(db: &Db, scope: Scope<String>, todos: Option<&Editions>) -> DbResult<Self> {
        let [users, states, assistants, results] = scope.present(
            db,
            "SELECT EXISTS(SELECT 1 FROM json_each(?1) WHERE value IN (SELECT message FROM user_part)), \
                    EXISTS(SELECT 1 FROM json_each(?1) WHERE value IN (SELECT message FROM message_state)), \
                    EXISTS(SELECT 1 FROM json_each(?1) WHERE value IN (SELECT message FROM assistant_item)), \
                    EXISTS(SELECT 1 FROM json_each(?1) WHERE value IN (SELECT message FROM tool_result))",
        )?;
        fn read<T: Default>(present: bool, load: impl FnOnce() -> DbResult<T>) -> DbResult<T> {
            if present { load() } else { Ok(T::default()) }
        }
        let mut users = read(users, || self::users(db, &scope))?;
        let mut states = read(states, || self::states(db, &scope, todos))?;
        let mut assistants = read(assistants, || self::assistants(db, &scope, true))?;
        let mut results = read(results, || self::results(db, &scope))?;
        let roles = scope.query("SELECT id, role FROM message {scope}", Owner::Column("id"));
        let messages = keyed(db, roles, |row| {
            let id = row.get(0)?;
            Ok(match enum_column(row, 1)? {
                MessageRole::User => Message::User(take(&mut users, id)),
                MessageRole::State => Message::State(
                    states
                        .remove(&id)
                        .ok_or_else(|| corrupt("state message has no state"))?,
                ),
                MessageRole::Assistant => Message::Assistant(take(&mut assistants, id)),
                MessageRole::Tool => Message::Tool(
                    results
                        .remove(&id)
                        .ok_or_else(|| corrupt("tool message has no result"))?,
                ),
            })
        })?;
        if !users.is_empty() || !states.is_empty() || !assistants.is_empty() || !results.is_empty()
        {
            return Err(corrupt("message rows belong to another role"));
        }
        Ok(Self(messages))
    }

    pub(super) fn message(&self, id: i64) -> DbResult<Message> {
        self.0
            .get(&id)
            .cloned()
            .ok_or_else(|| corrupt("referenced message is missing"))
    }

    // The journal commits each message at most once.
    pub(super) fn take(&mut self, id: i64) -> DbResult<Message> {
        self.0
            .remove(&id)
            .ok_or_else(|| corrupt("referenced message is missing"))
    }

    pub(super) fn commits(mut self, events: &mut Events) -> DbResult<()> {
        let sql = "SELECT entry, message FROM message_commit {scope}";
        events.load(sql, "entry", |row| {
            Ok(SessionEvent::MessageCommitted {
                message: self.take(row.get(1)?)?,
            })
        })
    }
}

pub(super) fn users(db: &Db, scope: &Scope<String>) -> DbResult<HashMap<i64, Vec<UserPart>>> {
    const PART: Owner =
        Owner::Related("WHERE e.part IN (SELECT id FROM user_part WHERE message {keys})");
    let mut edited: HashMap<(i64, i64), Vec<TargetPath>> = HashMap::new();
    let Query { sql, params } = scope.query(
        "SELECT e.part, e.position, e.path FROM user_part_job_event_path e {scope} \
             ORDER BY e.part, e.position, e.ordinal",
        PART,
    );
    let paths = db.query(sql, params, |row| {
        Ok((
            (row.get(0)?, row.get(1)?),
            TargetPath::new(row.get::<String>(2)?),
        ))
    })?;
    for (event, path) in paths {
        edited.entry(event).or_default().push(path);
    }
    let mut job_events = grouped(
        db,
        scope.query(
            "SELECT e.part, e.kind, e.job, e.name, e.source, e.text, e.view, e.cursor, \
                 e.position FROM user_part_job_event e {scope} ORDER BY e.part, e.position",
            PART,
        ),
        |row| job_event(row, &mut edited),
    )?;
    if !edited.is_empty() {
        return Err(corrupt("a saved file belongs to another kind of job event"));
    }
    grouped(
        db,
        scope.query(
            "SELECT p.message, p.id, p.kind, CAST(p.text AS BLOB), p.blob, length(b.bytes), \
                     p.image_format, p.file FROM user_part p LEFT JOIN blob b ON b.sha256 = p.blob \
                     {scope} ORDER BY p.message, p.position",
            Owner::Column("p.message"),
        ),
        |row| {
            let text = || {
                let bytes = row
                    .get::<Option<Vec<u8>>>(3)?
                    .ok_or_else(|| corrupt("text part has no text"))?;
                utf8(bytes, "a user message part")
            };
            Ok(match enum_column(row, 2)? {
                UserPartKind::Text => UserPart::Text { text: text()? },
                UserPartKind::ParentInput => UserPart::ParentInput { text: text()? },
                UserPartKind::Compaction => UserPart::Compaction { text: text()? },
                UserPartKind::JobEvents => UserPart::JobEvents {
                    events: take(&mut job_events, row.get(1)?),
                },
                UserPartKind::Attachment => {
                    let digest = (row.get::<Option<Vec<u8>>>(4)?)
                        .ok_or_else(|| corrupt("attachment has no blob"))?;
                    let (blob, file) = (blob(digest, row.get(5)?)?, row.get(7)?);
                    let attachment = match optional_enum_column(row, 6)? {
                        Some(format) => AttachmentRef::Image(ImageRef { file, format, blob }),
                        None => AttachmentRef::Text(TextRef { file, blob }),
                    };
                    UserPart::Attachment { attachment }
                }
            })
        },
    )
}

fn states(
    db: &Db,
    scope: &Scope<String>,
    todos: Option<&Editions>,
) -> DbResult<HashMap<i64, RuntimeState>> {
    let mut jobs = grouped(
        db,
        scope.query(
            "SELECT j.message, j.position, j.parent_position, j.job, j.tool, j.name, \
                     j.state, t.name, j.workspace, j.age_seconds, j.turns, j.tool_calls \
                     FROM message_state_job j LEFT JOIN target t ON t.id = j.target \
                     {scope} ORDER BY j.message, j.position",
            Owner::Column("j.message"),
        ),
        state_job,
    )?;
    // An archive already has every edition. A page may refer to editions outside
    // its entries; read each once even if many states share it.
    let todos = match todos {
        Some(all) => Cow::Borrowed(all),
        None => {
            let owner = Owner::Related(
                "WHERE entry IN (SELECT todos FROM message_state WHERE message {keys})",
            );
            Cow::Owned(editions(db, scope, owner)?)
        }
    };
    keyed(
        db,
        scope.query(
            "SELECT s.message, s.time, t.name, s.location_workspace, s.host, s.todos \
                     FROM message_state s JOIN target t ON t.id = s.location_target {scope}",
            Owner::Column("s.message"),
        ),
        |row| {
            let id = row.get(0)?;
            let mut rows = take(&mut jobs, id).into_iter().peekable();
            let children = state_tree(&mut rows, None);
            if rows.next().is_some() {
                return Err(corrupt("state jobs are not in pre-order"));
            }
            Ok(RuntimeState {
                time: chrono::DateTime::from_timestamp_millis(row.get(1)?)
                    .ok_or_else(|| corrupt("state time is out of range"))?,
                jobs: children,
                todos: match row.get::<Option<i64>>(5)? {
                    Some(entry) => todos
                        .get(&entry)
                        .ok_or_else(|| corrupt("state todo edition is missing"))?
                        .clone(),
                    None => Vec::new(),
                },
                location: location(row.get(2)?, row.get(3)?)?,
                host: parsed_at(row, 4)?,
            })
        },
    )
}

pub(super) fn assistants(
    db: &Db,
    scope: &Scope<String>,
    historical: bool,
) -> DbResult<HashMap<i64, Vec<AssistantItem>>> {
    const ITEM: Owner =
        Owner::Related("WHERE item IN (SELECT id FROM assistant_item WHERE message {keys})");
    let mut replays = if historical {
        keyed(
            db,
            scope.query(
                "SELECT item, format, model, scope, payload, binding FROM reasoning_replay \
                     {scope}",
                ITEM,
            ),
            |row| {
                Ok(Replay {
                    provenance: Provenance {
                        format: enum_column(row, 1)?,
                        model: row.get(2)?,
                        scope: parsed(row.get(3)?)?,
                    },
                    payload: parse_json(&row.get::<String>(4)?)?,
                    binding: enum_column(row, 5)?,
                })
            },
        )?
    } else {
        HashMap::new()
    };
    let mut blocks = grouped(
        db,
        scope.query(
            "SELECT item, position, provider_id, text FROM assistant_block \
                     {scope} ORDER BY item, position",
            ITEM,
        ),
        |row| {
            Ok(TextBlock {
                id: parsed(row.get(2)?)?,
                position: position(row.get(1)?)?,
                text: row.get(3)?,
            })
        },
    )?;
    let items = grouped(
        db,
        scope.query(
            "SELECT i.message, i.id, i.position, i.provider_id, i.kind, c.call_id, c.name, c.arguments \
             FROM assistant_item i LEFT JOIN tool_call c ON c.item = i.id \
             {scope} ORDER BY i.message, i.position",
            if historical {
                Owner::Column("message")
            } else {
                Owner::Related(
                    "WHERE message {keys} AND NOT EXISTS \
                                (SELECT 1 FROM job WHERE origin_call = i.id)",
                )
            },
        ),
        |row| {
            let item = row.get(1)?;
            let position = position(row.get(2)?)?;
            let id = parsed(row.get(3)?)?;
            Ok(match (enum_column(row, 4)?, row.get::<Option<String>>(5)?) {
                (ItemKind::Text, None) => AssistantItem::Text {
                    id,
                    position,
                    blocks: take(&mut blocks, item),
                },
                (ItemKind::Reasoning, None) => AssistantItem::Reasoning {
                    id,
                    position,
                    blocks: take(&mut blocks, item),
                    replay: replays.remove(&item),
                },
                (ItemKind::ToolCall, Some(call_id)) => {
                    let arguments = parse_json(&row.get::<String>(7)?)?;
                    let call = ToolCall::new(call_id, row.get::<String>(6)?, arguments)
                        .map_err(|error| corrupt(error.to_string()))?;
                    AssistantItem::ToolCall { id, position, call }
                }
                _ => return Err(corrupt("assistant item does not match its rows")),
            })
        },
    )?;
    if !blocks.is_empty() || !replays.is_empty() {
        return Err(corrupt("assistant rows belong to another item kind"));
    }
    Ok(items)
}

pub(super) fn results(db: &Db, scope: &Scope<String>) -> DbResult<HashMap<i64, ToolResult>> {
    let mut images = grouped(
        db,
        scope.query(
            "SELECT i.result, i.blob, length(b.bytes), i.format, i.file \
                     FROM tool_result_image i JOIN blob b ON b.sha256 = i.blob \
                     {scope} ORDER BY i.result, i.position",
            Owner::Column("i.result"),
        ),
        |row| image(row, 1),
    )?;
    keyed(
        db,
        scope.query(
            "SELECT r.message, c.call_id, c.name, r.result, r.is_error FROM tool_result r \
                     JOIN tool_call c ON c.item = r.call {scope}",
            Owner::Column("r.message"),
        ),
        |row| {
            Ok(ToolResult {
                call_id: row.get(1)?,
                name: row.get(2)?,
                result: parse_json(&row.get::<String>(3)?)?,
                images: take(&mut images, row.get(0)?),
                is_error: row.get(4)?,
            })
        },
    )
}
