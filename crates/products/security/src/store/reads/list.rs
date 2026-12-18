//! Keyset listings of one kind of record: live nodes, environments or tasks.

use std::collections::BTreeSet;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use skyhook::db::{Db, optional_enum_column, params};
use skyhook_base::bounded::Bounded;

use super::{
    super::*,
    neighbours::{files, interfaces, states, steps},
};

// Records of one kind, filtered: live nodes, environments or tasks.
#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum ListQuery {
    Component {
        /// Those a step of this path lies in
        path: Option<PathId>,
        /// Members of each listed node's view to include
        #[serde(default)]
        fields: BTreeSet<ComponentField>,
    },
    Path {
        /// Those with a step in this component
        component: Option<ComponentId>,
        /// Those with a step or access in this file
        file: Option<Text>,
        status: Option<PathStatus>,
        /// Members of each listed node's view to include
        #[serde(default)]
        fields: BTreeSet<PathField>,
    },
    State {
        scope: Option<StateScope>,
        /// Those this path reads or writes
        path: Option<PathId>,
        /// Only recorded inputs no unretracted path reads
        #[serde(default)]
        unlinked: bool,
    },
    Premise {
        scope: Option<PremiseScope>,
        status: Option<PremiseStatus>,
    },
    Flaw {
        status: Option<FlawStatus>,
        component: Option<ComponentId>,
    },
    Candidate {
        root: Option<FlawId>,
        state: Option<Status>,
    },
    /// The root's reportable candidates, even before its first report
    Scenario {
        root: FlawId,
    },
    Finding {},
    Environment {},
    Task {},
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Deserialize, JsonSchema)]
#[schemars(inline)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ComponentField {
    Files,
    Interfaces,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Deserialize, JsonSchema)]
#[schemars(inline)]
#[serde(rename_all = "snake_case")]
pub(crate) enum PathField {
    Steps,
    States,
}

/// A listed record: a node's summary, an environment or a task.
#[derive(Serialize, JsonSchema)]
#[serde(untagged)]
#[schemars(rename = "Listed")]
pub(crate) enum ListItem {
    Node(ListedNode),
    Environment(EnvironmentView),
    Task(Task),
}

impl Keyed for ListItem {
    fn key(&self) -> i64 {
        match self {
            Self::Node(node) => node.key(),
            Self::Environment(environment) => environment.key(),
            Self::Task(task) => task.key(),
        }
    }
}

/// A node's own status, by its kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(untagged)]
pub(crate) enum NodeStatus {
    Record(RecordStatus),
    Path(PathStatus),
    Premise(PremiseStatus),
    Flaw(FlawStatus),
    Candidate(Status),
}

/// A live node as a listing shows it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, JsonSchema)]
pub(crate) struct NodeSummary {
    pub(crate) id: NodeId,
    pub(crate) title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) status: Option<NodeStatus>,
}

impl Keyed for NodeSummary {
    fn key(&self) -> i64 {
        self.id.0
    }
}

/// A listed node with the members of its view its listing asked for, each as a read of the
/// node shows it.
#[derive(Clone, Debug, Serialize, JsonSchema)]
pub(crate) struct ListedNode {
    #[serde(flatten)]
    pub(crate) node: NodeSummary,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) files: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) interfaces: Option<Vec<InterfaceName>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) steps: Option<Vec<Step>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) states: Option<Vec<AccessRef>>,
}

impl Keyed for ListedNode {
    fn key(&self) -> i64 {
        self.node.key()
    }
}

/// The node of `kind` in a row of its id, title and own status.
pub(super) fn summary(row: &libsql::Row, kind: NodeKind) -> Result<NodeSummary> {
    let status = match kind {
        NodeKind::Component | NodeKind::State => {
            optional_enum_column(row, 2)?.map(NodeStatus::Record)
        }
        NodeKind::Path => optional_enum_column(row, 2)?.map(NodeStatus::Path),
        NodeKind::Premise => optional_enum_column(row, 2)?.map(NodeStatus::Premise),
        NodeKind::Flaw => optional_enum_column(row, 2)?.map(NodeStatus::Flaw),
        NodeKind::Candidate => optional_enum_column(row, 2)?.map(NodeStatus::Candidate),
        NodeKind::Finding => None,
    };
    Ok(NodeSummary {
        id: NodeId(row.get(0)?),
        title: row.get(1)?,
        status,
    })
}

/// Live nodes read as `n` after key `?1`, of kind `?2`, with `$status` and from `$from` where
/// `$filter` holds.
macro_rules! list_sql {
    ($status:literal, $from:literal, $filter:expr) => {
        concat!(
            "SELECT n.id,n.title,",
            $status,
            " FROM node n ",
            $from,
            " WHERE n.kind=?2 AND n.merged_into IS NULL AND n.id>?1 AND ",
            $filter,
            " ORDER BY n.id"
        )
    };
}

/// A kind's listing where each of its filters from `?3` holds or is unset; given `$key`, the
/// nodes one set filter finds by its index, so that the listing reads only those.
macro_rules! keyed_sql {
    ($status:literal, $from:literal, $filters:expr $(,)?) => {
        list_sql!($status, $from, $filters)
    };
    ($status:literal, $from:literal, $filters:expr, $key:literal) => {
        list_sql!(
            $status,
            $from,
            concat!("n.id IN (", $key, ") AND ", $filters)
        )
    };
}

macro_rules! components {
    ($($key:literal)?) => {
        keyed_sql!(
            "c.status",
            "JOIN component c ON c.node=n.id",
            "(?3 IS NULL OR EXISTS (SELECT 1 FROM path_step s WHERE s.path=?3 AND \
             s.component=n.id))",
            $($key)?
        )
    };
}

macro_rules! paths {
    ($($key:literal)?) => {
        keyed_sql!(
            "p.status",
            "JOIN path p ON p.node=n.id",
            "(?3 IS NULL OR EXISTS (SELECT 1 FROM path_step s WHERE s.component=?3 AND \
             s.path=n.id)) AND (?4 IS NULL OR EXISTS (SELECT 1 FROM path_step s JOIN \
             code_location l ON l.location=s.location WHERE s.path=n.id AND l.file=?4) OR \
             EXISTS (SELECT 1 FROM path_state x JOIN code_location l ON l.location=x.location \
             WHERE x.path=n.id AND l.file=?4)) AND (?5 IS NULL OR p.status=?5)",
            $($key)?
        )
    };
}

macro_rules! states {
    ($($key:literal)?) => {
        keyed_sql!(
            "s.status",
            "JOIN state s ON s.node=n.id",
            concat!(
                "(?3 IS NULL OR s.scope=?3) AND (?4 IS NULL OR EXISTS (SELECT 1 FROM path_state \
                 x WHERE x.path=?4 AND x.state=n.id)) AND (NOT ?5 OR ",
                $crate::store::ledger::facts::unread_input!("s"),
                ")"
            ),
            $($key)?
        )
    };
}

/// What a listing of live nodes reads: their kind, its statement, and the filters it binds
/// from `?3`.
pub(super) type Select = (NodeKind, &'static str, Vec<libsql::Value>);

fn components(path: Option<PathId>) -> Select {
    let sql = match path {
        Some(_) => components!("SELECT component FROM path_step WHERE path=?3"),
        None => components!(),
    };
    (NodeKind::Component, sql, params![path])
}

fn paths(
    component: Option<ComponentId>,
    file: Option<&Text>,
    status: Option<PathStatus>,
) -> Select {
    let sql = match (component, file, status) {
        (Some(_), ..) => paths!("SELECT path FROM path_step WHERE component=?3"),
        (None, Some(_), _) => paths!(
            "SELECT s.path FROM code_location l JOIN path_step s ON s.location=l.location WHERE \
             l.file=?4 UNION SELECT x.path FROM code_location l JOIN path_state x ON \
             x.location=l.location WHERE l.file=?4"
        ),
        (None, None, Some(_)) => paths!("SELECT node FROM path WHERE status=?5"),
        (None, None, None) => paths!(),
    };
    let file = file.map(Text::as_str);
    (NodeKind::Path, sql, params![component, file, status])
}

fn states_of(scope: Option<StateScope>, path: Option<PathId>, unlinked: bool) -> Select {
    let sql = match (path, unlinked, scope) {
        (Some(_), ..) => states!("SELECT state FROM path_state WHERE path=?4"),
        (None, true, _) => states!("SELECT state FROM input_state"),
        (None, false, Some(_)) => states!("SELECT node FROM state WHERE scope=?3"),
        (None, false, None) => states!(),
    };
    (NodeKind::State, sql, params![scope, path, unlinked])
}

fn premises(scope: Option<PremiseScope>, status: Option<PremiseStatus>) -> Select {
    let sql = list_sql!(
        "p.status",
        "JOIN premise_standing p ON p.node=n.id",
        "(?3 IS NULL OR p.scope=?3) AND (?4 IS NULL OR p.status=?4)"
    );
    (NodeKind::Premise, sql, params![scope, status])
}

fn flaws(status: Option<FlawStatus>, component: Option<ComponentId>) -> Select {
    let sql = match component {
        Some(_) => {
            "SELECT n.id,n.title,f.status FROM flaw x CROSS JOIN node n ON n.id=x.node \
             JOIN flaw_standing f ON f.node=n.id WHERE x.component=?4 AND x.node>?1 AND \
             n.merged_into IS NULL AND (?3 IS NULL OR f.status=?3) ORDER BY x.node"
        }
        None => list_sql!(
            "f.status",
            "JOIN flaw_standing f ON f.node=n.id",
            "(?3 IS NULL OR f.status=?3)"
        ),
    };
    (NodeKind::Flaw, sql, params![status, component])
}

fn candidates(root: Option<FlawId>, state: Option<Status>) -> Select {
    let sql = match root {
        Some(_) => {
            "SELECT n.id,n.title,s.state FROM candidate_flaw r CROSS JOIN node n ON \
             n.id=r.candidate JOIN candidate_state s ON s.candidate=n.id WHERE \
             r.flaw=?3 AND r.position=0 AND r.candidate>?1 AND n.merged_into IS NULL \
             AND (?4 IS NULL OR s.state=?4) ORDER BY r.candidate"
        }
        None => list_sql!(
            "s.state",
            "JOIN candidate_state s ON s.candidate=n.id",
            "(?4 IS NULL OR s.state=?4)"
        ),
    };
    (NodeKind::Candidate, sql, params![root, state])
}

fn scenarios(root: FlawId) -> Select {
    let sql = list_sql!(
        "s.state",
        "JOIN finding_scenario s ON s.candidate=n.id",
        "s.root=?3"
    );
    (NodeKind::Candidate, sql, params![root])
}

fn findings() -> Select {
    (NodeKind::Finding, list_sql!("NULL", "", "1"), params![])
}

/// Every live node of `kind`, as its unfiltered listing reads them.
pub(super) fn every(kind: NodeKind) -> Select {
    match kind {
        NodeKind::Component => components(None),
        NodeKind::Path => paths(None, None, None),
        NodeKind::State => states_of(None, None, false),
        NodeKind::Premise => premises(None, None),
        NodeKind::Flaw => flaws(None, None),
        NodeKind::Candidate => candidates(None, None),
        NodeKind::Finding => findings(),
    }
}

impl ListQuery {
    /// `node` with the members of its view this listing asks for.
    fn listed(&self, db: &Db, node: NodeSummary) -> Result<ListedNode> {
        let id = node.id;
        let mut listed = ListedNode {
            node,
            files: None,
            interfaces: None,
            steps: None,
            states: None,
        };
        match self {
            Self::Component { fields, .. } => {
                for field in fields {
                    match field {
                        ComponentField::Files => listed.files = Some(files(db, id)?),
                        ComponentField::Interfaces => {
                            listed.interfaces = Some(interfaces(db, id)?);
                        }
                    }
                }
            }
            Self::Path { fields, .. } => {
                for field in fields {
                    match field {
                        PathField::Steps => listed.steps = Some(steps(db, id)?),
                        PathField::States => listed.states = Some(states(db, id)?),
                    }
                }
            }
            Self::State { .. }
            | Self::Premise { .. }
            | Self::Flaw { .. }
            | Self::Candidate { .. }
            | Self::Scenario { .. }
            | Self::Finding {}
            | Self::Environment {}
            | Self::Task {} => {}
        }
        Ok(listed)
    }
}

impl Store {
    /// A page of records of one kind, oldest first.
    pub(crate) fn list(&self, query: &ListQuery, page: Page) -> Result<Listing<ListItem>> {
        let (kind, sql, filters) = match query {
            ListQuery::Environment {} => {
                return Ok(self.environments(page)?.map(ListItem::Environment));
            }
            ListQuery::Task {} => return Ok(self.task_page(page)?.map(ListItem::Task)),
            ListQuery::Component { path, .. } => components(*path),
            ListQuery::Path {
                component,
                file,
                status,
                ..
            } => paths(*component, file.as_ref(), *status),
            ListQuery::State {
                scope,
                path,
                unlinked,
            } => states_of(*scope, *path, *unlinked),
            ListQuery::Premise { scope, status } => premises(*scope, *status),
            ListQuery::Flaw { status, component } => flaws(*status, *component),
            ListQuery::Candidate { root, state } => candidates(*root, *state),
            ListQuery::Scenario { root } => scenarios(*root),
            ListQuery::Finding {} => findings(),
        };
        let bound = [params![page.after, kind], filters].concat();
        self.read(|db| {
            let nodes = first_rows(db, sql, bound, page.limit(), |row| summary(row, kind))?;
            let nodes = (nodes.into_iter())
                .map(|node| query.listed(db, node))
                .collect::<Result<_>>()?;
            Ok(Listing::keyset(nodes, page).map(ListItem::Node))
        })
    }
}

// A keyset page: records after `after`, at most `limit` of them.
#[derive(Clone, Copy, Debug, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Page {
    pub(crate) after: i64,
    pub(crate) limit: Bounded<1, 1000>,
}
impl Page {
    pub(crate) const fn new(after: i64, limit: Bounded<1, 1000>) -> Self {
        Self { after, limit }
    }
    pub(crate) fn limit(self) -> usize {
        u64::from(self.limit) as usize
    }
}
impl Default for Page {
    fn default() -> Self {
        Self::new(0, Bounded::new::<100>())
    }
}

/// One keyset page: the records read and the cursor to continue from, `None` at the end.
#[derive(Clone, Debug, Serialize, JsonSchema)]
pub(crate) struct Listing<T> {
    pub(crate) items: Vec<T>,
    pub(crate) next_after: Option<i64>,
}
impl<T> Listing<T> {
    pub(crate) fn map<U>(self, wrap: impl FnMut(T) -> U) -> Listing<U> {
        Listing {
            items: self.items.into_iter().map(wrap).collect(),
            next_after: self.next_after,
        }
    }
}
impl<T> std::ops::Deref for Listing<T> {
    type Target = [T];
    fn deref(&self) -> &[T] {
        &self.items
    }
}
impl<T> IntoIterator for Listing<T> {
    type Item = T;
    type IntoIter = std::vec::IntoIter<T>;
    fn into_iter(self) -> Self::IntoIter {
        self.items.into_iter()
    }
}
impl<T: Keyed> Listing<T> {
    /// A full page continues after its last key; a shorter one is the end.
    pub(crate) fn keyset(items: Vec<T>, page: Page) -> Self {
        let next_after = (items.len() == page.limit())
            .then(|| items.last().map(Keyed::key))
            .flatten();
        Self { items, next_after }
    }
}

/// The record id a keyset page orders by.
pub(crate) trait Keyed {
    fn key(&self) -> i64;
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::store::tests::{
        access, component, drain, fixture, location, path, state, sweep, text,
    };

    /// The ids `record` lists, every page of them.
    fn listed(store: &Store, record: serde_json::Value) -> Vec<i64> {
        let query: ListQuery = serde_json::from_value(record).unwrap();
        let items = drain(|page| store.list(&query, page)).unwrap();
        items.iter().map(Keyed::key).collect()
    }

    /// A path lists by a component it steps through, a file one of its steps or accesses lies
    /// in, and its status, each filter narrowing the others; a component lists by a path
    /// stepping through it.
    #[test]
    fn paths_and_components_list_by_what_links_them() {
        let (_session, store, actor) = fixture();
        let [decoder, parser] = ["decoder", "parser"].map(|name| component(&store, &actor, name));
        let read = path(&store, &actor, "read", &[decoder]);
        let parse = path(&store, &actor, "parse", &[parser]);
        let edit = PathEdit {
            id: parse,
            title: None,
            body: None,
            steps: Some(Listed::of([PathStep {
                component: parser,
                location: Some(location("parser/lib.c", 3)),
                note: text("parses"),
            }])),
        };
        store
            .upsert(&actor, &Upsert::Edit(NodeEdit::Path(edit)))
            .unwrap();
        sweep(&store, read);
        let (read, parse) = (read.0, parse.0);
        for (record, ids) in [
            (json!({"kind": "path", "component": decoder}), vec![read]),
            (json!({"kind": "path", "component": parser}), vec![parse]),
            (json!({"kind": "path", "file": "read/net.c"}), vec![read]),
            (json!({"kind": "path", "file": "parser/lib.c"}), vec![parse]),
            (json!({"kind": "path", "status": "unswept"}), vec![parse]),
            (
                json!({"kind": "path", "component": decoder, "status": "unswept"}),
                vec![],
            ),
            (json!({"kind": "path"}), vec![read, parse]),
            (json!({"kind": "component", "path": parse}), vec![parser.0]),
            (json!({"kind": "component"}), vec![decoder.0, parser.0]),
        ] {
            assert_eq!(listed(&store, record.clone()), ids, "{record}");
        }
    }

    /// A state lists by a path reading or writing it and by its scope; a recorded input lists
    /// as unlinked while no unretracted path reads it.
    #[test]
    fn states_list_by_the_paths_accessing_them() {
        let (_session, store, actor) = fixture();
        let decoder = component(&store, &actor, "decoder");
        let input = |path: PathId| {
            let NodeView::Path(view) = store.node(path.into()).unwrap() else {
                panic!("a path")
            };
            view.states[0].id.0
        };
        let [read, dropped, lost] =
            ["read", "dropped", "lost"].map(|name| path(&store, &actor, name, &[decoder]));
        for path in [dropped, lost] {
            let retracted = StatusChange::Path {
                id: path,
                status: PathStatus::Retracted,
            };
            store.set_status(&actor, retracted, &text("gone")).unwrap();
        }
        let id = StateId(input(lost));
        let retracted = StatusChange::State(StateMark::Retracted { id });
        store.set_status(&actor, retracted, &text("gone")).unwrap();
        let kept = state(&store, &actor, NewState::Instance);
        // A write of an input reads none of it.
        let written = StateId(input(dropped));
        let writes = [kept, written]
            .map(|state| access(read, state, Access::Write, location("decoder/lib.c", 9)));
        store.relink(&actor, &writes, &[]).unwrap();
        for (record, ids) in [
            (
                json!({"kind": "state", "path": read}),
                vec![input(read), written.0, kept.0],
            ),
            (json!({"kind": "state", "unlinked": true}), vec![written.0]),
            // Driven by the path's accesses, its instance state is still no input.
            (
                json!({"kind": "state", "path": read, "unlinked": true}),
                vec![written.0],
            ),
            (json!({"kind": "state", "scope": "instance"}), vec![kept.0]),
        ] {
            assert_eq!(listed(&store, record.clone()), ids, "{record}");
        }
    }

    /// Each field a listing asks for is that member of the node's own view, and a kind takes
    /// only its own fields.
    #[test]
    fn a_listing_carries_the_view_members_it_asks_for() {
        let (_session, store, actor) = fixture();
        let decoder = component(&store, &actor, "decoder");
        let read = path(&store, &actor, "read", &[decoder]);
        let row = |record| {
            let query: ListQuery = serde_json::from_value(record).unwrap();
            let listing = store.list(&query, Page::default()).unwrap();
            serde_json::to_value(&listing[0]).unwrap()
        };
        let view = |id: NodeId| serde_json::to_value(store.node(id).unwrap()).unwrap();
        let (path, component) = (view(read.into()), view(decoder.into()));
        let asked = row(json!({"kind": "path", "fields": ["steps", "states"]}));
        assert_eq!(
            (&asked["steps"], &asked["states"]),
            (&path["steps"], &path["states"])
        );
        let asked =
            row(json!({"kind": "component", "path": read, "fields": ["files", "interfaces"]}));
        assert_eq!(
            (&asked["files"], &asked["interfaces"]),
            (&component["files"], &component["interfaces"])
        );
        for foreign in [
            json!({"kind": "path", "fields": ["files"]}),
            json!({"kind": "state", "fields": ["steps"]}),
        ] {
            assert!(serde_json::from_value::<ListQuery>(foreign).is_err());
        }
    }
}
