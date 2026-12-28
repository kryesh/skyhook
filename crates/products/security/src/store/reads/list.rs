//! Keyset listings of one kind of record: live nodes, environments or tasks.

use std::{collections::BTreeSet, sync::LazyLock};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use skyhook::db::{Db, DbResult, Row, optional_enum_column, params};
use skyhook_base::bounded::Bounded;

use super::{
    super::*,
    neighbours::{FILES, INTERFACES, Routes, fill},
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
    pub(crate) ahead: Option<Vec<Step>>,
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
pub(super) fn summary(row: &Row, kind: NodeKind) -> DbResult<NodeSummary> {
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

/// Live nodes after `?1` where `filter` holds, with `status` through `joins`.
fn listed(status: &str, joins: &str, filter: &str) -> String {
    format!(
        "SELECT n.id,n.title,{status} FROM node n {joins} WHERE n.merged_into IS NULL AND \
         n.id>?1 AND {filter} ORDER BY n.id"
    )
}

/// Live nodes read as `n` after key `?1` from `driver`, whose `key` is each one's id, in that
/// key's order, with `status` through `joins` and where `filter` holds. An index on `driver`
/// ending in `key`, whose leading columns `filter` fixes, reads such a listing as one range
/// from the cursor. Group repeated keys in that order to list each node only once.
fn driven(status: &str, driver: &str, key: &str, joins: &str, filter: &str) -> String {
    format!(
        "SELECT n.id,n.title,{status} FROM {driver} CROSS JOIN node n ON n.id={key} {joins} \
         WHERE {key}>?1 AND n.merged_into IS NULL AND {filter} ORDER BY {key}"
    )
}

type Select = (NodeKind, &'static str, Vec<libsql::Value>);

/// An unfiltered listing: the live nodes of kind `?2` by id, a candidate at its current state.
static EVERY: LazyLock<[String; NodeKind::ALL.len()]> = LazyLock::new(|| {
    NodeKind::ALL.map(|kind| {
        let (status, joins) = match kind {
            NodeKind::Component => ("c.status", "JOIN component c ON c.node=n.id"),
            NodeKind::Path => ("p.status", "JOIN path p ON p.node=n.id"),
            NodeKind::State => ("s.status", "JOIN state s ON s.node=n.id"),
            NodeKind::Premise => ("h.status", "JOIN premise_held h ON h.premise=n.id"),
            NodeKind::Flaw => ("h.status", "JOIN flaw_held h ON h.flaw=n.id"),
            NodeKind::Candidate => ("h.state", "JOIN candidate_held h ON h.candidate=n.id"),
            NodeKind::Finding => ("NULL", ""),
        };
        listed(status, joins, "n.kind=?2")
    })
});

fn every(kind: NodeKind, after: i64) -> Select {
    (kind, &EVERY[kind as usize], params![after, kind])
}

/// Paths: through a component, in a file, of a status.
static PATHS: LazyLock<[String; 3]> = LazyLock::new(|| {
    [
        driven(
            "p.status",
            "path_step k",
            "k.path",
            "JOIN path p ON p.node=n.id",
            "k.component=?2 GROUP BY k.path HAVING \
             (?3 IS NULL OR EXISTS (SELECT 1 FROM path_step s JOIN code_location l ON \
             l.location=s.location WHERE s.path=n.id AND l.file=?3) OR EXISTS (SELECT 1 FROM \
             path_state x JOIN code_location l ON l.location=x.location WHERE x.path=n.id AND \
             l.file=?3)) AND (?4 IS NULL OR p.status=?4)",
        ),
        listed(
            "p.status",
            "JOIN path p ON p.node=n.id",
            "n.id IN (SELECT s.path FROM code_location l JOIN path_step s ON \
             s.location=l.location WHERE l.file=?2 AND s.path>?1 UNION SELECT x.path FROM \
             code_location l JOIN path_state x ON x.location=l.location WHERE l.file=?2 AND \
             x.path>?1) AND (?3 IS NULL OR p.status=?3)",
        ),
        driven("p.status", "path p", "p.node", "", "p.status=?2"),
    ]
});

fn paths(
    after: i64,
    component: Option<ComponentId>,
    file: Option<&Text>,
    status: Option<PathStatus>,
) -> Select {
    let kind = NodeKind::Path;
    let [through, in_file, of_status] = &*PATHS;
    let (sql, bound) = match (component, file.map(Text::as_str), status) {
        (Some(component), file, status) => (through, params![after, component, file, status]),
        (None, Some(file), status) => (in_file, params![after, file, status]),
        (None, None, Some(status)) => (of_status, params![after, status]),
        (None, None, None) => return every(kind, after),
    };
    (kind, sql, bound)
}

/// States: a path accesses, unlinked, of a scope.
static STATES_OF: LazyLock<[String; 3]> = LazyLock::new(|| {
    let unread = crate::store::ledger::facts::unread_input("s");
    [
        driven(
            "s.status",
            "path_state k",
            "k.state",
            "JOIN state s ON s.node=n.id",
            &format!(
                "k.path=?2 GROUP BY k.state HAVING (?3 IS NULL OR s.scope=?3) AND (NOT ?4 OR \
                 {unread})"
            ),
        ),
        driven(
            "s.status",
            "input_state i",
            "i.state",
            "JOIN state s ON s.node=n.id",
            &format!("(?2 IS NULL OR s.scope=?2) AND {unread}"),
        ),
        driven("s.status", "state s", "s.node", "", "s.scope=?2"),
    ]
});

fn states_of(
    after: i64,
    scope: Option<StateScope>,
    path: Option<PathId>,
    unlinked: bool,
) -> Select {
    let kind = NodeKind::State;
    let [accessed, unread, of_scope] = &*STATES_OF;
    let (sql, bound) = match (path, unlinked, scope) {
        (Some(path), unlinked, scope) => (accessed, params![after, path, scope, unlinked]),
        (None, true, scope) => (unread, params![after, scope]),
        (None, false, Some(scope)) => (of_scope, params![after, scope]),
        (None, false, None) => return every(kind, after),
    };
    (kind, sql, bound)
}

/// Premises: of a status, of a scope.
static PREMISES: LazyLock<[String; 2]> = LazyLock::new(|| {
    [
        driven(
            "h.status",
            "premise_held h",
            "h.premise",
            "JOIN premise p ON p.node=n.id",
            "h.status=?2 AND (?3 IS NULL OR p.scope=?3)",
        ),
        driven(
            "h.status",
            "premise p",
            "p.node",
            "JOIN premise_held h ON h.premise=n.id",
            "p.scope=?2",
        ),
    ]
});

fn premises(after: i64, scope: Option<PremiseScope>, status: Option<PremiseStatus>) -> Select {
    let kind = NodeKind::Premise;
    let [of_status, of_scope] = &*PREMISES;
    let (sql, bound) = match (status, scope) {
        (Some(status), scope) => (of_status, params![after, status, scope]),
        (None, Some(scope)) => (of_scope, params![after, scope]),
        (None, None) => return every(kind, after),
    };
    (kind, sql, bound)
}

/// Flaws: of a component, of a status.
static FLAWS: LazyLock<[String; 2]> = LazyLock::new(|| {
    [
        driven(
            "h.status",
            "flaw f",
            "f.node",
            "JOIN flaw_held h ON h.flaw=n.id",
            "f.component=?2 AND (?3 IS NULL OR h.status=?3)",
        ),
        driven("h.status", "flaw_held h", "h.flaw", "", "h.status=?2"),
    ]
});

fn flaws(after: i64, status: Option<FlawStatus>, component: Option<ComponentId>) -> Select {
    let kind = NodeKind::Flaw;
    let [of_component, of_status] = &*FLAWS;
    let (sql, bound) = match (component, status) {
        (Some(component), status) => (of_component, params![after, component, status]),
        (None, Some(status)) => (of_status, params![after, status]),
        (None, None) => return every(kind, after),
    };
    (kind, sql, bound)
}

/// Candidates: of a root, in a state.
static CANDIDATES: LazyLock<[String; 2]> = LazyLock::new(|| {
    [
        driven(
            "h.state",
            "candidate_root r",
            "r.candidate",
            "JOIN candidate_held h ON h.candidate=n.id",
            "r.root=?2 AND (?3 IS NULL OR h.state=?3)",
        ),
        driven(
            "h.state",
            "candidate_held h",
            "h.candidate",
            "",
            "h.state=?2",
        ),
    ]
});

fn candidates(after: i64, root: Option<FlawId>, state: Option<Status>) -> Select {
    let kind = NodeKind::Candidate;
    let [of_root, in_state] = &*CANDIDATES;
    let (sql, bound) = match (root, state) {
        (Some(root), state) => (of_root, params![after, root, state]),
        (None, Some(state)) => (in_state, params![after, state]),
        (None, None) => return every(kind, after),
    };
    (kind, sql, bound)
}

/// The components path `?2` steps through.
static STEPPED: LazyLock<String> = LazyLock::new(|| {
    listed(
        "c.status",
        "JOIN component c ON c.node=n.id",
        "n.id IN (SELECT component FROM path_step WHERE path=?2)",
    )
});

/// Root `?2`'s candidates as its finding's scenarios.
static SCENARIOS: LazyLock<String> = LazyLock::new(|| {
    driven(
        "s.state",
        "candidate_root r",
        "r.candidate",
        "JOIN finding_scenario s ON s.candidate=n.id",
        "r.root=?2",
    )
});

impl ListQuery {
    fn fill(&self, db: &Db, nodes: &mut [ListedNode]) -> Result<()> {
        let ids = || json_list(&nodes.iter().map(|node| node.node.id).collect::<Vec<_>>());
        match self {
            Self::Component { fields, .. } if !fields.is_empty() => {
                let ids = ids()?;
                for field in fields {
                    match field {
                        ComponentField::Files => {
                            fill(db, FILES, &ids, nodes, |node| &mut node.files)?;
                        }
                        ComponentField::Interfaces => {
                            fill(db, INTERFACES, &ids, nodes, |node| &mut node.interfaces)?;
                        }
                    }
                }
            }
            Self::Path { fields, .. } if !fields.is_empty() => {
                let ids: Vec<NodeId> = nodes.iter().map(|node| node.node.id).collect();
                let steps = fields.contains(&PathField::Steps);
                let states = fields.contains(&PathField::States);
                let mut routes = Routes::read(db, &ids, steps, states)?;
                // A field asked for is listed of every node, empty where it has none.
                for node in nodes.iter_mut() {
                    let id = node.node.id;
                    if steps {
                        let mut steps = routes.steps.remove(&id).unwrap_or_default();
                        node.ahead = Some(Step::take_ahead(&mut steps));
                        node.steps = Some(steps);
                    }
                    if states {
                        node.states = Some(routes.states.remove(&id).unwrap_or_default());
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }
}

impl Store {
    /// A page of records of one kind, oldest first.
    pub(crate) fn list(&self, query: &ListQuery, page: Page) -> Result<Listing<ListItem>> {
        let after = page.after;
        let (kind, sql, bound) = match query {
            ListQuery::Environment {} => {
                return Ok(self.environments(page)?.map(ListItem::Environment));
            }
            ListQuery::Task {} => return Ok(self.task_page(page)?.map(ListItem::Task)),
            ListQuery::Component {
                path: Some(path), ..
            } => (NodeKind::Component, STEPPED.as_str(), params![after, *path]),
            ListQuery::Component { path: None, .. } => every(NodeKind::Component, after),
            ListQuery::Path {
                component,
                file,
                status,
                ..
            } => paths(after, *component, file.as_ref(), *status),
            ListQuery::State {
                scope,
                path,
                unlinked,
            } => states_of(after, *scope, *path, *unlinked),
            ListQuery::Premise { scope, status } => premises(after, *scope, *status),
            ListQuery::Flaw { status, component } => flaws(after, *status, *component),
            ListQuery::Candidate { root, state } => candidates(after, *root, *state),
            ListQuery::Scenario { root } => (
                NodeKind::Candidate,
                SCENARIOS.as_str(),
                params![after, *root],
            ),
            ListQuery::Finding {} => every(NodeKind::Finding, after),
        };
        self.read(|db| {
            let mut items = db.query_up_to(sql, bound, page.limit(), |row| -> DbResult<_> {
                Ok(ListedNode {
                    node: summary(row, kind)?,
                    files: None,
                    interfaces: None,
                    ahead: None,
                    steps: None,
                    states: None,
                })
            })?;
            query.fill(db, &mut items)?;
            Ok(Listing::keyset(items, page).map(ListItem::Node))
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
        HIGH, access, component, decide, drain, edit, fixture, judge, location, path, premise,
        review_at, scenario, state, sweep, text,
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
        let read = path(&store, &actor, "read", &[decoder, decoder]);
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
            ahead: None,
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
        let writes = [(kept, 8), (kept, 9), (written, 9)].map(|(state, line)| {
            access(read, state, Access::Write, location("decoder/lib.c", line))
        });
        store.relink(&actor, &writes, &[]).unwrap();
        for (record, ids) in [
            (
                json!({"kind": "state"}),
                vec![input(read), written.0, id.0, kept.0],
            ),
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

    /// A standing can narrow a listing on its own or together with a scope, component or root.
    #[test]
    fn listings_narrow_by_current_standing() {
        let (_session, store, actor) = fixture();
        let code = premise(&store, &actor, PremiseScope::Code);
        let deployment = premise(&store, &actor, PremiseScope::Deployment);
        decide(&store, code, PremiseStatus::Holds);
        let [a, b] = ["a", "b"].map(|name| scenario(&store, &actor, name));
        judge(&store, a.flaw, FlawStatus::Confirmed);
        review_at(&store, a.candidate, HIGH, Verdict::Validated);
        for (record, ids) in [
            (json!({"kind": "premise"}), vec![code.0, deployment.0]),
            (
                json!({"kind": "premise", "scope": "deployment"}),
                vec![deployment.0],
            ),
            (json!({"kind": "premise", "status": "holds"}), vec![code.0]),
            (
                json!({"kind": "premise", "status": "holds", "scope": "deployment"}),
                vec![],
            ),
            (json!({"kind": "flaw"}), vec![a.flaw.0, b.flaw.0]),
            (
                json!({"kind": "flaw", "status": "confirmed"}),
                vec![a.flaw.0],
            ),
            (
                json!({"kind": "flaw", "status": "confirmed", "component": b.component}),
                vec![],
            ),
            (
                json!({"kind": "candidate", "state": "validated"}),
                vec![a.candidate.0],
            ),
            (
                json!({"kind": "candidate", "state": "validated", "root": b.flaw}),
                vec![],
            ),
            (
                json!({"kind": "scenario", "root": a.flaw}),
                vec![a.candidate.0],
            ),
        ] {
            assert_eq!(listed(&store, record.clone()), ids, "{record}");
        }
    }

    /// Each field a listing asks for is that member of the node's own view, and a kind takes
    /// only its own fields.
    #[test]
    fn a_listing_carries_the_view_members_it_asks_for() {
        let (_session, store, actor) = fixture();
        let [decoder, parser] = ["decoder", "parser"].map(|name| component(&store, &actor, name));
        let read = path(&store, &actor, "read", &[decoder, parser]);
        path(&store, &actor, "parse", &[parser]);
        let ahead = json!({"ahead": [{"component": parser, "note": "first"}]});
        edit(&store, &actor, read, ahead).unwrap();
        for (mut record, fields) in [
            (json!({"kind":"path"}), ["steps", "states"]),
            (
                json!({"kind":"component","path": read}),
                ["files", "interfaces"],
            ),
        ] {
            record["fields"] = json!(fields);
            let query = serde_json::from_value(record).unwrap();
            let listing = store.list(&query, Page::default()).unwrap();
            assert_eq!(listing.len(), 2);
            for item in listing {
                let id = NodeId(item.key());
                let view = serde_json::to_value(store.node(id).unwrap()).unwrap();
                let asked = serde_json::to_value(item).unwrap();
                if id == read.into() {
                    assert_eq!(asked["ahead"], view["ahead"]);
                    assert_eq!(asked["ahead"][0]["position"], -1);
                }
                for field in fields {
                    assert_eq!(asked[field], view[field]);
                }
            }
        }
        for foreign in [
            json!({"kind": "path", "fields": ["files"]}),
            json!({"kind": "state", "fields": ["steps"]}),
        ] {
            assert!(serde_json::from_value::<ListQuery>(foreign).is_err());
        }
    }
}
