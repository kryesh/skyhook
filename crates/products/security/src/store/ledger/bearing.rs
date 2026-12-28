//! What each phase's work on a node reads: the events that move it, whose latest is the basis
//! and whose later ones are notices. Each relation is spelled with the node in every arm,
//! because SQLite pushes no correlated term into a compound view: read for each subject of a
//! listing, a view would scan its tables whole for each.
//!
//! A basis is kept, not derived by its readers: `subject_basis` holds, for each subject of each
//! phase, the latest event of its bearing, but the environments a sweep, a settle or a test
//! rests on, which a reader takes beside it: one of those moves every subject there is. An
//! event that is in a bearing is its latest, since events are recorded in order, so the
//! row takes it ([`take`]); where an event may change which nodes a bearing reads, the latest
//! can be an older event, and the row is derived again from the bearing itself ([`derive`]).

use std::collections::BTreeMap;
use std::sync::LazyLock;

use skyhook::db::{Cells, Db, enum_column, optional_enum_column, params};

use crate::store::ledger::facts::sites;
use crate::store::ledger::standing::{edited, owns, work};

use crate::store::*;

/// How an event of `kind` naming a node with `effect` bears on `phase`'s work on that node, if
/// it does, by the arms of the phase's bearing that read only the event's own effects: the
/// rows of `bearing_rule` ([`rules`]). Work rests on its subject's standing and changed effects: a check on its
/// state's accesses, edits and merges, a report on its root's own standing changes, which a
/// candidate taking or losing it as its root makes. A test rests on the assessment and its
/// candidate's test records, which name it alone and bear on nothing else, and is edited by what
/// it demonstrates changing: a verdict of another value, or the candidate's chain or actions,
/// which evidence moves only on a premise of its chain, carried as standing; evidence on the
/// candidate, its flaws or its paths changes neither. The proposals disputing a settle's,
/// chain's or review's result give its work fresh tries. An inventory look rests on its
/// component's creation, statuses and merges alone: an edit bears on it only through the files
/// and interfaces it gives the component, never by its title or body.
fn role(phase: Phase, kind: EventKind, effect: EventEffect) -> Option<BearingRole> {
    use {BearingRole as R, EventEffect as E, EventKind as K, Phase as P};
    match (phase, kind, effect) {
        (P::Inventory, K::Created | K::Status | K::Merged, E::Standing | E::Changed) => {
            Some(R::Rests)
        }
        (P::Inventory, _, _) => None,
        (P::Test, K::Tested, _) => Some(R::Rests),
        (_, K::Tested, _) => None,
        (P::Settle | P::Chain, K::Status, E::Disputes)
        | (P::Review, K::Assessed | K::Verdict, E::Disputes) => Some(R::Disputes),
        (_, _, E::Disputes) => None,
        (P::Test, K::Assessed, E::Standing) => Some(R::Rests),
        (P::Test, K::Evidence, E::Changed) => None,
        (P::Test, _, E::Standing | E::Changed) => Some(R::Edits),
        // A chain also rests on the chain edits it joins or leaves.
        (P::Chain, K::Edited, E::Concerns) => Some(R::Rests),
        (_, K::Edited | K::Merged, E::Changed) => Some(R::Edits),
        (_, _, E::Standing | E::Changed) => Some(R::Rests),
        (_, _, E::Concerns) => None,
    }
}

/// Every bearing [`role`] gives, as the names `bearing_rule` holds: phase, kind, effect, role.
pub(in crate::store) fn rules() -> impl Iterator<Item = [&'static str; 4]> {
    Phase::ALL.into_iter().flat_map(|phase| {
        EventKind::ALL.into_iter().flat_map(move |kind| {
            EventEffect::ALL.into_iter().filter_map(move |effect| {
                let role = role(phase, kind, effect)?;
                Some([
                    phase.as_str(),
                    kind.as_str(),
                    effect.as_str(),
                    role.as_str(),
                ])
            })
        })
    })
}

/// One relation a phase's bearing reads beside the events naming its subject by their own
/// effects ([`role`]): one a later event may change.
pub(in crate::store) enum Arm {
    /// The events naming, with one of `effects` and of `kinds` where given, a node `relation`
    /// maps the subject to. The relation selects `subject` and `node` and stays a simple SELECT,
    /// so that SQLite uses its index from either end: from the subject for history, each effect
    /// read down its own index range, and from the node a new event names ([`HITS`]). Test
    /// records never bear through one: it reads a node's effects down an index holding none.
    Each {
        effects: &'static [&'static str],
        kinds: &'static str,
        relation: &'static str,
    },
    /// The test records of each member `relation` gives.
    Tests(&'static str),
    /// The environments for no candidate serving an interface the component owns ([`SERVED`]).
    Served,
    /// The events that gave the component each file and interface it owns.
    Owned,
    /// Environments beside the kept row: the text joins them as `ev` and ends in its `WHERE`.
    Environments(String),
    /// The environments for no candidate, beside the kept row, that may show what one of the
    /// locations the statement selects does: a binary, which may run in any, or an interface
    /// one serves. One recorded within scheduled work, such as an agent's own copy of another,
    /// is for that work alone, so the work a phase owns records none.
    Shows(String),
}

/// Each component with each environment for no candidate serving one of its interfaces.
const SERVED: &str = "SELECT vi.component AS subject,ev.event FROM component_interface vi JOIN \
     environment_interface ei ON ei.interface=vi.interface JOIN environment ev ON \
     ev.id=ei.environment AND ev.candidate IS NULL";

/// What `phase`'s work on node `n` rests on beside the events naming `n`. The row of
/// `subject_basis` keeps the latest of all but [`Arm::Environments`] and [`Arm::Shows`]: one
/// environment would move the row of every subject there is, so readers take those beside it.
pub(in crate::store) fn arms(phase: Phase, n: &str) -> Vec<Arm> {
    use Arm::*;
    const GROUP: &str = "SELECT r.root AS subject,r.candidate AS node FROM candidate_root r \
         JOIN node rn ON rn.id=r.candidate WHERE rn.merged_into IS NULL";
    // One decided failing, or contradicting evidence on one. Only a status sets a decision.
    const FAILING: &str = "(en.kind='evidence' OR (en.kind='status' AND EXISTS (SELECT 1 FROM \
         premise_decision ef WHERE ef.event=en.event AND ef.premise=en.node AND \
         ef.status='fails')))";
    match phase {
        // A served interface owes its enumeration. Few components own what one environment
        // serves, so the kept row takes these as it takes the rest.
        Phase::Inventory => vec![Served, Owned],
        // A new environment gives an unfinished sweep fresh tries, and one of code alone none.
        Phase::Sweep => vec![Shows(sites(n))],
        // The premises its clearing relies on, each with the premises merged into it, whose
        // evidence it carries: one failing owes the check again; one decided holding, or a
        // merge itself, does not.
        Phase::Check => vec![
            Each {
                effects: &["changed"],
                kinds: FAILING,
                relation: "SELECT state AS subject,premise AS node FROM state_premise",
            },
            Each {
                effects: &["changed"],
                kinds: FAILING,
                relation: "SELECT sp.state AS subject,pm.id AS node FROM state_premise sp JOIN \
                           node pm ON pm.merged_into=sp.premise",
            },
        ],
        // The decisions and disputes of the premises it rests on, and what may show its own
        // location: a new environment gives a premise left undecided there fresh tries.
        Phase::Settle => vec![
            Each {
                effects: &["changed"],
                kinds: "en.kind IN ('status','evidence')",
                relation: "SELECT premise AS subject,rests_on AS node FROM premise_basis",
            },
            Shows(format!("SELECT location FROM premise WHERE node={n}")),
        ],
        // The verdicts of the candidates holding its flaw, a disproval or a leave releasing it
        // with fresh tries, a premise of their chains failing, which may exclude them, and the
        // accesses recorded or removed of the states it leaves wrong.
        Phase::Chain => vec![
            Each {
                effects: &["standing"],
                kinds: "(en.kind='verdict' OR (en.kind='status' AND EXISTS (SELECT 1 FROM \
                        premise_decision ef WHERE ef.event=en.event AND ef.status='fails')))",
                relation: "SELECT flaw AS subject,candidate AS node FROM candidate_flaw",
            },
            Each {
                effects: &["standing"],
                kinds: "en.kind IN ('linked','unlinked')",
                relation: "SELECT flaw AS subject,state AS node FROM flaw_state",
            },
        ],
        // What its candidate's chain and actions claim, whose links name the candidate. An
        // access of a state they touch changes neither: a flaw owes its chain a new reader of
        // the state it leaves wrong.
        Phase::Review => vec![],
        // The environments for its candidate, which a merge into it moves to it, or for none.
        Phase::Test => vec![
            Environments(format!("environment ev WHERE ev.candidate={n}")),
            Environments("environment ev WHERE ev.candidate IS NULL".into()),
        ],
        // Every current member's standing changes, a settled test's included.
        Phase::Report => vec![
            Each {
                effects: &["standing", "changed"],
                kinds: "",
                relation: GROUP,
            },
            Tests(GROUP),
        ],
    }
}

impl Arm {
    fn kept(&self) -> bool {
        !matches!(self, Arm::Environments(_) | Arm::Shows(_))
    }
}

/// An event naming a node counts for an [`Arm::Each`].
fn counts(effects: &[&str], kinds: &str) -> String {
    let effect = match effects {
        [effect] => format!("en.effect='{effect}'"),
        _ => format!("en.effect IN ('{}')", effects.join("','")),
    };
    match kinds {
        "" => effect,
        _ => format!("{effect} AND {kinds}"),
    }
}

/// Every environment for no candidate, as `ev`, recorded outside scheduled work.
const GENERAL: &str = "environment ev WHERE ev.candidate IS NULL AND NOT EXISTS (SELECT 1 FROM \
     event_task et WHERE et.event=ev.event)";

/// A binary is among the locations `locations` selects.
fn binary(locations: &str) -> String {
    format!(
        "EXISTS (SELECT 1 FROM ({locations}) es CROSS JOIN location el ON el.id=es.location AND \
         el.kind='binary')"
    )
}

/// The environments of [`GENERAL`] serving an interface among the locations `locations` selects.
fn serving(locations: &str) -> String {
    format!(
        "({locations}) es CROSS JOIN interface_location ei ON ei.location=es.location CROSS JOIN \
         environment_interface ee ON ee.interface=ei.interface CROSS JOIN environment ev ON \
         ev.id=ee.environment AND ev.candidate IS NULL WHERE NOT EXISTS (SELECT 1 FROM \
         event_task et WHERE et.event=ev.event)"
    )
}

/// The events naming node `n` that bear on `phase`'s work by their own effects, with their
/// rule `br`, from the table on: but those recorded within a task of `phase` on it, by its
/// agent or one beneath it. A phase's own work never moves what it rests on.
pub(in crate::store) fn stored(phase: Phase, n: &str) -> String {
    format!(
        "event_node eb CROSS JOIN bearing_rule br ON br.phase='{phase}' AND br.kind=eb.kind AND \
         br.effect=eb.effect WHERE eb.node={n} AND NOT {}",
        owns(phase, "eb.event", n)
    )
}

/// Every event `arm` of `phase`'s bearing on node `n` reads, as statements selecting it: what
/// notices read.
fn every(phase: Phase, n: &str, arm: &Arm) -> Vec<String> {
    let unowned = |event: &str| format!("NOT {}", owns(phase, event, n));
    match arm {
        Arm::Each {
            effects,
            kinds,
            relation,
        } => Vec::from_iter(effects.iter().map(|effect| {
            format!(
                "SELECT en.event FROM (SELECT node FROM ({relation}) WHERE subject={n}) m JOIN \
                 event_node en ON en.node=m.node WHERE en.kind!='tested' AND {} AND {}",
                counts(&[effect], kinds),
                unowned("en.event")
            )
        })),
        Arm::Tests(relation) => vec![format!(
            "SELECT t.event FROM (SELECT node FROM ({relation}) WHERE subject={n}) m JOIN test t \
             ON t.candidate=m.node WHERE {}",
            unowned("t.event")
        )],
        Arm::Served => vec![format!(
            "SELECT sv.event FROM ({SERVED}) sv WHERE sv.subject={n} AND {}",
            unowned("sv.event")
        )],
        Arm::Owned => vec![format!(
            "SELECT bo.event FROM (SELECT bf.event FROM component_file bf WHERE bf.component={n} \
             UNION ALL SELECT bi.event FROM component_interface bi WHERE bi.component={n}) bo \
             WHERE {}",
            unowned("bo.event")
        )],
        Arm::Environments(from) => {
            vec![format!(
                "SELECT ev.event FROM {from} AND {}",
                unowned("ev.event")
            )]
        }
        // Every environment only once a binary is among the locations: the test is made before
        // the environments are read, not of each.
        Arm::Shows(locations) => vec![
            format!(
                "SELECT ev.event FROM (SELECT 1 WHERE {}) rb CROSS JOIN {GENERAL}",
                binary(locations)
            ),
            format!("SELECT ev.event FROM {}", serving(locations)),
        ],
    }
}

/// The latest event `arm` of `phase`'s bearing on node `n` reads, as statements selecting it:
/// each read newest first down its index, stopping at its first event that counts.
fn last(phase: Phase, n: &str, arm: &Arm) -> Vec<String> {
    let unowned = |event: &str| format!("NOT {}", owns(phase, event, n));
    match arm {
        Arm::Each {
            effects,
            kinds,
            relation,
        } => Vec::from_iter(effects.iter().map(|effect| {
            format!(
                "SELECT max((SELECT en.event FROM event_node en WHERE en.node=m.node AND \
                 en.kind!='tested' AND {} AND {} ORDER BY en.event DESC LIMIT 1)) FROM (SELECT \
                 node FROM ({relation}) WHERE subject={n}) m",
                counts(&[effect], kinds),
                unowned("en.event")
            )
        })),
        // A test's id orders it as its event does.
        Arm::Tests(relation) => vec![format!(
            "SELECT max((SELECT t.event FROM test t WHERE t.candidate=m.node AND {} ORDER BY \
             t.id DESC LIMIT 1)) FROM (SELECT node FROM ({relation}) WHERE subject={n}) m",
            unowned("t.event")
        )],
        Arm::Served => vec![format!(
            "SELECT sv.event FROM ({SERVED}) sv WHERE sv.subject={n} AND {} ORDER BY sv.event \
             DESC LIMIT 1",
            unowned("sv.event")
        )],
        Arm::Owned => vec![format!(
            "SELECT max(bo.event) FROM (SELECT (SELECT bf.event FROM component_file bf WHERE \
             bf.component={n} AND {} ORDER BY bf.event DESC LIMIT 1) AS event UNION ALL SELECT \
             (SELECT bi.event FROM component_interface bi WHERE bi.component={n} AND {} ORDER BY \
             bi.event DESC LIMIT 1)) bo",
            unowned("bf.event"),
            unowned("bi.event")
        )],
        Arm::Environments(from) => vec![format!(
            "SELECT ev.event FROM {from} AND {} ORDER BY ev.event DESC LIMIT 1",
            unowned("ev.event")
        )],
        // The newest environment of all is the same whatever the locations: one read a statement.
        Arm::Shows(locations) => vec![
            format!(
                "SELECT CASE WHEN {} THEN (SELECT ev.event FROM {GENERAL} ORDER BY ev.event DESC \
                 LIMIT 1) END",
                binary(locations)
            ),
            format!("SELECT max(ev.event) FROM {}", serving(locations)),
        ],
    }
}

/// The greatest event of those `first` and each of `more` select, an expression.
fn greatest(first: &str, more: impl Iterator<Item = String>) -> String {
    let more = String::from_iter(more.map(|sql| format!(" UNION ALL SELECT ({sql})")));
    match more.as_str() {
        "" => format!("({first})"),
        _ => format!("(SELECT max(event) FROM (SELECT ({first}) AS event{more}))"),
    }
}

/// The events of `phase`'s bearing on node `n`, as a statement selecting each: its notices.
pub(in crate::store) fn stream(phase: Phase, n: &str) -> String {
    let arms = arms(phase, n);
    let arms = arms.iter().flat_map(|arm| every(phase, n, arm));
    format!(
        "SELECT ob.event FROM (SELECT eb.event FROM {}{}) ob",
        stored(phase, n),
        String::from_iter(arms.map(|sql| format!(" UNION ALL {sql}")))
    )
}

/// The latest of the environments `arms` read for `phase`'s work on node `n`, none while they
/// read none: what a reader takes beside the kept row.
pub(in crate::store) fn beside(phase: Phase, n: &str, arms: &[Arm]) -> String {
    let beside = arms.iter().filter(|arm| !arm.kept());
    greatest("SELECT NULL", beside.flat_map(|arm| last(phase, n, arm)))
}

/// The latest decision or dispute of a premise that premise `p` rests on, but those recorded
/// within its own settle, a statement: what the one arm its settle's row keeps reads.
pub(in crate::store) fn undermined(p: &str) -> String {
    let arms = arms(Phase::Settle, p);
    let kept = arms.iter().filter(|arm| arm.kept());
    String::from_iter(kept.flat_map(|arm| last(Phase::Settle, p, arm)))
}

/// Column `column` of the row `subject_basis` keeps of `phase`'s work on node `n`, a statement:
/// its `latest` event, the latest it `rested` on, or its latest counted edit, `edited`.
pub(in crate::store) fn kept(column: &str, phase: Phase, n: &str) -> String {
    format!("SELECT sb.{column} FROM subject_basis sb WHERE sb.node={n} AND sb.phase='{phase}'")
}

/// The basis of `phase`'s work on node `n`: the latest event of its bearing, or the node's
/// latest event while its bearing holds none, so that work owed always rests on one. The latest
/// is the kept row's, so this is the basis only of a phase whose bearing is kept whole: of a
/// sweep, a settle and a test `Graph::basis_of` reads it with what their environments show.
pub(in crate::store) fn basis(phase: Phase, n: &str) -> String {
    assert!(
        arms(phase, n).iter().all(Arm::kept),
        "{phase} rests on more than its kept row"
    );
    format!(
        "coalesce(({}),(SELECT max(event) FROM event_node WHERE node={n}))",
        kept("latest", phase, n)
    )
}

/// What a standing result of `phase` on node `n` is current against: its [`basis`] but for the
/// disputes, which give its work fresh tries and move nothing it stands on.
pub(in crate::store) fn rested(phase: Phase, n: &str) -> String {
    format!(
        "coalesce(({}),(SELECT max(event) FROM event_node WHERE node={n}))",
        kept("rested", phase, n)
    )
}

/// The merge retiring node `n` into another, none while it is live: the first merge retargeting
/// it, as later ones only repoint it.
pub(in crate::store) fn retirement(n: &str) -> String {
    format!("(SELECT min(rm.event) FROM node_merge rm WHERE rm.node={n})")
}

/// Root `r`'s reportable members are those event `event` of its report work recorded
/// ([`record_scenarios`]).
pub(in crate::store) fn reported_as(event: &str, r: &str) -> String {
    format!(
        "(SELECT count(*)=total(x.candidate IN (SELECT candidate FROM report_scenario WHERE \
         event={event} AND root={r})) AND count(*)=(SELECT count(*) FROM report_scenario WHERE \
         event={event} AND root={r}) FROM finding_scenario x WHERE x.root={r})"
    )
}

/// Record root `root`'s reportable members as event `event` of its report work leaves them.
pub(in crate::store) fn record_scenarios(
    db: &Db,
    event: EventId,
    root: impl Into<NodeId>,
) -> Result<()> {
    let root = root.into();
    db.execute(
        "INSERT INTO report_scenario(event,root,candidate) SELECT ?1,root,candidate FROM \
         finding_scenario WHERE root=?2",
        params![event, root],
    )?;
    Ok(())
}

/// Per phase whose bearing is kept whole, the statement reading the basis of its work on each
/// node bound as `?1`. A sweep, a settle and a test also rest on environments, which one event
/// would otherwise move for every subject there is: their basis is the latest of the kept row
/// and of what those show (`Graph::basis_of`).
pub(in crate::store) static BASES: LazyLock<ByPhase<Option<String>>> = LazyLock::new(|| {
    ByPhase::of(|phase| {
        let whole = arms(phase, "j.value").iter().all(Arm::kept);
        whole.then(|| {
            format!(
                "SELECT j.value,{} FROM json_each(?1) j",
                basis(phase, "j.value")
            )
        })
    })
});

/// Read the nodes an event names once, both for the fold and for the subjects that take the
/// event: those it names whose rule gives it a role, and those an arm leads to from a node it
/// names, the relation walked from the node's end.
static HITS: LazyLock<String> = LazyLock::new(|| {
    let (mut each, mut served) = (String::new(), String::new());
    for phase in Phase::ALL {
        for arm in arms(phase, "s.id") {
            match arm {
                Arm::Each {
                    effects,
                    kinds,
                    relation,
                } => {
                    each += &format!(
                        " UNION ALL SELECT '{phase}',s.id,'rests' FROM named en CROSS JOIN node s \
                         ON s.id IN (SELECT m.subject FROM ({relation}) m WHERE m.node=en.node) \
                         WHERE {}",
                        counts(effects, kinds)
                    );
                }
                Arm::Served => {
                    served += &format!(
                        " UNION ALL SELECT '{phase}',sv.subject,'rests' FROM ({SERVED}) sv WHERE \
                         sv.event=?1"
                    );
                }
                // A test names its candidate with a standing effect, which the members' own arm
                // takes; the fold derives a component's row again where an event gives it
                // something; and no row keeps the environments beside it.
                Arm::Tests(_) | Arm::Owned | Arm::Environments(_) | Arm::Shows(_) => {}
            }
        }
    }
    format!(
        "WITH named AS MATERIALIZED (SELECT en.event,en.node,en.kind,en.effect,n.kind AS \
         node_kind FROM event_node en CROSS JOIN node n ON n.id=en.node WHERE en.event=?1) SELECT \
         node,node_kind,effect,NULL AS phase,NULL AS role FROM named UNION ALL SELECT DISTINCT \
         h.node,NULL,NULL,h.phase,h.role FROM (SELECT p.name AS phase,en.node,br.role FROM named \
         en CROSS JOIN task_phase p ON p.subject=en.node_kind CROSS JOIN bearing_rule br ON \
         br.phase=p.name AND br.kind=en.kind AND br.effect=en.effect{each}{served}) h WHERE NOT \
         EXISTS (SELECT 1 {})",
        work("h.phase", "?1", "h.node")
    )
});

/// Visit the nodes the event names and take it as the latest for each subject whose bearing
/// includes it. A dispute alone gives fresh tries but leaves the rested event unchanged.
/// A subject that also reads another named node rests on the event even if its own role is
/// only a dispute.
pub(super) fn take(
    db: &Db,
    event: EventId,
    mut named: impl FnMut(NodeId, NodeKind, EventEffect),
) -> Result<BTreeMap<Phase, BTreeMap<NodeId, BearingRole>>> {
    let mut roles = BTreeMap::<_, BTreeMap<_, _>>::new();
    db.scan(HITS.as_str(), params![event], |row| -> Result<_> {
        let node = NodeId(row.get(0)?);
        if let Some(phase) = optional_enum_column(row, 3)? {
            let role = enum_column(row, 4)?;
            let subjects = roles.entry(phase).or_default();
            let held = subjects.entry(node).or_insert(role);
            if *held == BearingRole::Disputes || role == BearingRole::Edits {
                *held = role;
            }
        } else {
            named(node, enum_column(row, 1)?, enum_column(row, 2)?);
        }
        Ok(std::ops::ControlFlow::Continue(()))
    })?;
    if !roles.is_empty() {
        let batch = serde_json::to_string(&roles).map_err(|error| corrupt(error.to_string()))?;
        db.execute(
            "INSERT INTO subject_basis(node,phase,kind,latest,rested) SELECT r.key,p.name,p.subject,\
             ?1,CASE WHEN r.value!='disputes' THEN ?1 END FROM json_each(?2) f CROSS JOIN \
             task_phase p ON p.name=f.key CROSS JOIN json_each(f.value) r WHERE true ON \
             CONFLICT(node,phase) DO UPDATE SET latest=excluded.latest,\
             rested=coalesce(excluded.rested,subject_basis.rested)",
            params![event, batch],
        )?;
    }
    Ok(roles)
}

/// Per phase, of each node bound as `?1` that is a subject of it: the latest event its work
/// rested on, the latest non-dispute naming it and the latest of each kept arm, and the latest
/// event that can give it fresh tries beyond that. Only a proposal on the subject itself can,
/// or a begin of a report's task that offered other reportable members than its group has now,
/// however the members changed, a restated result included: the newest direct event, disputes
/// included, is read rather than history searched for a dispute.
static DERIVED: LazyLock<ByPhase<String>> = LazyLock::new(|| {
    ByPhase::of(|phase| {
        let stored = stored(phase, "n.id");
        let arms = arms(phase, "n.id");
        let kept = arms.iter().filter(|arm| arm.kept());
        let rested = greatest(
            &format!(
                "SELECT eb.event FROM {stored} AND br.role!='disputes' ORDER BY eb.event DESC \
                 LIMIT 1"
            ),
            kept.flat_map(|arm| last(phase, "n.id", arm)),
        );
        let tries = match phase {
            Phase::Report => format!(
                "(SELECT max(ot.began) FROM task_node otn JOIN task ot ON ot.id=otn.task WHERE \
                 otn.phase='report' AND otn.node=n.id AND NOT {})",
                reported_as("ot.began", "n.id")
            ),
            _ => format!("(SELECT eb.event FROM {stored} ORDER BY eb.event DESC LIMIT 1)"),
        };
        format!(
            "SELECT n.id,{rested},{tries} FROM json_each(?1) j CROSS JOIN node n ON n.id=j.value \
             JOIN task_phase p ON p.name='{phase}' AND p.subject=n.kind"
        )
    })
});

/// Derive the basis of `phase`'s work on each of `nodes` again and keep it: those whose kept
/// basis changed.
pub(in crate::store) fn derive(db: &Db, phase: Phase, nodes: &[NodeId]) -> Result<Vec<NodeId>> {
    if nodes.is_empty() {
        return Ok(Vec::new());
    }
    let derived = db.query(DERIVED[phase].as_str(), params![json_list(nodes)?], |row| {
        let (node, rested, tries): (NodeId, Option<EventId>, _) = Cells::of(row).read()?;
        Ok((node, rested.max(tries), rested))
    })?;
    let derived = json_list(&derived)?;
    let mut changed: Vec<NodeId> = db.select(
        "INSERT INTO subject_basis(node,phase,kind,latest,rested) SELECT \
         j.value->>0,p.name,p.subject,j.value->>1,j.value->>2 FROM json_each(?2) j JOIN \
         task_phase p ON p.name=?1 WHERE j.value->>1 IS NOT NULL ON CONFLICT(node,phase) DO \
         UPDATE SET latest=excluded.latest,rested=excluded.rested WHERE \
         subject_basis.latest!=excluded.latest OR subject_basis.rested IS NOT excluded.rested \
         RETURNING node",
        params![phase, derived.clone()],
    )?;
    // A bearing holding no event has no row: its reader falls back on the node's latest event.
    changed.extend(db.select::<NodeId>(
        "DELETE FROM subject_basis WHERE phase=?1 AND node IN (SELECT j.value->>0 FROM \
         json_each(?2) j WHERE j.value->>1 IS NULL) RETURNING node",
        params![phase, derived],
    )?);
    Ok(changed)
}

/// Per phase whose standing reads one, the statement keeping the latest counted edit of each
/// node bound as `?1` beside its basis, where its events give another.
static EDITS: LazyLock<ByPhase<Option<String>>> = LazyLock::new(|| {
    ByPhase::of(|phase| {
        let read = matches!(
            phase,
            Phase::Settle | Phase::Chain | Phase::Review | Phase::Test
        );
        read.then(|| {
            format!(
                "UPDATE subject_basis SET edited=d.edited FROM (SELECT j.value AS node,{} AS \
                 edited FROM json_each(?1) j) d WHERE subject_basis.node=d.node AND \
                 subject_basis.phase='{phase}' AND subject_basis.edited IS NOT d.edited",
                edited(phase, "j.value")
            )
        })
    })
});

/// Keep the latest counted edit where a standing reads one. Each subject already has a
/// basis on its node, which an edit moves.
pub(super) fn keep_edits(db: &Db, phase: Phase, nodes: &[NodeId]) -> Result<()> {
    if let (Some(sql), false) = (EDITS[phase].as_deref(), nodes.is_empty()) {
        db.execute(sql, params![json_list(nodes)?])?;
    }
    Ok(())
}
