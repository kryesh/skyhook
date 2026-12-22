//! Reassemble session events from normalized rows. Each schema section's module
//! loads the events of its own tables.

use std::borrow::Cow;
use std::collections::HashMap;
use std::ops::ControlFlow::Continue;
use std::sync::Arc;

use serde::de::DeserializeOwned;

use super::{
    message::{Messages, Owner, Scope},
    *,
};
use skyhook_base::job::JobId;
use skyhook_display::identity::{AgentId, SessionId};
use skyhook_display::{
    provider::model::ModelRef,
    session::{EntryKind, EventRecord, RecordSeq, SessionEvent},
};
use skyhook_tools::target::ExecutionLocation;

/// The entries a decode reassembles: every one, or those listed.
pub(in crate::session) type Entries<'a> = Scope<&'a [RecordSeq]>;

/// The decoded events of entries with subtype rows, by entry.
pub(super) struct Events<'a> {
    pub db: &'a Db,
    pub scope: Scope<String>,
    by_entry: HashMap<i64, SessionEvent>,
}

impl Events<'_> {
    /// `sql` with `{scope}` replaced by a filter keeping the rows whose `column` names
    /// an entry in scope.
    pub(super) fn scoped(&self, sql: &'static str, column: &'static str) -> Query {
        self.scope.query(sql, Owner::Column(column))
    }

    /// Add one event per row of `sql`, keyed by the entry in its first column, which
    /// `{scope}` filters as `column`.
    pub(super) fn load(
        &mut self,
        sql: &'static str,
        column: &'static str,
        mut event: impl FnMut(&Row) -> DbResult<SessionEvent>,
    ) -> DbResult<()> {
        let Query { sql, params } = self.scoped(sql, column);
        let db = self.db;
        db.scan(sql, params, |row| {
            self.insert(row.get(0)?, event(row)?)?;
            Ok(Continue(()))
        })
    }

    /// File `event` under `entry`, which holds at most one.
    pub(super) fn insert(&mut self, entry: i64, event: SessionEvent) -> DbResult<()> {
        match self.by_entry.insert(entry, event) {
            Some(_) => Err(corrupt(format!("entry {entry} has rows of two kinds"))),
            None => Ok(()),
        }
    }
}

/// The rows `key` owns; rows no owner takes are corrupt.
pub(super) fn take<T: Default>(rows: &mut HashMap<i64, T>, key: i64) -> T {
    rows.remove(&key).unwrap_or_default()
}

pub(super) fn parse_json<T: DeserializeOwned>(text: &str) -> DbResult<T> {
    serde_json::from_str(text).map_err(|error| corrupt(error.to_string()))
}

/// A newtype validated when it was written (an item or block id, scope, job or
/// target name) from its column; anything else is corruption.
pub(super) fn parsed<T>(text: String) -> DbResult<T>
where
    T: TryFrom<String>,
    T::Error: std::fmt::Display,
{
    T::try_from(text).map_err(|error| corrupt(error.to_string()))
}

/// [`parsed`] from nullable column `at`.
pub(super) fn parsed_at<T>(row: &Row, at: i32) -> DbResult<Option<T>>
where
    T: TryFrom<String>,
    T::Error: std::fmt::Display,
{
    row.get::<Option<String>>(at)?.map(parsed).transpose()
}

/// The committed message whose entry nullable column `at` holds.
pub(super) fn message_at(row: &Row, at: i32) -> DbResult<Option<MessageSeq>> {
    Ok(row
        .get::<Option<i64>>(at)?
        .map(|entry| sequence(entry).message()))
}

/// A journal sequence read back from its row.
pub(super) fn sequence(value: i64) -> RecordSeq {
    RecordSeq::new(u64_of(value))
}

/// The entry a row selects first.
pub(super) fn entry(row: &Row) -> DbResult<RecordSeq> {
    Ok(sequence(row.get(0)?))
}

pub(in crate::session) fn u64_of(value: i64) -> u64 {
    u64::try_from(value).unwrap_or_default()
}

pub(super) fn job(value: i64) -> DbResult<JobId> {
    JobId::new(u64_of(value)).map_err(|error| corrupt(error.to_string()))
}

/// [`job`] from nullable column `at`.
pub(super) fn job_at(row: &Row, at: i32) -> DbResult<Option<JobId>> {
    row.get::<Option<i64>>(at)?.map(job).transpose()
}

/// A statement and its parameters; plain text takes none.
pub(super) struct Query {
    pub sql: &'static str,
    pub params: Vec<Value>,
}

impl From<&'static str> for Query {
    fn from(sql: &'static str) -> Self {
        Self {
            sql,
            params: Vec::new(),
        }
    }
}

/// Index rows of one query by their first column.
pub(super) fn keyed<T>(
    db: &Db,
    query: impl Into<Query>,
    mut map: impl FnMut(&Row) -> DbResult<T>,
) -> DbResult<HashMap<i64, T>> {
    let Query { sql, params } = query.into();
    let mut rows = HashMap::new();
    db.scan(sql, params, |row| {
        rows.insert(row.get(0)?, map(row)?);
        DbResult::Ok(Continue(()))
    })?;
    Ok(rows)
}

/// Group rows of one query (ordered by position) under their first column.
pub(super) fn grouped<T>(
    db: &Db,
    query: impl Into<Query>,
    mut map: impl FnMut(&Row) -> DbResult<T>,
) -> DbResult<HashMap<i64, Vec<T>>> {
    let Query { sql, params } = query.into();
    let mut groups: HashMap<i64, Vec<T>> = HashMap::new();
    db.scan(sql, params, |row| {
        groups.entry(row.get(0)?).or_default().push(map(row)?);
        DbResult::Ok(Continue(()))
    })?;
    Ok(groups)
}

/// A profile's qualified name, validated when it was written.
pub(super) fn model_ref(provider: &str, name: &str) -> DbResult<ModelRef> {
    let invalid =
        |error: skyhook_display::provider::model::NameError| corrupt(format!("model: {error}"));
    Ok(ModelRef::new(
        provider.parse().map_err(invalid)?,
        name.parse().map_err(invalid)?,
    ))
}

pub(super) fn location(target: String, workspace: String) -> DbResult<ExecutionLocation> {
    Ok(ExecutionLocation {
        target: parsed(target)?,
        workspace: workspace.into(),
    })
}

/// Decode the committed records `scope` selects, in sequence order.
pub(in crate::session) fn decode_records(
    db: &Db,
    session: SessionId,
    scope: Entries,
) -> DbResult<Vec<Arc<EventRecord>>> {
    decode_with_agents(db, session, scope, None)
}

/// Reuse the agent paths when the same snapshot already read them all.
pub(super) fn decode_with_agents(
    db: &Db,
    session: SessionId,
    scope: Entries,
    agents: Option<&HashMap<i64, AgentId>>,
) -> DbResult<Vec<Arc<EventRecord>>> {
    use EntryKind::*;
    if let Scope::Only([]) = scope {
        return Ok(Vec::new());
    }
    // Choose decoders from the rows actually present, not the kinds the entries
    // claim. The latter are checked against the decoded rows below.
    let scope = scope.bind()?;
    let [starts, modes, models, contexts, commits, requests, jobs, files] = scope.present(
        db,
        "SELECT EXISTS(SELECT 1 FROM json_each(?1) WHERE value IN (SELECT entry FROM agent_start)), \
                EXISTS(SELECT 1 FROM json_each(?1) WHERE value IN (SELECT entry FROM agent_mode) \
                    OR value IN (SELECT entry FROM mode) OR value IN (SELECT entry FROM agent_capability)), \
                EXISTS(SELECT 1 FROM json_each(?1) WHERE value IN (SELECT entry FROM model_selection) \
                    OR value IN (SELECT entry FROM agent_delegation) \
                    OR value IN (SELECT entry FROM delegation)), \
                EXISTS(SELECT 1 FROM json_each(?1) WHERE value IN (SELECT entry FROM model_context)), \
                EXISTS(SELECT 1 FROM json_each(?1) WHERE value IN (SELECT entry FROM message_commit)), \
                EXISTS(SELECT 1 FROM json_each(?1) WHERE value IN (SELECT entry FROM model_request) \
                    OR value IN (SELECT entry FROM model_attempt) OR value IN (SELECT entry FROM attempt_outcome) \
                    OR value IN (SELECT entry FROM failure) OR value IN (SELECT entry FROM model_response) \
                    OR value IN (SELECT entry FROM compaction) OR value IN (SELECT entry FROM usage) \
                    OR value IN (SELECT entry FROM compaction_failure)), \
                EXISTS(SELECT 1 FROM json_each(?1) WHERE value IN (SELECT created FROM job) \
                    OR value IN (SELECT entry FROM job_transition) OR value IN (SELECT entry FROM job_finish) \
                    OR value IN (SELECT entry FROM job_cancel) OR value IN (SELECT entry FROM job_delivery)), \
                EXISTS(SELECT 1 FROM json_each(?1) WHERE value IN (SELECT entry FROM job_changing) \
                    OR value IN (SELECT entry FROM file_change))",
    )?;
    let mut events = Events {
        db,
        scope,
        by_entry: HashMap::new(),
    };
    let text = "SELECT entry, text, NULL FROM entry_text {scope} \
                UNION ALL SELECT entry, CAST(text AS BLOB), source FROM title {scope}";
    events.load(text, "entry", |row| {
        Ok(match optional_enum_column(row, 2)? {
            Some(source) => SessionEvent::TitleSet {
                source,
                title: utf8(row.get(1)?, "a title")?,
            },
            None => SessionEvent::Status {
                message: row.get(1)?,
            },
        })
    })?;
    contract::events(&mut events, [starts, modes, models, contexts])?;
    let mut todos = message::editions(db, &events.scope, Owner::Column("entry"))?;
    if commits || requests {
        let messages = Messages::referenced(&events, &todos)?;
        if requests {
            requests::events(&mut events, &messages, &mut todos)?;
        }
        if commits {
            messages.commits(&mut events)?;
        }
    }
    if jobs {
        job::events(&mut events)?;
    }
    if files {
        changes::events(&mut events)?;
    }
    let mut targets = contract::pins(&events)?;
    let Query { sql, params } = events.scoped(
        "SELECT seq, agent, created_millis, kind FROM entry {scope} ORDER BY seq",
        "seq",
    );
    let agents = match agents {
        Some(agents) => Cow::Borrowed(agents),
        None => Cow::Owned(agent_paths(db, session, events.scope)?),
    };
    let records = db.query(sql, params, |row| {
        let seq = row.get(0)?;
        let kind = enum_column(row, 3)?;
        // Rows filed under an entry of another kind, or missing, are corrupt.
        let event = match (kind, events.by_entry.remove(&seq)) {
            (SessionStarted, None) => SessionEvent::SessionStarted {
                host: super::host(db, session)?,
                targets: take(&mut targets, seq),
                blocked: super::blocked(db)?,
            },
            (TargetsUpserted, None) => SessionEvent::TargetsUpserted {
                targets: take(&mut targets, seq),
            },
            (TodosReplaced, None) => SessionEvent::TodosReplaced {
                items: take(&mut todos, seq),
            },
            (AgentCompleted, None) => SessionEvent::AgentCompleted,
            (AgentInterrupted, None) => SessionEvent::AgentInterrupted,
            (TitleCleared, None) => SessionEvent::TitleCleared,
            (_, Some(event)) if event.kind() == kind => event,
            _ => {
                return Err(corrupt(format!(
                    "entry {seq} ({kind}) does not match its rows"
                )));
            }
        };
        Ok(Arc::new(EventRecord {
            sequence: sequence(seq),
            timestamp_millis: row.get(2)?,
            agent: agents
                .get(&row.get::<i64>(1)?)
                .cloned()
                .ok_or_else(|| corrupt("entry agent is missing"))?,
            event,
        }))
    })?;
    if !targets.is_empty() || !todos.is_empty() {
        return Err(corrupt(
            "target or todo rows belong to another kind's entry",
        ));
    }
    Ok(records)
}

/// The identities of the agents `scope`'s entries name, with their ancestors, by
/// row; parents always precede their children.
pub(in crate::session) fn agent_paths(
    db: &Db,
    session: SessionId,
    scope: Scope<String>,
) -> DbResult<HashMap<i64, AgentId>> {
    let mut agents = HashMap::new();
    let Query { sql, params } = match scope {
        Scope::All => Query::from("SELECT id, parent, child_index FROM agent ORDER BY id"),
        Scope::Only(_) => scope.query(
            "WITH RECURSIVE named(id) AS (SELECT agent FROM entry {scope} \
               UNION SELECT a.parent FROM agent a JOIN named ON a.id = named.id \
               WHERE a.parent IS NOT NULL) \
             SELECT a.id, a.parent, a.child_index \
             FROM named CROSS JOIN agent a ON a.id = named.id ORDER BY a.id",
            Owner::Column("seq"),
        ),
    };
    db.scan(sql, params, |row| {
        let parent = row.get::<Option<i64>>(1)?;
        let index = row.get::<Option<u32>>(2)?;
        let agent = match (parent, index) {
            (None, None) => AgentId::root(session),
            (Some(parent), Some(index)) => agents
                .get(&parent)
                .map(|parent: &AgentId| parent.child(index))
                .ok_or_else(|| corrupt("agent parent is missing"))?,
            _ => return Err(corrupt("agent path is inconsistent")),
        };
        agents.insert(row.get(0)?, agent);
        DbResult::Ok(Continue(()))
    })?;
    Ok(agents)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{
        db::tests::Fixture,
        tests::{committed, profile, requested, text_message},
    };
    use skyhook_display::session::ModelPurpose;

    #[test]
    fn summary_and_archive_keep_text_after_a_nul() {
        use skyhook_display::product::Presentation;
        use skyhook_display::session::{SessionTitle, TitleSource};

        let mut journal = Fixture::new();
        let root = journal.start("/w");
        let prompt = "first\0prompt";
        journal.one(root.clone(), committed(text_message(prompt)));
        assert_eq!(root_prompt(&journal.db).unwrap().as_deref(), Some(prompt));
        let (read, first) = summary(&journal.db, Presentation::Workbench, true).unwrap();
        assert_eq!(first.as_ref().unwrap().as_str(), "first prompt");
        assert_eq!(read.title.unwrap().text.as_ref(), "first prompt");
        journal.one(root.clone(), committed(text_message("second")));
        let every = crate::session::prompts(&journal.db).unwrap();
        assert_eq!(every, [prompt, "second"]);

        let expected = SessionTitle {
            text: "a\0title".into(),
            source: TitleSource::User,
        };
        let set = SessionEvent::TitleSet {
            title: expected.text.to_string(),
            source: expected.source,
        };
        journal.one(root, set);
        let (read, prompt) = summary(&journal.db, Presentation::Workbench, true).unwrap();
        assert_eq!(read.title, Some(expected));
        assert_eq!(prompt, first);
        journal.assert_round_trip();
    }

    #[test]
    fn every_selection_agrees_with_the_archive_and_needs_only_its_profiles() {
        let mut journal = Fixture::new();
        let root = journal.start("/w");
        let mut other = profile();
        other.name = "test/other".parse().unwrap();
        let context = crate::tests::model_context(ModelPurpose::Agent, other);
        let context = journal.one(root.clone(), SessionEvent::ModelContext { context });
        journal.one(root.clone(), committed(text_message("hello")));
        journal.one(root.clone(), requested(context));
        let archive = journal.decode().unwrap();
        let read =
            |ids: &[RecordSeq]| decode_records(&journal.db, root.session(), Entries::Only(ids));
        for mask in 0..(1usize << archive.len()) {
            let expected: Vec<_> = archive
                .iter()
                .enumerate()
                .filter(|(i, _)| mask & (1 << i) != 0)
                .map(|(_, row)| row.clone())
                .collect();
            let ids: Vec<_> = expected.iter().rev().map(|row| row.sequence).collect();
            assert_eq!(read(&ids).unwrap(), expected);
        }
        journal
            .db
            .batch("UPDATE model SET name = 'bad/name' WHERE name = 'other'")
            .unwrap();
        assert!(matches!(journal.decode(), Err(DbError::Corrupt(_))));
        assert!(matches!(read(&[context]), Err(DbError::Corrupt(_))));
        assert_eq!(read(&[archive[1].sequence]).unwrap(), archive[1..2]);
    }
}
