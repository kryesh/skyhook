//! Inventory work: mapped components receiving external input owing a look at their entries,
//! which the sweeps and probes of the paths stepping through them wait on.

use super::*;

/// An input state at a location component `$c` owns is unread: in the code of one of its files,
/// in one of its files as a binary image, or on one of its interfaces. `states` lists them.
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
            $crate::store::ledger::facts::unread_input!("us")
        )
    };
}

/// An unswept live path enters component `$c` in its one step, created or edited since `$c`'s
/// latest look by work other than its own sweep or probe: one the look recorded stands as the
/// look left it, and one its sweep corrects is that sweep's to finish. `paths` lists them.
macro_rules! lone_step {
    (paths $c:expr) => {
        concat!(
            "SELECT os.path FROM path_step os JOIN path op ON op.node=os.path AND \
             op.status='unswept' JOIN node oo ON oo.id=os.path AND oo.merged_into IS NULL WHERE \
             os.component=",
            $c,
            " AND os.position=0 AND NOT EXISTS (SELECT 1 FROM path_step ot WHERE ot.path=os.path \
             AND ot.position=1) AND EXISTS (SELECT 1 FROM event_node oe WHERE oe.node=os.path AND \
             oe.effect='changed' AND oe.kind!='tested' AND oe.kind IN ('created','edited') AND \
             oe.event>ifnull((SELECT oi.event FROM component_inventory oi WHERE oi.component=",
            $c,
            "),0) AND NOT ",
            $crate::store::ledger::standing::owns!("sweep", "oe.event", "os.path"),
            " AND NOT ",
            $crate::store::ledger::standing::owns!("probe", "oe.event", "os.path"),
            ")"
        )
    };
    ($c:expr) => {
        concat!("EXISTS (", lone_step!(paths $c), ")")
    };
}

/// Component `$c` owes an inventory look: a mapped, recorded component receiving external input
/// with no look recorded, or whose look is stale, or that holds a leftover no look settled, an
/// unlinked input state at its locations or a lone step newer than its look. A look recorded
/// outside one of its own stands on nothing. The leftovers move no basis, so two looks that
/// leave one exhaust it.
macro_rules! inventory_owed {
    ($c:expr) => {
        concat!(
            "EXISTS (SELECT 1 FROM component co LEFT JOIN component_inventory ci ON \
             ci.component=co.node WHERE co.node=",
            $c,
            " AND co.status='recorded' AND co.input AND ",
            $crate::store::work::scope::mapped!("co.node"),
            " AND (ifnull(",
            $crate::store::ledger::bearing::basis!("inventory", "co.node"),
            ">",
            $crate::store::ledger::standing::stamp!("inventory", "ci.event", "co.node"),
            ",1) OR ",
            unread_at!("co.node"),
            " OR ",
            lone_step!("co.node"),
            "))"
        )
    };
}

/// Component `$c`'s look is owed and not exhausted.
macro_rules! inventory_pending {
    ($c:expr) => {
        pending!("inventory", $c, inventory_owed!($c))
    };
}

/// No component path `$p` steps through owes a pending look, one of those [`Ready`] read as
/// `held`: its sweep or probe waits for them.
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
    "SELECT hn.id FROM node hn WHERE hn.kind='component' AND hn.merged_into IS NULL AND ",
    inventory_pending!("hn.id")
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

/// One look per component, the most waited-on first, then in map order.
pub(super) const INVENTORY: Sql = phase_sql!(
    ranked waiting!("n.id"), waiting!("?1");
    "inventory",
    "component",
    inventory_owed!("n.id"),
    "1",
    "NULL",
    "NULL"
);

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
    #[serde(skip_serializing_if = "Vec::is_empty")]
    #[schemars(transform = skyhook_tools::schema::Absence::List)]
    pub(crate) inputs: Vec<StateId>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    #[schemars(transform = skyhook_tools::schema::Absence::List)]
    pub(crate) paths: Vec<PathId>,
}

/// What is left over at component `node`; none when nothing is.
pub(in crate::store) fn leftover(db: &Db, node: NodeId) -> Result<Option<SubjectLeftover>> {
    let inputs = rows(
        db,
        concat!(unread_at!(states "?1"), " ORDER BY 1"),
        params![node],
        |row| Ok(StateId(row.get(0)?)),
    )?;
    let paths = rows(
        db,
        concat!(lone_step!(paths "?1"), " ORDER BY 1"),
        params![node],
        |row| Ok(PathId(row.get(0)?)),
    )?;
    Ok(
        (!inputs.is_empty() || !paths.is_empty()).then_some(SubjectLeftover {
            node,
            inputs,
            paths,
        }),
    )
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
pub(super) mod tests {
    use skyhook_base::bounded::Bounded;
    use skyhook_display::job::JobState;

    use super::*;
    use crate::store::tests::{
        access, begun, child_agent, end_job, fixture, location, path, premise, serve, sweep, text,
        within,
    };
    use crate::store::work::queues::tests::queued;

    /// A mapped component owning `<name>/lib.c` and the interface `<name>-api` that receives
    /// external input.
    pub(in crate::store) fn entered(store: &Store, actor: &AgentId, name: &str) -> ComponentId {
        let new = NewComponent {
            title: text(name),
            body: text("fixture"),
            input: true,
            files: Listed::of([text(&format!("{name}/lib.c"))]),
            interfaces: Listed::of([format!("{name}-api").parse().unwrap()]),
        };
        let created = store.upsert(actor, &Upsert::Create(NewNode::Component(new)));
        ComponentId::of(created.unwrap())
    }

    /// Mark `component` inventoried within a look of it.
    pub(in crate::store) fn look(store: &Store, component: ComponentId) {
        within(store, &Begin::Inventory(Listed::of([component])), |agent| {
            let marked = StatusChange::Component {
                id: component,
                status: ComponentMark::Inventoried,
            };
            store.set_status(agent, marked, &text("looked")).unwrap();
        });
    }

    /// Edit `component` by `actor`.
    fn edit(
        store: &Store,
        actor: &AgentId,
        component: ComponentId,
        edit: impl FnOnce(&mut ComponentEdit),
    ) {
        let mut change = ComponentEdit {
            id: component,
            title: None,
            body: None,
            input: None,
            files: Listed::default(),
            interfaces: Listed::default(),
        };
        edit(&mut change);
        let change = Upsert::Edit(NodeEdit::Component(change));
        store.upsert(actor, &change).unwrap();
    }

    /// An input state read at `at`, on no path.
    fn input_at(store: &Store, actor: &AgentId, at: Location) -> StateId {
        let new = NewState::Input(NewInput {
            title: text("request"),
            body: text("fixture"),
            location: at,
            trust: Trust::Untrusted,
        });
        let created = store.upsert(actor, &Upsert::Create(NewNode::State(new)));
        StateId::of(created.unwrap())
    }

    /// A mapped component receiving external input owes a look, and one that receives none, is
    /// retracted, or was recorded within a task does not. A look recorded outside one of its own
    /// leaves it owed, and one recorded within it settles it: a restated status, an edit of its
    /// title or body and a file it loses, even to a new component, owe nothing; setting a
    /// component's input owes it a look and clearing it owes none; a file another agent gives it
    /// owes the look again, the next look beginning with what it was given since the look that
    /// stands, past one that marked nothing, a file the look takes itself does not, and an
    /// environment serving one of its interfaces owes it again, the next look told of that and
    /// given nothing, its own take left out.
    #[test]
    fn a_component_owes_its_look_until_one_is_recorded() {
        let (_session, store, actor) = fixture();
        let [gateway, retracted] =
            ["gateway", "retracted"].map(|name| entered(&store, &actor, name));
        let internal = crate::store::tests::component(&store, &actor, "internal");
        let settling = Begin::Settle(Listed::of([premise(&store, &actor, PremiseScope::Code)]));
        within(&store, &settling, |agent| entered(&store, agent, "split"));
        let retract = StatusChange::Component {
            id: retracted,
            status: ComponentMark::Retracted,
        };
        store
            .set_status(&actor, retract, &text("in error"))
            .unwrap();
        let owed = || queued(&store, Phase::Inventory);
        assert_eq!(owed(), [NodeId::from(gateway)]);

        let marked = StatusChange::Component {
            id: gateway,
            status: ComponentMark::Inventoried,
        };
        store
            .set_status(&actor, marked.clone(), &text("looked"))
            .unwrap();
        assert_eq!(owed(), [NodeId::from(gateway)], "a look outside its task");
        look(&store, gateway);
        assert!(owed().is_empty());
        let restated = StatusChange::Component {
            id: gateway,
            status: ComponentMark::Recorded,
        };
        store
            .set_status(&actor, restated, &text("as it was"))
            .unwrap();
        assert!(owed().is_empty(), "a restated status");
        edit(&store, &actor, gateway, |edit| {
            edit.title = Some(text("edge gateway"));
            edit.body = Some(text("terminates TLS"));
        });
        assert!(owed().is_empty(), "a title and body edit");
        let taker = NewComponent {
            title: text("listener"),
            body: text("fixture"),
            input: false,
            files: Listed::of([text("gateway/lib.c")]),
            interfaces: Listed::default(),
        };
        store
            .upsert(&actor, &Upsert::Create(NewNode::Component(taker)))
            .unwrap();
        assert!(owed().is_empty(), "a file lost to a new component");
        edit(&store, &actor, internal, |edit| edit.input = Some(true));
        assert_eq!(owed(), [NodeId::from(internal)], "input set");
        edit(&store, &actor, internal, |edit| edit.input = Some(false));
        assert!(owed().is_empty(), "input cleared");

        edit(&store, &actor, gateway, |edit| {
            edit.files = Listed::of([text("gateway/tls.c")]);
        });
        assert_eq!(owed(), [NodeId::from(gateway)], "a file given");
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
        edit(&store, &agent, gateway, |edit| {
            edit.files = Listed::of([text("retracted/lib.c")]);
        });
        store.set_status(&agent, marked, &text("looked")).unwrap();
        end_job(&store, job);
        assert!(owed().is_empty(), "a file the look takes");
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
    /// component's locations, or an unswept path of one step into it created or edited since its
    /// latest look by work other than its own sweep. A leftover owes the component one more look
    /// at the basis its last look rested on, two exhausting it, until it is given a new file; a
    /// path reading the input, or its merge into another, settles it. A look begins with the
    /// leftovers of its component by id.
    #[test]
    fn a_leftover_is_offered_to_its_component_twice_per_basis() {
        let (_session, store, actor) = fixture();
        let [gateway, backend] = ["gateway", "backend"].map(|name| entered(&store, &actor, name));
        let lone = path(&store, &actor, "lone", &[backend]);
        for component in [gateway, backend] {
            look(&store, component);
        }
        let owed = || queued(&store, Phase::Inventory);
        assert!(owed().is_empty(), "a path of one step its look left");
        within(&store, &Begin::Sweep(Listed::of([lone])), |sweeper| {
            let edit = Upsert::Edit(NodeEdit::Path(PathEdit {
                id: lone,
                title: None,
                body: Some(text("one call")),
                steps: None,
            }));
            store.upsert(sweeper, &edit).unwrap();
            assert!(owed().is_empty(), "its own sweep's edit");
        });

        let header = location("gateway/lib.c", 12);
        let unread = input_at(&store, &actor, header.clone());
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
        let leftover = |component: ComponentId| {
            let (agent, job) = child_agent(&store, JobState::Running);
            let work = Begin::Inventory(Listed::of([component]));
            let begun = store.begin(&agent, &work).unwrap();
            end_job(&store, job);
            (begun.task, begun.leftover)
        };
        let (second, left) = leftover(gateway);
        let inputs = vec![header];
        let held = SubjectLeftover {
            node: gateway.into(),
            inputs,
            paths: Vec::new(),
        };
        assert_eq!(left, [held], "the look begins with it");
        assert!(owed().is_empty(), "two looks at one basis");
        let exhausted = store.synthesis(&[]).unwrap().exhausted;
        assert_eq!(
            (exhausted.iter())
                .map(|entry| (entry.phase, entry.node, entry.tasks.len()))
                .collect::<Vec<_>>(),
            [(Phase::Inventory, gateway.into(), 2)]
        );
        assert_eq!(exhausted[0].tasks.last(), Some(&second));
        edit(&store, &actor, gateway, |edit| {
            edit.files = Listed::of([text("gateway/route.c")]);
        });
        assert_eq!(owed(), [NodeId::from(gateway)], "a new file");

        let restep = Upsert::Edit(NodeEdit::Path(PathEdit {
            id: lone,
            title: None,
            body: Some(text("still one call")),
            steps: None,
        }));
        store.upsert(&actor, &restep).unwrap();
        assert_eq!(
            owed(),
            [NodeId::from(backend), gateway.into()],
            "a path of one step edited since the look"
        );
        let held = SubjectLeftover {
            node: backend.into(),
            inputs: Vec::new(),
            paths: vec![lone],
        };
        assert_eq!(leftover(backend).1, [held]);
        sweep(&store, lone);
        assert_eq!(owed(), [NodeId::from(gateway)], "a swept one");
    }

    /// Looks are offered most waited-on first, by the unswept paths stepping through each
    /// component, then in map order. A page holds every entry past its cursor, however small it
    /// is asked to be, and continues past one no longer offered in the same order.
    #[test]
    fn looks_go_to_the_most_waited_on_component_first() {
        let (_session, store, actor) = fixture();
        let [gateway, parser, store_] =
            ["gateway", "parser", "store"].map(|name| entered(&store, &actor, name));
        path(&store, &actor, "write", &[gateway, store_]);
        path(&store, &actor, "read", &[parser, store_]);
        path(&store, &actor, "keep", &[store_]);
        let [gateway, parser, store_] = [gateway, parser, store_].map(NodeId::from);
        let spent = &Spent::default();
        let page = |after: NodeId| {
            let page = Page::new(after.0, Bounded::new::<1>());
            let listing = store.read(|db| {
                super::super::page(db, Phase::Inventory, page, &Ready::read(db, spent)?)
            });
            let listing = listing.unwrap();
            let listed: Vec<NodeId> = listing.items.iter().map(|entry| entry.node).collect();
            (listed, listing.next_after)
        };
        assert_eq!(page(NodeId(0)), (vec![store_, gateway, parser], None));
        begun(
            &store,
            &Begin::Inventory(Listed::of([ComponentId::of(store_)])),
        );
        assert_eq!(page(store_), (vec![gateway, parser], None));
    }
}
