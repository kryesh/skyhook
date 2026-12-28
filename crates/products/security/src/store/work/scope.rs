//! The run's scope: the components recorded in it. A path is in scope while its entry step lies
//! in one of them, by the step's component or by the component owning its file, whatever it
//! steps through ahead of its entry or after it. What only paths
//! entering elsewhere reach owes no work: such a path, a state only they access, a flaw only
//! they step through and no candidate starting in scope holds, a premise only such work relies
//! on, and a candidate starting on one. What is recorded outside the scope stays recorded,
//! counted apart. What no path reaches yet is not outside it.

use std::sync::LazyLock;

use schemars::JsonSchema;
use serde::Serialize;
use skyhook::db::{Db, Selected};

use crate::store::*;

/// Path `p` enters outside the scope: its entry step lies in no component in scope, by its own
/// component or by the one owning the file it is located in.
pub(in crate::store) fn unscoped(p: &str) -> String {
    format!(
        "EXISTS (SELECT 1 FROM path_step ue JOIN component uc ON uc.node=ue.component WHERE \
         ue.path={p} AND ue.position=0 AND NOT uc.in_scope AND NOT EXISTS (SELECT 1 FROM \
         code_location ul JOIN component_file uf ON uf.file=ul.file JOIN component uo ON \
         uo.node=uf.component WHERE ul.location=ue.location AND uo.in_scope))"
    )
}

/// `reach` selects some path as `path`, and each enters outside the scope. It stops at the first
/// path within the scope rather than checking every step through a shared component.
fn only_outside(reach: &str) -> String {
    format!(
        "EXISTS (WITH ro AS NOT MATERIALIZED ({reach}) SELECT 1 WHERE NOT EXISTS (SELECT 1 FROM \
         ro WHERE NOT {}) AND EXISTS (SELECT 1 FROM ro))",
        unscoped("ro.path")
    )
}

/// Flaw `f` is reached only from outside the scope: by the live unretracted paths stepping
/// through its component, and by the entries of the live candidates holding it.
pub(in crate::store) fn flaw_outside(f: &str) -> String {
    only_outside(&format!(
        "SELECT fs.path FROM flaw ff JOIN path_step fs ON fs.component=ff.component JOIN path fp \
         ON fp.node=fs.path AND fp.status!='retracted' JOIN node fo ON fo.id=fs.path AND \
         fo.merged_into IS NULL WHERE ff.node={f} UNION ALL SELECT fa.path FROM candidate_flaw \
         fc JOIN candidate_action fa ON fa.candidate=fc.candidate AND fa.position=0 JOIN node fm \
         ON fm.id=fc.candidate AND fm.merged_into IS NULL WHERE fc.flaw={f}"
    ))
}

/// State `s` is reached only from outside the scope: by the unretracted paths accessing it.
pub(in crate::store) fn state_outside(s: &str) -> String {
    only_outside(&format!(
        "SELECT sa.path FROM path_state sa JOIN path sp ON sp.node=sa.path AND \
         sp.status!='retracted' WHERE sa.state={s}"
    ))
}

/// Candidate `c` starts outside the scope: its first action, the attacker's entry, does.
pub(in crate::store) fn candidate_outside(c: &str) -> String {
    format!(
        "EXISTS (SELECT 1 FROM candidate_action ce WHERE ce.candidate={c} AND ce.position=0 AND \
         {})",
        unscoped("ce.path")
    )
}

/// What the run holds outside its scope, owing no work.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, JsonSchema, Selected)]
pub(crate) struct Outside {
    /// Live paths entering outside it.
    pub(crate) paths: u64,
    /// Live candidates starting outside it.
    pub(crate) candidates: u64,
}

/// The run's scope as a task begins on it: the revision of the target it examines, the live
/// components in it and their interfaces, and the deployment premises at their standing, those
/// failing excluding what rests on them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, JsonSchema)]
pub(crate) struct Scope {
    /// As last recorded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) revision: Option<String>,
    pub(crate) components: Vec<Ref>,
    pub(crate) interfaces: Vec<ScopedInterface>,
    pub(crate) excluded: Vec<Excluded>,
    pub(crate) assumed: Vec<Assumed>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, JsonSchema, Selected)]
pub(crate) struct ScopedInterface {
    pub(crate) interface: InterfaceName,
    pub(crate) component: ComponentId,
}

/// A deployment premise standing failed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, JsonSchema)]
pub(crate) struct Excluded {
    pub(crate) premise: PremiseId,
    pub(crate) title: String,
}

/// A deployment premise standing held or undecided.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, JsonSchema)]
pub(crate) struct Assumed {
    pub(crate) premise: PremiseId,
    pub(crate) title: String,
    pub(crate) status: PremiseStatus,
}

/// The live recorded components in scope, as `c` and their node `n`: a statement from its
/// `FROM` on.
pub(in crate::store) const SCOPED: &str = " FROM component c JOIN node n ON n.id=c.node WHERE \
     n.merged_into IS NULL AND c.status='recorded' AND c.in_scope";

static COMPONENTS: LazyLock<String> =
    LazyLock::new(|| format!("SELECT n.id,n.title{SCOPED} ORDER BY n.id"));
static INTERFACES: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT interface,component FROM component_interface WHERE component IN (SELECT \
         c.node{SCOPED}) ORDER BY component,interface"
    )
});

pub(in crate::store) fn scope(db: &Db) -> Result<Scope> {
    let mut scope = Scope {
        revision: db.select_one(
            "SELECT note FROM event WHERE kind='examined' ORDER BY id DESC LIMIT 1",
            Vec::new(),
        )?,
        components: db.select(COMPONENTS.as_str(), Vec::new())?,
        interfaces: db.select(INTERFACES.as_str(), Vec::new())?,
        excluded: Vec::new(),
        assumed: Vec::new(),
    };
    for (premise, title, status) in db.select(
        "SELECT p.node,n.title,p.status FROM premise_standing p JOIN node n ON n.id=p.node WHERE \
         p.scope='deployment' AND n.merged_into IS NULL ORDER BY p.node",
        Vec::new(),
    )? {
        match status {
            PremiseStatus::Fails => scope.excluded.push(Excluded { premise, title }),
            status => scope.assumed.push(Assumed {
                premise,
                title,
                status,
            }),
        }
    }
    Ok(scope)
}

pub(in crate::store) fn outside(db: &Db) -> Result<Outside> {
    stored(
        db,
        "SELECT (SELECT count(*) FROM node_fact WHERE fact='outside' AND kind='path'),\
         (SELECT count(*) FROM node_fact WHERE fact='outside' AND kind='candidate')",
        Vec::new(),
    )
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use skyhook_display::{identity::AgentId, job::JobState};

    use super::*;
    use crate::store::queues;
    use crate::store::tests::{
        access, begun, candidate, child_agent, component, edit, end_job, fixture, flaw, location,
        path, premise, scenario, state, text,
    };

    /// A component recorded outside the scope.
    fn outside(store: &Store, actor: &AgentId, name: &str) -> ComponentId {
        let id = component(store, actor, name);
        edit(store, actor, id, json!({"in_scope": false})).unwrap();
        id
    }

    /// A component outside the scope, a path entering through it, a flaw there resting on a
    /// premise of its own and a candidate starting on that path stay recorded, counted outside
    /// the scope, and owe nothing, nor does a state only that path accesses. A path entering a
    /// component in scope is in scope whatever runs ahead of its entry, and a state an in-scope
    /// path shares with the outside one is checked as before. A premise the outside path relies
    /// on is owed a settle while a candidate starting in scope performs that path. A component
    /// in scope merged into one outside it keeps its paths in scope.
    #[test]
    fn work_reached_only_from_outside_the_scope_owes_nothing() {
        let (_session, store, actor) = fixture();
        let decoder = scenario(&store, &actor, "decoder");
        let held = premise(&store, &actor, PremiseScope::Code);
        let [shared, apart] = [(); 2].map(|_| state(&store, &actor, NewState::Instance));
        let links = [
            access(
                decoder.path,
                shared,
                Access::Write,
                location("decoder/lib.c", 3),
            ),
            Edge::FlawPremise {
                flaw: decoder.flaw,
                premise: held,
            },
        ];
        store.relink(&actor, &links, &[]).unwrap();

        let (checker, job, _) = begun(&store, &Begin::Check(Listed::of([shared])));
        let [binding, router] = ["binding", "router"].map(|name| outside(&store, &checker, name));
        let entry = path(&store, &checker, "binding", &[binding, decoder.component]);
        let inner = path(&store, &checker, "inner", &[decoder.component]);
        let ahead = json!({"ahead": [{"component": router, "note": "routes"}]});
        edit(&store, &checker, inner, ahead).unwrap();
        let wrapper = flaw(&store, &checker, binding);
        let [assumed, read] = [(); 2].map(|_| premise(&store, &checker, PremiseScope::Code));
        let at = location("binding/lib.c", 5);
        let links = [
            access(entry, shared, Access::Read, at.clone()),
            access(entry, apart, Access::Write, at),
            Edge::FlawPremise {
                flaw: wrapper,
                premise: assumed,
            },
            Edge::PathPremise {
                path: entry,
                premise: read,
            },
        ];
        store.relink(&checker, &links, &[]).unwrap();
        candidate(&store, &checker, entry, &[decoder.flaw]);
        end_job(&store, job);

        let owed = |phase| {
            (queues::tests::summary(&store, phase).into_iter())
                .map(|(node, _)| node)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            owed(Phase::Sweep),
            [NodeId::from(decoder.path), inner.into()]
        );
        assert_eq!(owed(Phase::Check), [NodeId::from(shared)]);
        assert_eq!(owed(Phase::Settle), [NodeId::from(held)]);
        assert!(owed(Phase::Chain).is_empty());
        assert_eq!(owed(Phase::Review), [NodeId::from(decoder.candidate)]);
        let counted = Outside {
            paths: 1,
            candidates: 1,
        };
        assert_eq!(store.synthesis(&[]).unwrap().outside, counted);
        let coverage = store.coverage().unwrap();
        assert_eq!(coverage.outside, counted);
        assert_eq!((coverage.checked, coverage.unchecked), (0, 1));

        let performing = CandidateEdit {
            id: decoder.candidate,
            title: None,
            body: None,
            actions: Some(vec![decoder.path, entry].try_into().unwrap()),
            chain: None,
        };
        let performing = Upsert::Edit(NodeEdit::Candidate(performing));
        store.upsert(&actor, &performing).unwrap();
        assert_eq!(owed(Phase::Settle), [NodeId::from(held), read.into()]);

        let copy = outside(&store, &actor, "copy");
        let merge = Merge {
            node: decoder.component.into(),
            into: copy.into(),
            note: text("same"),
        };
        store.merge(&actor, &merge).unwrap();
        let coverage = store.coverage().unwrap();
        assert_eq!(coverage.outside, counted);
        assert_eq!(coverage.components, 1);
        let NodeView::Component(survivor) = store.node(copy.into()).unwrap() else {
            panic!("a component")
        };
        assert!(survivor.in_scope);
    }

    /// A task begins with the run's scope: the revision last recorded, the components in it with
    /// their interfaces, and the deployment premises at their standing, a failing one excluded
    /// and the rest assumed.
    #[test]
    fn begin_lists_the_components_in_scope_and_the_deployment_premises() {
        let (_session, store, actor) = fixture();
        let decoder = component(&store, &actor, "decoder");
        outside(&store, &actor, "binding");
        let [failing, open] = [(); 2].map(|_| premise(&store, &actor, PremiseScope::Deployment));
        let fails = StatusChange::Premise {
            id: failing,
            status: PremiseStatus::Fails,
        };
        store.set_status(&actor, fails, &text("excluded")).unwrap();
        for revision in ["1.0", "1.1"] {
            store.examined(&actor, &text(revision)).unwrap();
        }
        let (settler, _) = child_agent(&store, JobState::Running);
        let begun = store
            .begin(&settler, &Begin::Settle(Listed::of([open])))
            .unwrap();
        let title = "the length is checked".to_owned();
        let scope = Scope {
            revision: Some("1.1".to_owned()),
            components: vec![Ref {
                id: decoder.into(),
                title: "decoder".to_owned(),
            }],
            interfaces: vec![ScopedInterface {
                interface: "decoder-api".parse().unwrap(),
                component: decoder,
            }],
            excluded: vec![Excluded {
                premise: failing,
                title: title.clone(),
            }],
            assumed: vec![Assumed {
                premise: open,
                title,
                status: PremiseStatus::Undecided,
            }],
        };
        assert_eq!(begun.scope, scope);
    }
}
