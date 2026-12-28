//! The journal's counters, and the session list's summary and title.

use std::ops::ControlFlow;
use std::sync::LazyLock;

use crate::db::{Cells, Row};

use super::agent_state::last;
use super::{Db, DbError, DbResult, corrupt, decode::*, params, utf8};
use crate::session::{agent_state::stopped, core::Counters};
use skyhook_display::config::mode::{Edition, ModeName};
use skyhook_display::identity::{HostName, SessionId};
use skyhook_display::product::Presentation;
use skyhook_display::provider::protocol::ItemKind;
use skyhook_display::session::{
    Asking, FirstPrompt, ReplyLine, RootTurn, SessionSummary, SessionTitle, TitleSource,
};
use skyhook_display::session::{EntryKind, MessageRole, UserPartKind, requests::PhaseKind};
use skyhook_display::tool::policy::{CapabilitySet, ModeCapabilities};

/// The text parts the user sent the root agent, in order, which [`root_prompt_params`] binds.
const ROOT_PROMPTS: &str = "\
    SELECT CAST(p.text AS BLOB) AS text FROM entry e
      JOIN message_commit mc ON mc.entry = e.seq
      JOIN message m ON m.id = mc.message AND m.role = ?2
      JOIN user_part p ON p.message = mc.message AND p.kind = ?3
     WHERE e.agent = (SELECT id FROM agent WHERE parent IS NULL) AND e.kind = ?1
     ORDER BY e.seq, p.position";

/// The user's newest title since the root's last clear, else the newest automatic
/// one. Read the first prompt only for a fallback title or when requested (`?6`).
/// Drive the kind checks from the sparse titles, not the entire journal.
static TITLE: LazyLock<String> = LazyLock::new(|| {
    format!(
        "WITH titles AS (
           SELECT t.entry, t.source FROM title t
           CROSS JOIN entry e ON e.seq = t.entry AND e.kind = ?4),
         chosen(entry) AS (
           SELECT coalesce(
             (SELECT max(u.entry) FROM titles u
               WHERE u.source = 'user' AND u.entry > coalesce(
                 (SELECT max(e.seq) FROM entry e
                   WHERE e.agent = (SELECT id FROM agent WHERE parent IS NULL)
                     AND e.kind = ?5),
                 0)),
             (SELECT max(a.entry) FROM titles a WHERE a.source <> 'user'))),
         prompt AS (
           SELECT text, ?6 AS requested FROM chosen CROSS JOIN ({ROOT_PROMPTS} LIMIT 1)
           WHERE chosen.entry IS NULL OR ?6)
         SELECT CAST(t.text AS BLOB), t.source, p.text, coalesce(p.requested, 0)
           FROM chosen LEFT JOIN title t ON t.entry = chosen.entry
           LEFT JOIN prompt p ON true"
    )
});

fn root_prompt_params() -> Vec<libsql::Value> {
    params![
        EntryKind::MessageCommitted,
        MessageRole::User,
        UserPartKind::Text
    ]
}

/// The first text the user sent the root agent.
pub(in crate::session) fn root_prompt(db: &Db) -> DbResult<Option<String>> {
    let first = format!("{ROOT_PROMPTS} LIMIT 1");
    db.query_row(first, root_prompt_params(), prompt_at)
}

/// Each text the user sent the session's root agent, in order.
pub fn prompts(db: &Db) -> DbResult<Vec<String>> {
    db.query_as(ROOT_PROMPTS, root_prompt_params(), prompt_at)
}

fn prompt_at(row: &Row) -> DbResult<String> {
    utf8(Cells::of(row).read()?, "the root prompt")
}

/// The parameters of [`TITLE`].
fn title_params(prompts: bool) -> Vec<libsql::Value> {
    let mut params = root_prompt_params();
    params.extend(params![
        EntryKind::TitleSet,
        EntryKind::TitleCleared,
        prompts
    ]);
    params
}

/// When the newest entry that is the session's activity was journaled, if any.
const LAST_ACTIVITY: &str = "\
    SELECT e.created_millis FROM entry e JOIN entry_kind k ON k.name = e.kind \
     WHERE k.activity ORDER BY e.seq DESC LIMIT 1";

/// What the journal's newest entries leave, which the core counts on from there.
pub(in crate::session) fn counters(db: &Db) -> DbResult<Counters> {
    let counters = db.select_one(
        format!("SELECT coalesce(max(seq), 0), ({LAST_ACTIVITY}) FROM entry"),
        Vec::new(),
    )?;
    counters.ok_or_else(|| corrupt("journal counters are missing"))
}

/// The session's row in a list, with the root's state, the reply shown for a chat and,
/// where `prompts` asks for it, the root's first prompt.
pub(in crate::session) fn summary(
    db: &Db,
    presentation: Presentation,
    prompts: bool,
) -> DbResult<(SessionSummary, Option<FirstPrompt>)> {
    static LISTED: LazyLock<String> = LazyLock::new(|| {
        format!(
            "SELECT t.*, coalesce(({LAST_ACTIVITY}), 0), \
               (SELECT coalesce(max(seq), 0) FROM entry) FROM ({}) t",
            *TITLE
        )
    });
    let ((title, prompt), last_millis, entries) = db
        .query_row(
            super::SqlText::Once(LISTED.as_str()),
            title_params(prompts),
            |row| {
                let mut cells = Cells::of(row);
                Ok((title_at(&mut cells)?, cells.read()?, cells.read()?))
            },
        )?
        .ok_or_else(|| corrupt("session summary is missing"))?;
    let root = db.query_row(
        "SELECT (SELECT mode_name FROM agent_mode WHERE entry = s.granted), \
           s.last, f.failure, f.provider, f.detail, \
           (SELECT phase FROM request_state WHERE request = s.request) \
         FROM agent_state s JOIN agent a ON a.id = s.agent AND a.parent IS NULL \
         LEFT JOIN failure f ON f.entry = s.last_entry",
        Vec::new(),
        |row| {
            let mut cells = Cells::of(row);
            let mode = cells.read()?;
            let last = last(&mut cells)?;
            let phase = cells.read::<Option<PhaseKind>>()?;
            let incomplete = phase.is_some_and(|phase| phase != PhaseKind::Completed);
            Ok((mode, stopped(last.as_ref(), incomplete)))
        },
    )?;
    let (mode, stopped) = root.unwrap_or_default();
    let summary = SessionSummary {
        title,
        last_millis,
        entries,
        mode,
        turn: stopped.map_or(RootTurn::Idle, RootTurn::Stopped),
        asking: Asking::default(),
        reply: reply(db, presentation)?,
    };
    Ok((summary, prompt))
}

/// The text blocks of the root's answers, newest answer first, each answer's in order.
const ROOT_ANSWERS: &str = "\
    SELECT mc.message, b.text FROM entry e
      JOIN message_commit mc ON mc.entry = e.seq
      JOIN assistant_item i ON i.message = mc.message AND i.kind = ?2
      JOIN assistant_block b ON b.item = i.id
     WHERE e.agent = (SELECT id FROM agent WHERE parent IS NULL) AND e.kind = ?1
     ORDER BY e.seq DESC, i.position, b.position";

/// The line of the root's newest answer with one, as the core takes it from each answer
/// it commits: read back from the newest until one has a line, of a session presented as
/// a chat alone, as no other's row shows one.
pub(in crate::session) fn reply(
    db: &Db,
    presentation: Presentation,
) -> DbResult<Option<ReplyLine>> {
    if presentation != Presentation::Chat {
        return Ok(None);
    }
    let (mut answer, mut text, mut reply) = (None, String::new(), None);
    let kinds = params![EntryKind::MessageCommitted, ItemKind::Text];
    db.scan(ROOT_ANSWERS, kinds, |row| {
        let mut cells = Cells::of(row);
        let message = cells.integer()?;
        if answer != Some(message) {
            reply = ReplyLine::of(&text);
            if reply.is_some() {
                return Ok::<_, DbError>(ControlFlow::Break(()));
            }
            (answer, text) = (Some(message), String::new());
        }
        text.push_str(cells.text()?);
        Ok(ControlFlow::Continue(()))
    })?;
    Ok(reply.or_else(|| ReplyLine::of(&text)))
}

fn host_at(cells: &mut Cells<'_>, id: SessionId) -> DbResult<HostName> {
    let host = cells.read()?;
    if cells.bytes()? != id.to_bytes() {
        return Err(corrupt("database belongs to another session"));
    }
    parsed(utf8(host, "the session host")?)
}

/// Admission also needs the extension family, independent of the host name.
pub(in crate::session) fn origin(db: &Db, id: SessionId) -> DbResult<(HostName, Option<Vec<u8>>)> {
    let sql = "SELECT CAST(host AS BLOB), public_id, CAST(extension AS BLOB) \
               FROM session WHERE singleton = 1";
    db.query_row(sql, Vec::new(), |row| {
        let mut cells = Cells::of(row);
        Ok((host_at(&mut cells, id)?, cells.read()?))
    })?
    .ok_or_else(|| corrupt("session origin is missing"))
}

/// The immutable session origin, read independently of the runtime's host.
pub(in crate::session) fn host(db: &Db, id: SessionId) -> DbResult<HostName> {
    let sql = "SELECT CAST(host AS BLOB), public_id FROM session WHERE singleton = 1";
    db.query_row(sql, Vec::new(), |row| host_at(&mut Cells::of(row), id))?
        .ok_or_else(|| corrupt("session origin is missing"))
}

/// What no agent of the session is granted.
pub(in crate::session) fn blocked(db: &Db) -> DbResult<ModeCapabilities> {
    let blocked = db.select("SELECT capability FROM session_blocked", Vec::new())?;
    let blocked = blocked.into_iter().collect::<CapabilitySet>();
    let refused = |refused| corrupt(format!("{refused}, in what the session blocks"));
    blocked.try_into().map_err(refused)
}

/// The mode the root runs in, as the edition it was last granted under records it: none
/// where it runs in none.
pub(in crate::session) fn root_mode(db: &Db) -> DbResult<Option<(ModeName, Edition)>> {
    let mode = db.select_one::<(String, i64, _, _)>(
        "SELECT m.name, m.version, m.instructions, m.hint FROM agent_state s \
         JOIN agent a ON a.id = s.agent AND a.parent IS NULL \
         JOIN agent_mode am ON am.entry = s.granted \
         JOIN mode m ON m.name = am.mode_name AND m.version = am.mode_version",
        Vec::new(),
    )?;
    let Some((name, version, instructions, hint)) = mode else {
        return Ok(None);
    };
    let capabilities = db.select(
        "SELECT capability FROM mode_capability WHERE mode_name = ?1 AND mode_version = ?2",
        params![name.as_str(), version],
    )?;
    let capabilities = capabilities.into_iter().collect::<CapabilitySet>();
    let refused = |refused| corrupt(format!("{refused}, in a mode the root ran in"));
    let edition = Edition {
        capabilities: capabilities.try_into().map_err(refused)?,
        instructions,
        hint,
    };
    Ok(Some((parsed(name)?, edition)))
}

/// The session list's title.
pub(in crate::session) fn title(db: &Db) -> DbResult<Option<SessionTitle>> {
    Ok(title_and_prompt(db, false)?.0)
}

pub(super) fn title_and_prompt(
    db: &Db,
    prompts: bool,
) -> DbResult<(Option<SessionTitle>, Option<FirstPrompt>)> {
    db.query_row(TITLE.as_str(), title_params(prompts), |row| {
        title_at(&mut Cells::of(row))
    })?
    .ok_or_else(|| corrupt("session title row is missing"))
}

/// Keep the raw prompt for `SessionTitle::of`: it tests for blank text before
/// replacing control characters. A requested text part must have text, even if
/// the session has an explicit title.
fn title_at(cells: &mut Cells<'_>) -> DbResult<(Option<SessionTitle>, Option<FirstPrompt>)> {
    let title = match cells.read::<Option<Vec<u8>>>()? {
        Some(bytes) => Some((utf8(bytes, "a title")?, cells.read()?)),
        None => {
            cells.skip(1);
            None
        }
    };
    let bytes = cells.read::<Option<Vec<u8>>>()?;
    let (prompt, first) = if cells.read()? {
        let bytes = bytes.ok_or(libsql::Error::NullValue)?;
        let text = utf8(bytes, "the root prompt")?;
        let first = FirstPrompt::of(&text);
        (Some(text), Some(first))
    } else {
        (bytes.map(|bytes| utf8(bytes, "a title")).transpose()?, None)
    };
    let title = match title {
        Some((text, source)) => SessionTitle::of(text, source),
        None => prompt.and_then(|text| SessionTitle::of(text, TitleSource::Prompt)),
    };
    Ok((title, first))
}
