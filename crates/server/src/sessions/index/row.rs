//! Each session's list row, which the index keeps beside its record with the opening of
//! its first prompt: written as the session tells them, and read a page at a time,
//! filtered, found, sorted and counted in SQL as a list asks.

use libsql::Value;
use skyhook::db::{Cells, Db, DbResult, SqlText, corrupt, failure_cells, params, spelling, utf8};
use skyhook_display::identity::{HostName, SessionId};
use skyhook_display::session::{
    Asking, FirstPrompt, ReplyLine, RootTurn, SessionSummary, SessionTitle, TurnFailure,
    TurnFailureKind, TurnKind,
};
use skyhook_display::{
    Chats, ClientId, Cursor, Direction, FilterCounts, Groups, Held, HostId, ListPage, ListQuery,
    MachineId, PageRows, PlaceKind, PlaceOrder, Position, SessionRow, SortKey, Sorted, Start,
    StateGroup, WorkspaceScope,
};

use super::{Bound, PEER, SITED, Scope, SessionKey, Which, product, site};
use crate::account::AccountId;

/// A new session's record, `?1` to `?7`, and its row as [`cells`] binds it from `?8`.
pub(super) const INSERT: &str = "INSERT INTO session (id, account, product, place, peer, \
     workspace, created, title, title_source, last_activity, entries, mode, turn, \
     working_since, stop, failure, provider, detail, approvals, questions, reply, state, open) \
     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, \
     ?19, ?20, ?21, ?22, ?23)";

/// `?1`'s row, if it is `?2`'s, as [`cells`] binds it from `?3`.
const WRITE: &str = "UPDATE session SET \
     title = ?3, title_source = ?4, last_activity = ?5, entries = ?6, mode = ?7, turn = ?8, \
     working_since = ?9, stop = ?10, failure = ?11, provider = ?12, detail = ?13, \
     approvals = ?14, questions = ?15, reply = ?16, state = ?17, open = ?18 \
     WHERE id = ?1 AND account = ?2";

/// The columns [`summary`] reads, of `session s`.
pub(super) const SUMMARY: &str = "CAST(s.title AS BLOB), s.title_source, s.last_activity, \
     s.entries, s.mode, s.turn, s.working_since, s.approvals, s.questions, s.reply, \
     s.stop, s.failure, s.provider, s.detail";

pub(super) const PROMPT: &str = "(SELECT text FROM session_prompt WHERE session = s.recorded)";

/// The row of a session created at `created` that has told nothing yet.
pub(super) fn fresh(created: i64) -> SessionSummary {
    SessionSummary {
        title: None,
        last_millis: created,
        entries: 0,
        mode: None,
        turn: RootTurn::Idle,
        asking: Asking::default(),
        reply: None,
    }
}

/// The columns of a row in the order [`INSERT`] and [`WRITE`] bind them. A row with
/// no report of how it is held is provisional until its journal can be read.
pub(super) fn cells(summary: &SessionSummary, held: Option<Held>) -> Vec<Value> {
    let title = summary.title.as_ref();
    let since = match summary.turn {
        RootTurn::Working { since } => Some(since),
        RootTurn::Idle | RootTurn::Stopped(_) => None,
    };
    let stop = match &summary.turn {
        RootTurn::Stopped(stop) => Some(stop),
        RootTurn::Idle | RootTurn::Working { .. } => None,
    };
    let failure = match stop {
        Some(TurnFailure::Failed(failure)) => Some(failure_cells(failure)),
        Some(TurnFailure::Interrupted | TurnFailure::Cancelled) | None => None,
    };
    let (failure, provider, detail) = failure
        .map_or((None, None, None), |(kind, provider, detail)| {
            (Some(kind), provider, detail)
        });
    params![
        title.map(|title| title.text.as_ref()),
        title.map(|title| title.source),
        summary.last_millis,
        summary.entries,
        summary.mode.as_ref().map(|mode| mode.as_str()),
        summary.turn.kind(),
        since,
        stop.map(TurnFailure::kind),
        failure,
        provider,
        detail,
        summary.asking.approvals,
        summary.asking.questions,
        summary.reply.as_ref().map(|reply| reply.as_str()),
        rank(StateGroup::of(summary)),
        held.map(|held| held == Held::Here),
    ]
}

/// The store reads TEXT only to its first NUL. Titles are read as blobs and replies
/// exclude controls, but a mode or failure can require reading the row back.
pub(in crate::sessions) fn reads_back(summary: &SessionSummary) -> bool {
    let mode = summary.mode.as_ref().map(|mode| mode.as_str());
    let detail = match &summary.turn {
        RootTurn::Stopped(TurnFailure::Failed(failure)) => failure_cells(failure).2,
        _ => None,
    };
    !mode
        .into_iter()
        .chain(detail)
        .any(|text| text.contains('\0'))
        && i64::try_from(summary.entries).is_ok()
}

/// Write `summary` as the row of `session`, held as `held` says, while it is `account`'s
/// and kept.
pub(in crate::sessions) fn write(
    db: &Db,
    (account, session): (AccountId, SessionId),
    summary: &SessionSummary,
    held: Option<Held>,
) -> DbResult<()> {
    let mut values = params![session.to_string(), account.0];
    values.extend(cells(summary, held));
    db.execute(WRITE, values).map(drop)
}

/// Write where each of the sessions `which` names stands in an order by place, as its row
/// reads where its root works now ([`PlaceOrder::of`]), whatever its account: in the turn
/// that keeps a session, and in each that renames, grants or withdraws the machine one is
/// rooted on. Deleting a machine or client writes its sessions' places in [`super::uproot`].
pub(crate) fn placed(db: &Db, which: &Which) -> DbResult<()> {
    let mut bound = Bound::default();
    let found = which.found(&mut bound);
    let sql = format!("SELECT {SITED} FROM session s {PEER} WHERE {found}");
    let sited = db.query(SqlText::Built(sql), bound.0, |row| {
        site(&mut Cells::of(row))
    })?;
    for (session, _, site) in sited {
        let PlaceOrder { name, path } = PlaceOrder::of(&site);
        let sql = "UPDATE session SET root_name = ?2, root_path = ?3 WHERE id = ?1";
        db.execute(sql, params![session.to_string(), name, path])?;
    }
    Ok(())
}

/// Write `prompt` as the opening of `session`'s first prompt, while it is `account`'s
/// and kept, and answer it as it is kept, with its ASCII letters in lower case.
pub(in crate::sessions) fn prompted(
    db: &Db,
    account: AccountId,
    session: SessionId,
    prompt: &FirstPrompt,
) -> DbResult<FirstPrompt> {
    let kept = FirstPrompt::of(&prompt.as_str().to_ascii_lowercase());
    let sql = "INSERT INTO session_prompt (session, text) \
               SELECT recorded, ?3 FROM session WHERE id = ?1 AND account = ?2 \
               ON CONFLICT (session) DO UPDATE SET text = excluded.text \
               WHERE session_prompt.text <> excluded.text";
    let values = params![session.to_string(), account.0, kept.as_str()];
    db.execute(sql, values)?;
    Ok(kept)
}

/// A row of [`SUMMARY`], `s.open` and [`SITED`].
pub(super) fn shown(cells: &mut Cells<'_>) -> DbResult<SessionRow> {
    let summary = summary(cells)?;
    let held = match cells.read()? {
        Some(true) => Held::Here,
        _ => Held::Free,
    };
    let (id, product, site) = site(cells)?;
    Ok(SessionRow {
        id,
        product,
        site,
        summary,
        held,
    })
}

/// Only the columns the title and turn hold are read: a list decodes a page of these.
fn summary(cells: &mut Cells<'_>) -> DbResult<SessionSummary> {
    let title = if cells.null() {
        cells.skip(2);
        None
    } else {
        Some(SessionTitle {
            text: utf8(cells.read()?, "a title")?.into(),
            source: cells.read()?,
        })
    };
    let last_millis = cells.read()?;
    let entries = u64::try_from(cells.integer()?).map_err(corrupt_by)?;
    let mode = cells
        .read::<Option<String>>()?
        .map(TryInto::try_into)
        .transpose()
        .map_err(corrupt_by)?;
    let turn = match spelling(cells)? {
        TurnKind::Working => Some(RootTurn::Working {
            since: cells.read()?,
        }),
        TurnKind::Idle => {
            cells.skip(1);
            Some(RootTurn::Idle)
        }
        TurnKind::Stopped => {
            cells.skip(1);
            None
        }
    };
    let asking = Asking {
        approvals: u32::try_from(cells.integer()?).map_err(corrupt_by)?,
        questions: u32::try_from(cells.integer()?).map_err(corrupt_by)?,
    };
    let reply = cells
        .read::<Option<String>>()?
        .map(ReplyLine::try_from)
        .transpose()
        .map_err(corrupt_by)?;
    let turn = match turn {
        Some(turn) => {
            cells.skip(4);
            turn
        }
        None => RootTurn::Stopped(stop(cells)?),
    };
    Ok(SessionSummary {
        title,
        last_millis,
        entries,
        mode,
        turn,
        asking,
        reply,
    })
}

fn stop(cells: &mut Cells<'_>) -> DbResult<TurnFailure> {
    if cells.null() {
        return Err(corrupt("a stopped turn says nothing of why"));
    }
    let stop = match spelling(cells)? {
        TurnFailureKind::Interrupted => TurnFailure::Interrupted,
        TurnFailureKind::Cancelled => TurnFailure::Cancelled,
        TurnFailureKind::Failed => return Ok(TurnFailure::Failed(cells.read()?)),
    };
    cells.skip(3);
    Ok(stop)
}

fn corrupt_by(error: impl std::fmt::Display) -> skyhook::db::DbError {
    corrupt(format!("a session's row: {error}"))
}

/// The rank `state` holds `group` by, which orders groups as their enum does.
pub(super) fn rank(group: StateGroup) -> i64 {
    let at = StateGroup::ALL.iter().position(|each| *each == group);
    i64::try_from(at.expect("a group is among them all")).expect("a few groups")
}

fn group(rank: i64) -> DbResult<StateGroup> {
    let at = usize::try_from(rank).ok();
    let group = at.and_then(|at| StateGroup::ALL.get(at).copied());
    group.ok_or_else(|| corrupt(format!("{rank} ranks no state")))
}

/// What a list counts of `session s`: the join its search reads each first prompt by, and
/// the predicate of every filter but those of its rows alone. `matched` numbers the
/// sessions that hold its search, where they are known.
fn found(
    bound: &mut Bound,
    scope: &Scope,
    query: &ListQuery,
    matched: Option<&str>,
) -> (String, String) {
    let mut texts = String::new();
    // The numbers come first: every index holds them, and few others need their row read.
    let sought = match (&query.search, matched) {
        (None, _) => String::new(),
        (Some(search), None) => {
            // As text, not a `LIKE` pattern, whose length SQLite bounds.
            let sought = bound.bind(search.as_str().to_ascii_lowercase());
            let titled = format!("instr(s.title_order, {sought}) > 0");
            // No prompt is looked up where the title matches, as it can be long.
            texts = format!(
                "LEFT JOIN session_prompt t ON t.session = iif({titled}, NULL, s.recorded)"
            );
            format!("iif(t.text IS NULL, {titled}, instr(t.text, {sought}) > 0) AND ")
        }
        (Some(_), Some(numbers)) => {
            let numbers = bound.bind(format!("[{numbers}]"));
            // `+` keeps them to a check of what the order's index reads.
            format!("+s.recorded IN (SELECT value FROM json_each({numbers})) AND ")
        }
    };
    let found = sought + &bound.found(scope, query.filter.chats);
    let found = match &query.filter.workspace {
        Some(WorkspaceScope::Host { host, path }) => found + &bound.on(*host, Some(path)),
        Some(WorkspaceScope::Other) => found + " AND s.peer IS NULL",
        None => found,
    };
    (texts, found)
}

/// Whether all that a list counts is on one host.
fn on_host(scope: &Scope, query: &ListQuery) -> bool {
    scope.narrowed.is_some() || matches!(query.filter.workspace, Some(WorkspaceScope::Host { .. }))
}

/// Reads the sessions by one host's index. The planner has no statistics to choose it by,
/// and would read all the account's in the order asked for.
const BY_PEER: &str = "INDEXED BY session_by_peer";

/// What a list sorts by first, in order, as an index on the session's columns holds it;
/// nothing for its last activity, which every order sorts by next.
fn sorted(key: SortKey) -> &'static [&'static str] {
    match key {
        SortKey::Title => &["title_order"],
        SortKey::Product => &["product"],
        SortKey::Place => &["root_name", "root_path"],
        SortKey::State => &["state"],
        SortKey::LastActive => &[],
    }
}

fn count(value: i64) -> u32 {
    u32::try_from(value).unwrap_or(u32::MAX)
}

/// Count what the search, chat policy and workspace scope find, before row filters, and
/// number the sessions a search finds, as reading every text again would cost as much.
fn counts(db: &Db, scope: &Scope, query: &ListQuery) -> DbResult<(FilterCounts, Option<String>)> {
    let mut counts = FilterCounts::default();
    let mut matched = query.search.as_ref().map(|_| String::new());
    let mut bound = Bound::default();
    let (texts, found) = found(&mut bound, scope, query, None);
    let (numbers, by) = match matched {
        // The index is in the order the prompts are kept in.
        Some(_) => ("group_concat(s.recorded)", "INDEXED BY session_searched"),
        None => ("NULL", ""),
    };
    let by = if on_host(scope, query) { BY_PEER } else { by };
    let sql = format!(
        "SELECT s.place, s.peer, s.state, count(*), {numbers} FROM session s {by} {texts} \
         WHERE {found} GROUP BY s.place, s.peer, s.state"
    );
    db.scan(sql, bound.0, |row| -> DbResult<_> {
        let mut cells = Cells::of(row);
        let place = spelling(&mut cells)?;
        let peer = cells.read::<Option<i64>>()?;
        let state = group(cells.integer()?)?;
        let n = cells.integer()?;
        let add = |total: &mut u32| *total = count(i64::from(*total) + n);
        add(counts.of(state));
        // A deleted root still counts towards its state, but no longer names a host.
        let host = match (place, peer) {
            (PlaceKind::Scratch, _) => {
                add(&mut counts.server);
                None
            }
            (PlaceKind::Machine, peer) => peer.map(|id| HostId::Machine(MachineId(id))),
            (PlaceKind::Own, peer) => peer.map(|id| HostId::Client(ClientId(id))),
        };
        if let Some(host) = host {
            add(counts.hosts.entry(host).or_default());
        }
        if let Some(matched) = &mut matched {
            if !matched.is_empty() {
                matched.push(',');
            }
            matched.push_str(cells.text()?);
        }
        Ok(std::ops::ControlFlow::Continue(()))
    })?;
    Ok((counts, matched))
}

/// The rows of a page in order, with a lookahead to tell whether another follows.
fn listed(scope: &Scope, query: &ListQuery, matched: Option<&str>) -> (String, Vec<Value>) {
    let mut bound = Bound::default();
    let (texts, mut found) = found(&mut bound, scope, query, matched);
    if let Some(on) = &query.filter.host {
        found += &bound.on(on.host(), on.path());
    }
    let groups = query.filter.groups;
    if groups != Groups::ALL {
        let ranks: Vec<_> = groups.iter().map(|group| bound.bind(rank(group))).collect();
        found += &format!(" AND s.state IN ({})", ranks.join(", "));
    }
    if let Some(session) = query.filter.session {
        found += &format!(" AND s.id = {}", bound.bind(session.to_string()));
    }
    let order = query.start.order();
    // A filter of one group leaves one state, and chats alone of one chat product one
    // product: sorted by what is left one, the rows sort by what follows it.
    let pinned = match order.key {
        SortKey::State => groups.single().is_some(),
        SortKey::Product => query.filter.chats == Chats::Only && scope.chats.len() == 1,
        SortKey::Title | SortKey::Place | SortKey::LastActive => false,
    };
    let first = match pinned {
        true => &[],
        false => sorted(order.key),
    };
    let (direction, after) = match order.direction {
        Direction::Ascending => (" ASC", ">"),
        Direction::Descending => (" DESC", "<"),
    };
    let columns = |table: &str, suffix: &str| {
        first
            .iter()
            .copied()
            .chain(["last_activity", "id"])
            .map(|column| format!("{table}.{column}{suffix}"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    if let Start::After(Cursor { at, .. }) = &query.start {
        let Position { key, last, id } = at;
        // The key's values are bound only where the order sorts by them first.
        let keyed = match key {
            _ if first.is_empty() => Vec::new(),
            Sorted::Title(title) => vec![bound.bind(title.as_str())],
            Sorted::Product(product) => vec![bound.bind(product.as_str())],
            Sorted::Place(PlaceOrder { name, path }) => {
                vec![bound.bind(name.as_str()), bound.bind(path.as_str())]
            }
            Sorted::State(state) => vec![bound.bind(rank(*state))],
            Sorted::LastActive => Vec::new(),
        };
        let values: String = keyed.iter().map(|key| format!("{key}, ")).collect();
        let (last, id) = (bound.bind(*last), bound.bind(id.to_string()));
        let keys = columns("s", "");
        found += &format!(" AND ({keys}) {after} ({values}{last}, {id})");
    }
    let sorted = columns("s", direction);
    // A host needs a sort. Keep just the keys and rowids of the best rows and the
    // lookahead in that sort, then join the details in page order. An account scan
    // streams directly, and looking up every row twice would not help an unbounded list.
    let host_first = query.filter.host.is_some() || on_host(scope, query);
    let by = if host_first { BY_PEER } else { "" };
    let listed = if host_first && query.rows != PageRows::EVERY {
        let limit = bound.bind(query.rows.get());
        let keys = columns("s", "");
        let page_order = columns("page", direction);
        format!(
            "WITH page AS (SELECT s.recorded, {keys} \
             FROM session s {by} {texts} WHERE {found} ORDER BY {sorted} LIMIT {limit} + 1) \
             SELECT {SUMMARY}, s.open, {SITED} FROM page CROSS JOIN session s \
             ON s.recorded = page.recorded {PEER} ORDER BY {page_order}"
        )
    } else {
        format!(
            "SELECT {SUMMARY}, s.open, {SITED} FROM session s {by} {texts} {PEER} \
             WHERE {found} ORDER BY {sorted}"
        )
    };
    (listed, bound.0)
}

/// The page `query` asks for of the sessions `scope` lists, with a first page the counts
/// of each group of those it finds.
pub(in crate::sessions) fn page(db: &Db, scope: &Scope, query: &ListQuery) -> DbResult<ListPage> {
    let (counts, matched) = query
        .counts()
        .then(|| counts(db, scope, query))
        .transpose()?
        .unzip();
    let matched = matched.flatten();
    // State counts cover every possible row in this snapshot, including uprooted ones.
    if counts.as_ref() == Some(&FilterCounts::default()) {
        return Ok(ListPage {
            rows: Vec::new(),
            counts,
            next: None,
        });
    }
    let (listed, bound) = listed(scope, query, matched.as_deref());
    let rows = query.rows.get();
    let order = query.start.order();
    let mut shown = db.query_up_to(listed, bound, rows + 1, |row| shown(&mut Cells::of(row)))?;
    let next = shown.get(rows).map(|_| Cursor {
        direction: order.direction,
        at: Position::of(order.key, &shown[rows - 1]),
    });
    shown.truncate(rows);
    Ok(ListPage {
        rows: shown,
        counts,
        next,
    })
}

/// A session still to settle, with its last summary only if it was left open. A
/// provisional row already shows as free if its journal cannot be read.
type Unsettled = (AccountId, SessionId, HostName, Option<SessionSummary>);

pub(in crate::sessions) fn unsettled(db: &Db) -> DbResult<Vec<Unsettled>> {
    let sql = format!(
        "SELECT {SUMMARY}, s.account, s.id, CAST(s.product AS BLOB), s.open \
         FROM session s WHERE s.open IS NOT 0"
    );
    db.query(SqlText::Built(sql), Vec::new(), |row| {
        // A provisional row need not have a readable summary. Check `open` first.
        let mut cells = Cells::from(row, 14);
        let (account, SessionKey(id)) = cells.read()?;
        let product = product(&mut cells)?;
        let open = cells.read::<Option<bool>>()?;
        let last = open.map(|_| summary(&mut Cells::of(row))).transpose()?;
        Ok((account, id, product, last))
    })
}

#[cfg(test)]
mod tests {

    use skyhook_base::host::{Arch, Os};
    use skyhook_base::path::TargetPath;
    use skyhook_display::config::mode::ModeName;
    use skyhook_display::product::Presentation;
    use skyhook_display::provider::ProviderErrorKind;
    use skyhook_display::session::{Failure, TitleSource};
    use skyhook_display::{Found, OnHost, Order, Site, Uprooted};

    use super::*;
    use crate::link::{PeerId, Role};
    use crate::sessions::index::{Narrowed, Rooted, find, insert, list, mark, uproot};
    use crate::store::Database;

    /// A new system store, kept while the directory is.
    fn store() -> (tempfile::TempDir, Database) {
        let root = tempfile::tempdir().unwrap();
        let store = Database::open(root.path().join("system.db")).unwrap();
        (root, store)
    }

    async fn write<T: Send + 'static>(
        store: &Database,
        write: impl FnOnce(&Db) -> DbResult<T> + Send + 'static,
    ) -> T {
        store.write(write).await.unwrap()
    }

    fn account(db: &Db, name: &str) -> AccountId {
        let sql = "INSERT INTO account \
                   (name, role, kind, created, enrolment_token, enrolment_token_hash) \
                   VALUES (?1, 'user', 'local', 0, randomblob(32), randomblob(32))";
        AccountId(db.insert(sql, params![name]).unwrap())
    }

    fn peer(db: &Db, account: AccountId, kind: &str, name: &'static str) -> (PeerId, &'static str) {
        let sql = "INSERT INTO peer (kind, owner, account, public_key, name, os, arch, status, \
                   enrolled, target) VALUES (?1, 'account', ?2, randomblob(32), ?3, ?4, ?5, \
                   'enrolled', 0, CASE ?1 WHEN 'machine' THEN 'visible' END)";
        let values = params![kind, account.0, name, Os::ALL[0], Arch::ALL[0]];
        (PeerId(db.insert(sql, values).unwrap()), name)
    }

    fn id(id: u8) -> SessionId {
        SessionId::from_bytes([id; 16])
    }

    /// What `account` lists of the products hosted here, from no terminal: `skyhook-chat`
    /// presents its sessions as chats.
    fn scope(account: AccountId) -> Scope {
        Scope {
            account,
            narrowed: None,
            hosted: ["skyhook", "tools", "skyhook-chat"]
                .map(|product| product.parse().unwrap())
                .into(),
            chats: vec!["skyhook-chat".parse().unwrap()],
        }
    }

    /// Keep session `session` of `account`'s, of `product`, rooted as `rooted`, its row
    /// `summary`.
    fn kept(
        db: &Db,
        account: AccountId,
        session: SessionId,
        (product, rooted): (&str, &Rooted),
        summary: &SessionSummary,
    ) -> HostName {
        let product = product.parse().unwrap();
        insert(db, (account, session), &product, rooted).unwrap();
        super::write(db, (account, session), summary, Some(Held::Free)).unwrap();
        product
    }

    /// Compare whole pages, including counts and the cursor that advances each query.
    fn pages(db: &Db, scope: &Scope, rows: &[Found], mut query: ListQuery) -> DbResult<()> {
        loop {
            let expected = query.page(rows.iter().cloned());
            assert_eq!(page(db, scope, &query)?, expected, "{query:?}");
            let Some(next) = expected.next else {
                return Ok(());
            };
            query.start = Start::After(next);
        }
    }

    /// The same labelled sessions feed the index and the display's in-memory query.
    /// No row of the reference list comes from a SQL read.
    #[tokio::test]
    async fn the_index_pages_sessions_as_the_rules_page_them() {
        let (_root, store) = store();
        write(&store, |db| {
            let alice = account(db, "alice");
            let laptop = peer(db, alice, "client", "Laptop");
            let desk = peer(db, alice, "client", "Desk");
            let bench = peer(db, alice, "machine", "Bénch");
            let rack = peer(db, alice, "machine", "Rack");
            let own = |(client, name): (PeerId, &str), path: &str| {
                let workspace = path.to_owned();
                let root = Rooted::Own {
                    client,
                    workspace: workspace.clone(),
                };
                (
                    root,
                    Site::Client {
                        client: ClientId(client.0),
                        name: name.into(),
                        workspace,
                    },
                )
            };
            let on = |(peer, name): (PeerId, &str), path: &str| {
                let (machine, workspace) = (MachineId(peer.0), TargetPath::new(path));
                let root = Rooted::Machine {
                    machine,
                    workspace: workspace.clone(),
                };
                (
                    root,
                    Site::Machine {
                        machine,
                        name: Some(name.into()),
                        workspace,
                    },
                )
            };
            let scratch = || (Rooted::Scratch, Site::Scratch);
            let (main, chat, tools) = ("skyhook", "skyhook-chat", "tools");
            let none = Asking::default();
            let approval = Asking {
                approvals: 1,
                ..none
            };
            let question = Asking {
                questions: 2,
                ..none
            };
            let work = || RootTurn::Working { since: 1 };
            let stop = || RootTurn::Stopped(TurnFailure::Interrupted);
            let title = |text: &str, source| {
                Some(SessionTitle {
                    text: text.into(),
                    source,
                })
            };
            let user = |text| title(text, TitleSource::User);
            let generated = title("Parser work", TitleSource::Generated);
            let alpha = user("Alpha");
            // Their suffixes after the NUL, not their ids, decide their order.
            let (z, a) = (user("A\0Z"), user("a\0a"));
            let fix = Some("Fix 50%_of the parser");
            let search = Some("an axb search");
            let path = Some(r"alpine\path");
            use RootTurn::Idle;
            let mut rows = Vec::new();
            for (number, product, (root, site), title, turn, asking, last, prompt) in [
                (1, main, scratch(), generated, Idle, none, 10, fix),
                (2, tools, own(laptop, "/w"), alpha, work(), none, 20, None),
                (3, main, own(laptop, "/w"), None, stop(), none, 20, search),
                (4, main, scratch(), user("alpha"), work(), approval, 5, None),
                (5, chat, scratch(), user("gamma"), Idle, question, 10, None),
                (6, main, scratch(), user("a_b"), Idle, none, 30, None),
                (7, chat, scratch(), user("ALPHA%"), Idle, none, 5, path),
                (
                    8,
                    chat,
                    on(bench, "/b"),
                    user("Beta"),
                    stop(),
                    question,
                    15,
                    None,
                ),
                (
                    9,
                    chat,
                    on(bench, "/b"),
                    user("busy"),
                    work(),
                    none,
                    3,
                    None,
                ),
                (10, main, own(desk, "/w"), z, Idle, none, 8, None),
                (11, main, own(laptop, "/v"), a, Idle, none, 8, None),
                (12, main, on(bench, "/a"), None, work(), none, 12, fix),
                (13, main, on(bench, "/b"), None, Idle, none, 8, fix),
                (14, tools, on(bench, "/a"), None, Idle, none, 8, None),
                (
                    15,
                    main,
                    on(rack, "/a"),
                    None,
                    Idle,
                    none,
                    8,
                    Some("archive"),
                ),
                (16, "retired", scratch(), None, Idle, none, 8, None),
            ] {
                let id = id(number);
                let summary = SessionSummary {
                    title,
                    turn,
                    asking,
                    ..fresh(last)
                };
                let presentation = if product == chat {
                    Presentation::Chat
                } else {
                    Presentation::Workbench
                };
                let product = kept(db, alice, id, (product, &root), &summary);
                let prompt = prompt.map(FirstPrompt::of);
                if let Some(prompt) = &prompt {
                    prompted(db, alice, id, prompt)?;
                }
                let row = SessionRow {
                    id,
                    product,
                    site,
                    summary,
                    held: Held::Free,
                };
                rows.push(Found {
                    row,
                    prompt,
                    presentation,
                });
            }
            let bob = account(db, "bob");
            kept(db, bob, id(17), (main, &Rooted::Scratch), &fresh(8));
            kept(db, alice, id(18), (main, &Rooted::Scratch), &fresh(8));
            assert!(mark(db, alice, id(18))?);

            let (laptop, desk, bench, rack) = (laptop.0, desk.0, bench.0, rack.0);
            let listed = scope(alice);
            let terminal = |client, product: &str| Narrowed::Terminal {
                client,
                root: "/w".into(),
                product: product.parse().unwrap(),
            };
            let attached = |machine, product: &str| Narrowed::Machine {
                machine,
                product: product.parse().unwrap(),
            };
            let scopes = [
                (Some(terminal(laptop, main)), vec![3]),
                (Some(terminal(laptop, tools)), vec![2]),
                (Some(terminal(desk, main)), vec![10]),
                (Some(attached(bench, main)), vec![12, 13]),
                (Some(attached(bench, tools)), vec![14]),
                (Some(attached(rack, main)), vec![15]),
                (None, (1..=15).collect()),
            ];
            let every = ListQuery::first(Order::NEWEST, PageRows::EVERY);
            for (narrowed, expected) in scopes {
                let machine = matches!(narrowed, Some(Narrowed::Machine { .. }));
                let scope = Scope {
                    narrowed,
                    ..listed.clone()
                };
                let mut shown = Vec::new();
                for found in &rows {
                    let visible = expected.contains(&found.row.id.to_bytes()[0]);
                    assert_eq!(
                        scope.presents(&found.row),
                        visible.then_some(found.presentation)
                    );
                    if visible {
                        shown.push(found.clone());
                    }
                }
                let ids = |one| {
                    let sessions = list(db, &scope, one).unwrap();
                    let mut ids =
                        Vec::from_iter(sessions.into_iter().map(|(id, ..)| id.to_bytes()[0]));
                    ids.sort_unstable();
                    ids
                };
                assert_eq!(ids(None), expected);
                for number in 1..=18 {
                    let session = id(number);
                    let visible = expected.contains(&number);
                    assert_eq!(ids(Some(session)), visible.then_some(number).as_slice());
                    // Terminals look across the account, even at unhosted products,
                    // to explain why they cannot resume a session. Machines do not.
                    let reachable = if machine { visible } else { number <= 16 };
                    assert_eq!(find(db, &scope, session)?.is_some(), reachable, "{number}");
                    let mut one = every.clone();
                    one.filter.session = Some(session);
                    pages(db, &scope, &shown, one)?;
                }
                for chats in [Chats::Shown, Chats::Hidden, Chats::OnlyAsking, Chats::Only] {
                    let mut query = ListQuery::first(Order::NEWEST, PageRows::try_from(2).unwrap());
                    query.filter.chats = chats;
                    pages(db, &scope, &shown, query)?;
                }
                let mut query = ListQuery::first(Order::NEWEST, PageRows::try_from(1).unwrap());
                query.search = Some("a".parse().unwrap());
                for host in [
                    HostId::Client(ClientId(laptop.0)),
                    HostId::Machine(MachineId(bench.0)),
                ] {
                    query.filter.host = Some(OnHost::Host(host));
                    pages(db, &scope, &shown, query.clone())?;
                }
                // One row per page, with the same paths on other hosts and other paths
                // on these hosts. A connection's own narrowing still applies.
                for (host, path) in [
                    (HostId::Client(ClientId(laptop.0)), "/w"),
                    (HostId::Machine(MachineId(bench.0)), "/a"),
                ] {
                    let mut query = ListQuery::first(Order::NEWEST, PageRows::try_from(1).unwrap());
                    query.filter.workspace = Some(WorkspaceScope::Host {
                        host,
                        path: path.into(),
                    });
                    pages(db, &scope, &shown, query)?;
                }
                if scope.narrowed.is_none() {
                    check_queries(db, &scope, shown, ClientId(laptop.0), MachineId(bench.0))?;
                }
            }
            // A match can contribute to state counts without counting on any host.
            uproot(db, Role::Machine, rack)?;
            let archived = rows.iter_mut().find(|r| r.row.id == id(15)).unwrap();
            archived.row.site = Site::Deleted(Uprooted::Machine);
            let mut query = every;
            query.search = Some("archive".parse().unwrap());
            pages(db, &listed, &rows, query.clone())?;
            query.filter.workspace = Some(WorkspaceScope::Other);
            pages(db, &listed, &rows, query)
        })
        .await;
    }

    /// Vary each dimension without multiplying the whole query space.
    fn check_queries(
        db: &Db,
        listed: &Scope,
        mut shown: Vec<Found>,
        client: ClientId,
        machine: MachineId,
    ) -> DbResult<()> {
        let check = |query| pages(db, listed, &shown, query);
        let mut every = ListQuery::first(Order::NEWEST, PageRows::EVERY).uncounted();
        check(every.clone())?;
        every.filter.host = Some(OnHost::Host(HostId::Machine(machine)));
        check(every)?;
        for key in [
            SortKey::Title,
            SortKey::Product,
            SortKey::Place,
            SortKey::State,
            SortKey::LastActive,
        ] {
            for (direction, size) in [(Direction::Ascending, 1), (Direction::Descending, 7)] {
                let order = Order { key, direction };
                let mut query = ListQuery::first(order, size.try_into().unwrap());
                check(query.clone())?;
                let mut hosted =
                    ListQuery::first(order, PageRows::try_from(1).unwrap()).uncounted();
                hosted.filter.host = Some(OnHost::Host(HostId::Machine(machine)));
                check(hosted)?;
                // Pin the leading sort column and cross ties in both directions.
                match key {
                    SortKey::State => query.filter.groups = Groups::only(StateGroup::Idle),
                    SortKey::Product => query.filter.chats = Chats::Only,
                    _ => continue,
                }
                query.rows = PageRows::try_from(1).unwrap();
                check(query.clone())?;
                query.filter.host = Some(OnHost::Host(HostId::Machine(machine)));
                check(query)?;
            }
        }
        let small = ListQuery::first(Order::NEWEST, PageRows::try_from(2).unwrap());
        for (text, chats) in [
            ("alp", Chats::Shown),
            ("a_b", Chats::Hidden),
            ("50%_OF", Chats::OnlyAsking),
            ("INE\\PA", Chats::Only),
            ("%", Chats::Shown),
            ("no matches", Chats::Shown),
        ] {
            let mut query = small.clone();
            query.filter.chats = chats;
            query.search = Some(text.parse().unwrap());
            check(query)?;
        }
        for host in [
            None,
            Some(OnHost::Host(HostId::Client(client))),
            Some(OnHost::Host(HostId::Machine(machine))),
            Some(OnHost::Workspace {
                machine,
                workspace: TargetPath::new("/a"),
            }),
        ] {
            for groups in [
                Groups::ALL,
                Groups::only(StateGroup::Idle),
                Groups::only(StateGroup::NeedsYou),
                Groups::except(StateGroup::NeedsYou),
            ] {
                let mut query = small.clone();
                query.filter.groups = groups;
                query.filter.host = host.clone();
                check(query)?;
            }
        }
        let mut scoped = small.clone();
        scoped.filter.chats = Chats::Hidden;
        scoped.filter.workspace = Some(WorkspaceScope::Other);
        check(scoped.clone())?;
        scoped.filter.workspace = Some(WorkspaceScope::Host {
            host: HostId::Machine(machine),
            path: "/b".into(),
        });
        scoped.search = Some("parser".parse().unwrap());
        check(scoped.clone())?;
        scoped.filter.host = Some(OnHost::Host(HostId::Client(client)));
        check(scoped)?;
        let mut one = ListQuery::first(Order::NEWEST, PageRows::try_from(1).unwrap());
        one.filter.host = Some(OnHost::Host(HostId::Machine(machine)));
        one.filter.session = Some(id(13));
        check(one)?;
        // Move a row on each side past the cursor. The next page must skip
        // the one now before it and include the one it showed earlier.
        let mut rest = small;
        rest.start = Start::After(page(db, listed, &rest)?.next.unwrap());
        for (number, last) in [(4, 25), (6, 1)] {
            let found = shown.iter_mut().find(|r| r.row.id == id(number)).unwrap();
            let row = &mut found.row;
            row.summary.last_millis = last;
            super::write(db, (listed.account, row.id), &row.summary, Some(row.held))?;
        }
        pages(db, listed, &shown, rest)
    }

    #[tokio::test]
    async fn lookup_listing_and_settlement_keep_the_whole_product_name() {
        let (_root, store) = store();
        write(&store, |db| {
            let alice = account(db, "alice");
            let session = id(1);
            let product: HostName = "skyhook\0suffix".parse().unwrap();
            let mut scope = scope(alice);
            scope.hosted.push(product.clone());
            let owner = (alice, session);
            insert(db, owner, &product, &Rooted::Scratch)?;
            let mut summary = fresh(0);
            summary.title = Some(SessionTitle {
                text: "a\0title".into(),
                source: TitleSource::User,
            });
            super::write(db, owner, &summary, Some(Held::Here))?;

            assert_eq!(find(db, &scope, session)?.unwrap().0, product);
            let every = ListQuery::first(Order::NEWEST, PageRows::EVERY);
            let listed = page(db, &scope, &every)?;
            assert_eq!(listed.rows[0].product, product);
            assert_eq!(listed.rows[0].summary, summary);
            assert_eq!(listed.counts.unwrap().server, 1);
            assert_eq!(unsettled(db)?, [(alice, session, product, Some(summary))]);
            Ok(())
        })
        .await;
    }

    /// A row reads back as it was written, whatever its title, mode, reply and counts,
    /// whatever its root's turn: working since when, stopped with each failure, and idle
    /// again; and open here or not.
    #[tokio::test]
    async fn a_row_reads_back_as_written() {
        let root = crate::store::tests::populated();
        let store = Database::open(root.path().join("system.db")).unwrap();
        let alice = AccountId(7);
        let session = write(&store, move |db| {
            let mut query = ListQuery::first(Order::NEWEST, PageRows::EVERY);
            query.search = Some("First text".parse().unwrap());
            let found = || page(db, &scope(alice), &query);
            let session = found()?.rows[0].id;
            prompted(db, alice, session, &FirstPrompt::of("New text"))?;
            assert!(found()?.rows.is_empty());
            Ok(session)
        })
        .await;
        let failed = |failure| RootTurn::Stopped(TurnFailure::Failed(failure));
        let turns = [
            RootTurn::Working { since: 7 },
            RootTurn::Stopped(TurnFailure::Interrupted),
            RootTurn::Stopped(TurnFailure::Cancelled),
            failed(Failure::Refused("no".into())),
            failed(Failure::OutputLimit),
            failed(Failure::Provider(
                "down".into(),
                ProviderErrorKind::Transport,
            )),
            failed(Failure::Other("odd".into())),
            RootTurn::Idle,
        ];
        for (at, turn) in turns.into_iter().enumerate() {
            let written = SessionSummary {
                title: Some(SessionTitle {
                    text: format!("title {at}").into(),
                    source: TitleSource::Generated,
                }),
                last_millis: 3,
                entries: 9,
                mode: Some("plan".parse::<ModeName>().unwrap()),
                turn,
                asking: Asking {
                    approvals: 1,
                    questions: 2,
                },
                reply: Some("Done.".to_owned().try_into().unwrap()),
            };
            let (row, held) = (written.clone(), [Held::Here, Held::Free][at % 2]);
            write(&store, move |db| {
                super::write(db, (alice, session), &row, Some(held))
            })
            .await;
            let mut every = ListQuery::first(Order::NEWEST, PageRows::EVERY);
            every.search = Some("New text".parse().unwrap());
            let read = store
                .read(move |db| page(db, &scope(alice), &every))
                .await
                .unwrap();
            assert_eq!((&read.rows[0].summary, read.rows[0].held), (&written, held));
        }
    }
}
