//! Inventory work: components in scope owing a look at their entries, which the sweeps of the
//! paths stepping through them wait on.

use super::*;

/// An input state at a location component `$c` owns is unread: in the code of one of its files,
/// in one of its files as a binary image, or on one of its interfaces. One a sweep recorded stays
/// that work's, even once it ends: it records an input with its read on the path it sweeps,
/// having read the flow from there. `states` lists them.
macro_rules! unread_at {
    (states $c:expr) => {
        concat!(
            unread_at!(@code $c),
            " UNION ",
            unread_at!(@binary $c),
            " UNION ",
            unread_at!(@interface $c)
        )
    };
    ($c:expr) => {
        concat!(
            "(EXISTS (",
            unread_at!(@code $c),
            ") OR EXISTS (",
            unread_at!(@binary $c),
            ") OR EXISTS (",
            unread_at!(@interface $c),
            "))"
        )
    };
    (@code $c:expr) => {
        unread_at!(@ $c, "component_file uf JOIN code_location ul ON ul.file=uf.file")
    };
    (@binary $c:expr) => {
        unread_at!(@ $c, "component_file uf JOIN binary_location ul ON ul.image=uf.file")
    };
    (@interface $c:expr) => {
        unread_at!(@ $c, "component_interface uf JOIN interface_location ul ON \
            ul.interface=uf.interface")
    };
    (@ $c:expr, $locations:literal) => {
        concat!(
            "SELECT us.node FROM ",
            $locations,
            " JOIN input_state uz ON uz.location=ul.location JOIN state us ON us.node=uz.state \
             WHERE uf.component=",
            $c,
            " AND ",
            $crate::store::ledger::facts::unread_input!("us"),
            " AND NOT EXISTS (SELECT 1 FROM event_node uc WHERE uc.node=us.node AND \
             uc.kind='created' AND ",
            $crate::store::ledger::standing::work!(any "'sweep'", "uc.event"),
            ")"
        )
    };
}

/// No look of component `$c` stands on what its looks rest on now: none marked it, or its basis
/// moved past the one the look marking it began on. A mark recorded outside one of its looks
/// stands on nothing.
macro_rules! unlooked {
    ($c:expr) => {
        concat!(
            "ifnull(",
            $crate::store::ledger::bearing::basis!("inventory", $c),
            ">(SELECT ",
            $crate::store::ledger::standing::stamp!("inventory", "ci.event", $c),
            " FROM component_inventory ci WHERE ci.component=",
            $c,
            "),1)"
        )
    };
}
pub(in crate::store) use unlooked;

/// Component `$c` owes an inventory look: a recorded component in scope that is [`unlooked`], or
/// that holds a leftover: an unread input state at its locations. A leftover is a condition of
/// the records, not an event, so it moves no basis: the two tries at the basis its last look
/// rested on bound the looks it owes.
macro_rules! inventory_owed {
    ($c:expr) => {
        concat!(
            "EXISTS (SELECT 1 FROM component co WHERE co.node=",
            $c,
            " AND co.status='recorded' AND co.in_scope AND (",
            unlooked!("co.node"),
            " OR ",
            unread_at!("co.node"),
            "))"
        )
    };
}

/// No component path `$p` steps through owes a pending look, one of those [`Ready`] read as
/// `held`: its sweep waits for them.
macro_rules! inventoried {
    ($p:expr) => {
        concat!(
            "NOT EXISTS (SELECT 1 FROM path_step ip WHERE ip.path=",
            $p,
            " AND ip.component IN (SELECT node FROM held))"
        )
    };
}
pub(super) use inventoried;

/// The components owing a pending look, each live: those [`Ready`] binds as `held`.
pub(super) const HELD: &str = concat!(
    relations!(),
    "SELECT json_group_array(w.node) FROM work_owed w WHERE w.phase='inventory' AND ",
    workable!("inventory"),
    " AND ",
    unexhausted!("inventory", "w.node")
);

/// How many live unswept paths step through component `$c`: the sweeps its look holds back.
macro_rules! waiting {
    ($c:expr) => {
        concat!(
            "(SELECT count(DISTINCT ws.path) FROM path_step ws JOIN path wp ON wp.node=ws.path AND \
             wp.status='unswept' JOIN node wn ON wn.id=ws.path AND wn.merged_into IS NULL WHERE \
             ws.component=",
            $c,
            ")"
        )
    };
}

/// One look per component, the most waited-on first, then in map order. A look owed only for a
/// leftover waits while another component's [`unlooked`] look is pending, one of those [`Ready`]
/// binds as `held`: that look records the paths an input left over here may be read on. Looks
/// owed only for leftovers hold no look back, so none waits on another.
pub(super) const INVENTORY: Sql = Sql {
    held: true,
    ..phase_sql!(
        ranked waiting!("n.id");
        "inventory",
        "component",
        inventory_owed!("n.id"),
        concat!(
            "(",
            unlooked!("n.id"),
            " OR NOT EXISTS (SELECT 1 FROM held h WHERE ",
            unlooked!("h.node"),
            "))"
        ),
        "NULL",
        "NULL"
    )
};

/// The files and interfaces given to a component since its standing look: none listed when it
/// was given nothing.
#[derive(Clone, Debug, PartialEq, Serialize, JsonSchema)]
pub(crate) struct SubjectOwned {
    pub(crate) node: NodeId,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    #[schemars(transform = skyhook_tools::schema::Absence::List)]
    pub(crate) files: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    #[schemars(transform = skyhook_tools::schema::Absence::List)]
    pub(crate) interfaces: Vec<InterfaceName>,
}

/// What is left over at a component for its look to settle, which owes the look until settled.
#[derive(Clone, Debug, PartialEq, Serialize, JsonSchema)]
pub(crate) struct SubjectLeftover {
    pub(crate) node: NodeId,
    pub(crate) inputs: Vec<StateId>,
}

/// What is left over at component `node`; none when nothing is.
pub(in crate::store) fn leftover(db: &Db, node: NodeId) -> Result<Option<SubjectLeftover>> {
    let inputs = rows(
        db,
        concat!(unread_at!(states "?1"), " ORDER BY 1"),
        params![node],
        |row| Ok(StateId(row.get(0)?)),
    )?;
    Ok((!inputs.is_empty()).then_some(SubjectLeftover { node, inputs }))
}

/// What component `node` was given outside its looks since the basis its standing look rested
/// on, nothing included; none while no look of it stands.
pub(in crate::store) fn owned(db: &Db, node: NodeId) -> Result<Option<SubjectOwned>> {
    let Some(after) = optional(
        db,
        concat!(
            "SELECT ",
            crate::store::ledger::standing::stamp!("inventory", "ci.event", "?1"),
            " FROM component_inventory ci WHERE ci.component=?1"
        ),
        params![node],
        |row| Ok(row.get::<Option<i64>>(0)?),
    )?
    .flatten() else {
        return Ok(None);
    };
    let files = rows(
        db,
        concat!(
            "SELECT bf.file FROM component_file bf WHERE bf.component=?1 AND bf.event>?2 AND NOT ",
            crate::store::ledger::standing::owns!("inventory", "bf.event", "?1"),
            " ORDER BY bf.file"
        ),
        params![node, after],
        |row| Ok(row.get::<String>(0)?),
    )?;
    let interfaces = rows(
        db,
        concat!(
            "SELECT bi.interface FROM component_interface bi WHERE bi.component=?1 AND \
             bi.event>?2 AND NOT ",
            crate::store::ledger::standing::owns!("inventory", "bi.event", "?1"),
            " ORDER BY bi.interface"
        ),
        params![node, after],
        |row| Ok(row.get::<String>(0)?.parse()?),
    )?;
    Ok(Some(SubjectOwned {
        node,
        files,
        interfaces,
    }))
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use skyhook_display::job::JobState;

    use super::*;
    use crate::store::tests::{
        access, begun, child_agent, component_at, edit, end_job, fixture, location, look, path,
        serve, text, unlooked, upserted, within,
    };
    use crate::store::work::queues::tests::queued;

    /// An input state read at `at`, on no path.
    fn input_at(store: &Store, actor: &AgentId, at: Location) -> StateId {
        let new = NewState::Input(NewInput {
            title: text("request"),
            body: text("fixture"),
            location: at,
            trust: Trust::Untrusted,
        });
        let created = store.upsert(actor, &Upsert::Create(NewNode::State(new)));
        upserted(created.unwrap())
    }

    /// A component in scope owes a look, and one outside it or retracted does not. A look
    /// recorded outside one of its own leaves it owed, and one recorded within it settles it: a
    /// restated status, an edit of its title or body and a file it loses, even to a new
    /// component, owe nothing; a file another agent gives it owes the look again, the next look
    /// beginning with what it was given since the look that stands, past one that marked
    /// nothing, a file the look takes itself does not, and an environment serving one of its
    /// interfaces owes it again, the next look told of that and given nothing, its own take left
    /// out. The component shows its latest mark, and whether it settles the look.
    #[test]
    fn a_component_owes_its_look_until_one_is_recorded() {
        let (_session, store, actor) = fixture();
        let [gateway, retracted] =
            ["gateway", "retracted"].map(|name| unlooked(&store, &actor, name));
        let retract = StatusChange::Component {
            id: retracted,
            status: ComponentMark::Retracted,
        };
        store
            .set_status(&actor, retract, &text("in error"))
            .unwrap();
        let owed = || queued(&store, Phase::Inventory);
        let looked = || match store.node(gateway.into()).unwrap() {
            NodeView::Component(view) => view.inventoried.map(|look| look.current),
            _ => panic!("a component"),
        };
        assert_eq!(owed(), [NodeId::from(gateway)]);
        assert_eq!(looked(), None);

        let marked = StatusChange::Component {
            id: gateway,
            status: ComponentMark::Inventoried,
        };
        let mark = |agent: &AgentId| {
            json!(
                store
                    .set_status(agent, marked.clone(), &text("looked"))
                    .unwrap()
            )
        };
        let unheld = json!({"status": "recorded", "owed": ["inventory"]});
        assert_eq!(mark(&actor), unheld, "a look outside its task");
        assert_eq!(owed(), [NodeId::from(gateway)]);
        assert_eq!(looked(), Some(false));
        look(&store, gateway);
        assert!(owed().is_empty());
        assert_eq!(looked(), Some(true));
        let restated = StatusChange::Component {
            id: gateway,
            status: ComponentMark::Recorded,
        };
        store
            .set_status(&actor, restated, &text("as it was"))
            .unwrap();
        assert!(owed().is_empty(), "a restated status");
        let renamed = json!({"title": "edge gateway", "body": "terminates TLS"});
        edit(&store, &actor, gateway, renamed).unwrap();
        assert!(owed().is_empty(), "a title and body edit");
        let taker = component_at(&store, &actor, "listener", "gateway/lib.c", "listener-api");
        assert_eq!(
            owed(),
            [NodeId::from(taker)],
            "a file lost to a new component"
        );
        edit(&store, &actor, taker, json!({"in_scope": false})).unwrap();
        assert!(owed().is_empty(), "outside the scope");

        edit(&store, &actor, gateway, json!({"files": ["gateway/tls.c"]})).unwrap();
        assert_eq!(owed(), [NodeId::from(gateway)], "a file given");
        assert_eq!(looked(), Some(false));
        let looking = Begin::Inventory(Listed::of([gateway]));
        end_job(&store, crate::store::tests::begun(&store, &looking).1);
        let (agent, job) = child_agent(&store, JobState::Running);
        let begun = store.begin(&agent, &looking).unwrap();
        assert_eq!(
            begun.owned,
            [SubjectOwned {
                node: gateway.into(),
                files: vec!["gateway/tls.c".to_owned()],
                interfaces: Vec::new(),
            }],
            "past a look that marked nothing"
        );
        edit(
            &store,
            &agent,
            gateway,
            json!({"files": ["retracted/lib.c"]}),
        )
        .unwrap();
        let held = json!({"status": "inventoried", "owed": []});
        assert_eq!(mark(&agent), held, "a file the look takes");
        end_job(&store, job);
        assert!(owed().is_empty());
        serve(&store, &actor, &["gateway-api"]).unwrap();
        assert_eq!(owed(), [NodeId::from(gateway)], "a served interface");
        let (agent, _) = child_agent(&store, JobState::Running);
        let again = store
            .begin(&agent, &Begin::Inventory(Listed::of([gateway])))
            .unwrap();
        let standing = SubjectOwned {
            node: gateway.into(),
            files: Vec::new(),
            interfaces: Vec::new(),
        };
        assert_eq!(
            again.owned,
            [standing],
            "a standing look given nothing since"
        );
        assert!(again.leftover.is_empty(), "nothing left over");
        let kinds: Vec<_> = (again.changes.iter())
            .flat_map(|subject| subject.recent.iter().map(|notice| notice.kind))
            .collect();
        assert_eq!(
            kinds,
            [EventKind::Environment],
            "what moved since, but its own take"
        );
    }

    /// A look leaves a leftover only while one is recorded: an input state read nowhere at its
    /// component's locations that no sweep recorded. A leftover owes the component one
    /// more look at the basis its last look rested on, two exhausting it, until it is given a
    /// new file, offered once no other component's look owed for anything else is pending; a
    /// path reading the input, or its merge into another, settles it. A look begins with the
    /// leftovers of its component by id.
    #[test]
    fn a_leftover_is_offered_to_its_component_twice_per_basis() {
        let (_session, store, actor) = fixture();
        let [gateway, backend] = ["gateway", "backend"].map(|name| unlooked(&store, &actor, name));
        let call = path(&store, &actor, "call", &[backend]);
        for component in [gateway, backend] {
            look(&store, component);
        }
        let owed = || queued(&store, Phase::Inventory);
        within(&store, &Begin::Sweep(Listed::of([call])), |sweeper| {
            input_at(&store, sweeper, location("backend/lib.c", 4));
            assert!(owed().is_empty(), "its own sweep's input");
        });
        assert!(owed().is_empty(), "an input a sweep left unread");

        let edge = unlooked(&store, &actor, "edge");
        let header = location("gateway/lib.c", 12);
        let unread = input_at(&store, &actor, header.clone());
        assert_eq!(owed(), [NodeId::from(edge)], "a leftover waits on a look");
        look(&store, edge);
        assert_eq!(owed(), [NodeId::from(gateway)], "an input read nowhere");
        let route = path(&store, &actor, "route", &[gateway, backend]);
        let read = access(route, unread, Access::Read, header);
        store.relink(&actor, &[read], &[]).unwrap();
        assert!(owed().is_empty(), "an input a path reads");
        let duplicate = input_at(&store, &actor, location("gateway/lib.c", 13));
        assert_eq!(owed(), [NodeId::from(gateway)]);
        let merge = Merge {
            node: duplicate.into(),
            into: unread.into(),
            note: text("the same header"),
        };
        store.merge(&actor, &merge).unwrap();
        assert!(owed().is_empty(), "an input merged away");

        let header = input_at(&store, &actor, location("gateway/lib.c", 30));
        assert_eq!(owed(), [NodeId::from(gateway)]);
        let (agent, job) = child_agent(&store, JobState::Running);
        let work = Begin::Inventory(Listed::of([gateway]));
        let second = store.begin(&agent, &work).unwrap();
        let marked = StatusChange::Component {
            id: gateway,
            status: ComponentMark::Inventoried,
        };
        let marked = store.set_status(&agent, marked, &text("looked")).unwrap();
        assert_eq!(
            json!(marked),
            json!({"status": "inventoried", "owed": ["inventory"], "leftover": [header]}),
            "a look that stands, with an input still read nowhere"
        );
        end_job(&store, job);
        let left = SubjectLeftover {
            node: gateway.into(),
            inputs: vec![header],
        };
        assert_eq!(second.leftover, [left], "the look begins with it");
        assert!(owed().is_empty(), "two looks at one basis");
        let exhausted = store.synthesis(&[]).unwrap().exhausted;
        assert_eq!(
            (exhausted.iter())
                .map(|entry| (entry.phase, entry.node, entry.tasks.len()))
                .collect::<Vec<_>>(),
            [(Phase::Inventory, gateway.into(), 2)]
        );
        assert_eq!(exhausted[0].tasks.last(), Some(&second.task));

        edit(
            &store,
            &actor,
            gateway,
            json!({"files": ["gateway/route.c"]}),
        )
        .unwrap();
        assert_eq!(owed(), [NodeId::from(gateway)], "a new file");
    }

    /// Looks are offered most waited-on first, by the unswept paths stepping through each
    /// component, then in map order. The next page continues in that order even when the
    /// component at the cursor is no longer offered.
    #[test]
    fn looks_go_to_the_most_waited_on_component_first() {
        let (_session, store, actor) = fixture();
        let [gateway, parser, store_] =
            ["gateway", "parser", "store"].map(|name| unlooked(&store, &actor, name));
        path(&store, &actor, "write", &[gateway, store_]);
        path(&store, &actor, "read", &[parser, store_]);
        path(&store, &actor, "keep", &[store_]);
        let [gateway, parser, store_] = [gateway, parser, store_].map(NodeId::from);
        assert_eq!(queued(&store, Phase::Inventory), [store_, gateway, parser]);
        begun(
            &store,
            &Begin::Inventory(Listed::of([ComponentId::of(store_)])),
        );
        assert_eq!(queued(&store, Phase::Inventory), [gateway, parser]);
    }
}
