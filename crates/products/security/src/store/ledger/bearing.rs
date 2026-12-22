//! What each phase's work on a node reads: the events that move it, whose latest is the basis
//! and whose later ones are notices. Each relation is spelled with the node in every arm,
//! because SQLite pushes no correlated term into a compound view: read for each subject of a
//! listing, a view would scan its tables whole for each.
//!
//! A basis is kept, not derived by its readers: `subject_basis` holds, for each subject of each
//! phase, the latest event of its bearing but the environments', which a reader takes beside
//! it. An event that is in a bearing is its latest, since events are recorded in order, so the
//! row takes it ([`take`]); where an event may change which nodes a bearing reads, the latest
//! can be an older event, and the row is derived again from the bearing itself ([`derive`]).

use std::collections::BTreeMap;

use skyhook::db::{Db, enum_column, optional_enum_column, params};

use crate::store::ledger::standing::owns;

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

/// The events of `$phase`'s bearing on node `$n`, but those recorded within a task of
/// `$phase` on it, by its agent or one beneath it: a phase's own work never moves what it rests
/// on. The arms reading only an event's own effects read the nodes it names by
/// their rule (`bearing_rule`, [`role`]); the arms reading relations a later event may change
/// are read here. An `each` relation maps a `subject` to a `node` it reads. Bind the
/// subject for history and rebuilds, or the node for a new event ([`HITS`]). Keep each
/// relation a simple SELECT so SQLite can use the index at either end. `tests` reads the
/// test records of each member, `environment` the environments recorded, and `owned`
/// the events that gave a component each file and interface it owns. Test
/// records bear on their candidate through `tests` alone, never `each`, which reads a node's
/// effects down an index holding none of them. Notices read the arms whole as this stream; the
/// [`basis`] reads each newest first down its index and stops at its first event that counts,
/// past none older.
macro_rules! bearing {
    // An inventory look also rests on the files and interfaces given to its component, and on
    // the environments for any candidate serving one of its interfaces: a served interface owes
    // its enumeration.
    (@arms "inventory", $n:expr, $then:ident) => {
        $crate::store::ledger::bearing::bearing!(@$then "inventory", $n,
            environment concat!(
                "ev.candidate IS NULL AND EXISTS (SELECT 1 FROM environment_interface ei JOIN \
                 component_interface vi ON vi.interface=ei.interface WHERE ei.environment=ev.id \
                 AND vi.component=",
                $n,
                ")"
            ); owned)
    };
    (@arms "sweep", $n:expr, $then:ident) => {
        $crate::store::ledger::bearing::bearing!(@$then "sweep", $n)
    };
    // A probe also rests on the environments for any candidate serving an interface its reads of
    // recorded caller-supplied states sit on, or any such one when they sit on none, but not one recorded
    // within a probe: a new one gives an unfinished probe fresh tries.
    (@arms "probe", $n:expr, $then:ident) => {
        $crate::store::ledger::bearing::bearing!(@$then "probe", $n,
            environment concat!(
                "ev.candidate IS NULL AND NOT ",
                $crate::store::ledger::standing::work!(any "'probe'", "ev.event"),
                " AND coalesce((SELECT max(EXISTS (SELECT 1 FROM environment_interface ei WHERE ei.environment=ev.id AND \
                 ei.interface=pi.interface)) FROM ",
                $crate::store::ledger::facts::driven_reads!("ps", $n),
                " JOIN interface_location pi ON pi.location=ps.location),1)"
            ))
    };
    // A check also rests on the premises its clearing relies on, each with the premises merged
    // into it, whose evidence it carries: one decided failing, or contradicting evidence on one,
    // owes it again; one decided holding, or a merge itself, does not. Only a status sets a
    // decision, so no other event is looked up for one.
    (@arms "check", $n:expr, $then:ident) => {
        $crate::store::ledger::bearing::bearing!(@$then "check", $n;
            each $crate::store::ledger::bearing::bearing!(@failing),
                "SELECT state AS subject,premise AS node FROM state_premise";
            each $crate::store::ledger::bearing::bearing!(@failing),
                "SELECT sp.state AS subject,pm.id AS node FROM state_premise sp JOIN node pm ON \
                 pm.merged_into=sp.premise")
    };
    (@failing) => {
        "en.effect='changed' AND (en.kind='evidence' OR (en.kind='status' AND EXISTS (SELECT 1 \
         FROM premise_decision ef WHERE ef.event=en.event AND ef.premise=en.node AND \
         ef.status='fails')))"
    };
    // A settle also rests on the decisions and disputes of the premises it rests on.
    (@arms "settle", $n:expr, $then:ident) => {
        $crate::store::ledger::bearing::bearing!(@$then "settle", $n;
            each "en.effect='changed' AND en.kind IN ('status','evidence')",
                "SELECT premise AS subject,rests_on AS node FROM premise_basis")
    };
    // A chain also rests on the verdicts of the candidates holding its flaw, a disproval or a
    // leave releasing it with fresh tries, and on the accesses recorded or removed of the states
    // it leaves wrong.
    (@arms "chain", $n:expr, $then:ident) => {
        $crate::store::ledger::bearing::bearing!(@$then "chain", $n;
            each "en.effect='standing' AND en.kind='verdict'",
                "SELECT flaw AS subject,candidate AS node FROM candidate_flaw";
            each $crate::store::ledger::bearing::bearing!(@accesses),
                "SELECT flaw AS subject,state AS node FROM flaw_state")
    };
    // A review also rests on the accesses recorded or removed of the states its flaws touch:
    // those they leave wrong, and those its paths read where one sits, in its function, or at its
    // location when it names none. An access of any other state on its paths does not bear on it.
    (@arms "review", $n:expr, $then:ident) => {
        $crate::store::ledger::bearing::bearing!(@$then "review", $n;
            each $crate::store::ledger::bearing::bearing!(@accesses),
                "SELECT rf.candidate AS subject,fs.state AS node FROM candidate_flaw rf JOIN \
                 flaw_state fs ON fs.flaw=rf.flaw",
                "SELECT rf.candidate AS subject,ps.state AS node FROM candidate_flaw rf JOIN \
                 flaw rl ON rl.node=rf.flaw JOIN candidate_action ra ON ra.candidate=rf.candidate \
                 JOIN path_state ps ON ps.path=ra.path AND ps.access='read' LEFT JOIN \
                 code_location fc ON fc.location=rl.location LEFT JOIN code_location pc ON \
                 pc.location=ps.location WHERE ps.location=rl.location OR \
                 (pc.file=fc.file AND pc.function=fc.function)")
    };
    (@accesses) => {
        "en.effect='standing' AND en.kind IN ('linked','unlinked')"
    };
    // A test also rests on the environments for its candidate, which a merge into it moves to
    // it, or for any.
    (@arms "test", $n:expr, $then:ident) => {
        $crate::store::ledger::bearing::bearing!(@$then "test", $n,
            environment concat!("ev.candidate=", $n),
            environment "ev.candidate IS NULL")
    };
    // A report also rests on every current member's standing changes, a settled test's
    // included. The begins of its tasks offered other reportable members than its group has now
    // give it fresh tries, as disputes do, however the members changed, a restated result
    // included; they are no notices.
    (@arms "report", $n:expr, $then:ident) => {
        $crate::store::ledger::bearing::bearing!(@$then "report", $n;
            each "en.effect='standing'", $crate::store::ledger::bearing::bearing!(@group);
            each "en.effect='changed'", $crate::store::ledger::bearing::bearing!(@group);
            tests $crate::store::ledger::bearing::bearing!(@group))
    };
    (@group) => {
        "SELECT r.root AS subject,r.candidate AS node FROM candidate_root r JOIN node rn ON \
         rn.id=r.candidate WHERE rn.merged_into IS NULL"
    };
    (@members $n:expr, $first:expr $(, $more:expr)*) => {
        concat!(
            "SELECT node FROM (", $first, ") WHERE subject=", $n,
            $(" UNION SELECT node FROM (", $more, ") WHERE subject=", $n,)*
        )
    };
    // Walk each relation in the other direction, starting at the nodes named by the event.
    (@hits $phase:tt, $n:expr $(; each $cond:expr, $($relation:expr),+)+) => {
        concat!($($(
            " UNION ALL SELECT '", $phase, "',s.id,'rests' FROM named en CROSS JOIN node s ON s.id IN \
             (SELECT m.subject FROM (", $relation, ") m WHERE m.node=en.node) WHERE ", $cond,
        )+)+)
    };
    // The events naming the node that bear on the phase's work by their own effects, with
    // their rule `br`, newest first down the node's own events.
    (@stored $phase:tt, $n:expr) => {
        concat!(
            "event_node eb CROSS JOIN bearing_rule br ON br.phase='",
            $phase,
            "' AND br.kind=eb.kind AND br.effect=eb.effect WHERE eb.node=",
            $n,
            " AND NOT ",
            $crate::store::ledger::standing::owns!($phase, "eb.event", $n)
        )
    };
    (@stream $phase:tt, $n:expr $(, environment $env:expr)* $(; $kind:ident $($as:expr),*)*) => {
        concat!(
            "SELECT ob.event FROM (SELECT eb.event FROM ",
            $crate::store::ledger::bearing::bearing!(@stored $phase, $n),
            $(" UNION ALL ", $crate::store::ledger::bearing::bearing!(@arm $phase, $n; $kind $($as),*),)*
            $(" UNION ALL ", $crate::store::ledger::bearing::bearing!(@arm $phase, $n; environment $env),)*
            ") ob"
        )
    };
    (@arm $phase:tt, $n:expr; each $cond:expr, $($members:expr),+) => {
        concat!(
            "SELECT en.event FROM (",
            $crate::store::ledger::bearing::bearing!(@members $n, $($members),+),
            ") m JOIN event_node en ON en.node=m.node WHERE en.kind!='tested' AND ",
            $cond,
            " AND NOT ",
            $crate::store::ledger::standing::owns!($phase, "en.event", $n)
        )
    };
    (@arm $phase:tt, $n:expr; tests $member:expr) => {
        concat!(
            "SELECT t.event FROM (",
            $crate::store::ledger::bearing::bearing!(@members $n, $member),
            ") m JOIN test t ON t.candidate=m.node WHERE NOT ",
            $crate::store::ledger::standing::owns!($phase, "t.event", $n)
        )
    };
    (@arm $phase:tt, $n:expr; environment $cond:expr) => {
        concat!(
            "SELECT ev.event FROM environment ev WHERE ",
            $cond,
            " AND NOT ",
            $crate::store::ledger::standing::owns!($phase, "ev.event", $n)
        )
    };
    (@arm $phase:tt, $n:expr; owned) => {
        concat!(
            "SELECT bo.event FROM (SELECT bf.event FROM component_file bf WHERE bf.component=",
            $n,
            " UNION ALL SELECT bi.event FROM component_interface bi WHERE bi.component=",
            $n,
            ") bo WHERE NOT ",
            $crate::store::ledger::standing::owns!($phase, "bo.event", $n)
        )
    };
    // A standing result is current against the latest non-dispute and every related
    // node's latest event that counts. Environments are read separately, never kept.
    (@rested $phase:tt, $n:expr $(, environment $env:expr)* $(; $kind:ident $($as:expr),*)*) => {
        $crate::store::ledger::bearing::bearing!(@max
            concat!(
                "SELECT eb.event FROM ",
                $crate::store::ledger::bearing::bearing!(@stored $phase, $n),
                " AND br.role!='disputes' ORDER BY eb.event DESC LIMIT 1"
            ),
            $phase, $n $(; $kind $($as),*)*)
    };
    (@read_latest $phase:tt, $n:expr $(, environment $env:expr)* $(; $kind:ident $($as:expr),*)*) => {
        $crate::store::ledger::bearing::bearing!(@max
            $crate::store::ledger::bearing::bearing!(@kept "latest", $phase, $n),
            $phase, $n $(; environment $env)*)
    };
    (@kept $column:literal, $phase:tt, $n:expr) => {
        concat!(
            "SELECT sb.",
            $column,
            " FROM subject_basis sb WHERE sb.node=",
            $n,
            " AND sb.phase='",
            $phase,
            "'"
        )
    };
    (@max $stored:expr, $phase:tt, $n:expr) => {
        concat!("(", $stored, ")")
    };
    (@max $stored:expr, $phase:tt, $n:expr $(; $kinds:ident $($as:expr),*)+) => {
        concat!(
            "(SELECT max(event) FROM (SELECT (",
            $stored,
            ") AS event",
            $(" UNION ALL SELECT (",
                $crate::store::ledger::bearing::bearing!(@last $phase, $n; $kinds $($as),*), ")",)+
            "))"
        )
    };
    (@last $phase:tt, $n:expr; each $cond:expr, $($members:expr),+) => {
        concat!(
            "SELECT max((SELECT en.event FROM event_node en WHERE en.node=m.node AND \
             en.kind!='tested' AND ",
            $cond,
            " AND NOT ",
            $crate::store::ledger::standing::owns!($phase, "en.event", $n),
            " ORDER BY en.event DESC LIMIT 1)) FROM (",
            $crate::store::ledger::bearing::bearing!(@members $n, $($members),+),
            ") m"
        )
    };
    // A test's id orders it as its event does.
    (@last $phase:tt, $n:expr; tests $member:expr) => {
        concat!(
            "SELECT max((SELECT t.event FROM test t WHERE t.candidate=m.node AND NOT ",
            $crate::store::ledger::standing::owns!($phase, "t.event", $n),
            " ORDER BY t.id DESC LIMIT 1)) FROM (",
            $crate::store::ledger::bearing::bearing!(@members $n, $member),
            ") m"
        )
    };
    (@last $phase:tt, $n:expr; environment $cond:expr) => {
        concat!(
            $crate::store::ledger::bearing::bearing!(@arm $phase, $n; environment $cond),
            " ORDER BY ev.event DESC LIMIT 1"
        )
    };
    (@last $phase:tt, $n:expr; owned) => {
        concat!(
            "SELECT max(bo.event) FROM (SELECT (SELECT bf.event FROM component_file bf WHERE \
             bf.component=",
            $n,
            " AND NOT ",
            $crate::store::ledger::standing::owns!($phase, "bf.event", $n),
            " ORDER BY bf.event DESC LIMIT 1) AS event UNION ALL SELECT (SELECT bi.event FROM \
             component_interface bi WHERE bi.component=",
            $n,
            " AND NOT ",
            $crate::store::ledger::standing::owns!($phase, "bi.event", $n),
            " ORDER BY bi.event DESC LIMIT 1)) bo"
        )
    };
    ($phase:tt, $n:expr) => {
        $crate::store::ledger::bearing::bearing!(@arms $phase, $n, stream)
    };
}
pub(in crate::store) use bearing;

/// Root `$r`'s reportable members are those event `$event` of its report work recorded
/// ([`record_scenarios`]).
macro_rules! reported_as {
    ($event:expr, $r:expr) => {
        concat!(
            "(SELECT count(*)=total(x.candidate IN (SELECT candidate FROM report_scenario WHERE \
             event=",
            $event,
            " AND root=",
            $r,
            ")) AND count(*)=(SELECT count(*) FROM report_scenario WHERE event=",
            $event,
            " AND root=",
            $r,
            ") FROM finding_scenario x WHERE x.root=",
            $r,
            ")"
        )
    };
}
pub(in crate::store) use reported_as;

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

/// The basis of `$phase`'s work on node `$n`: the latest event of its bearing, or the node's
/// latest event while its bearing holds none, as an untested candidate's test, so that work
/// owed always rests on one. `rested` leaves out its `disputes`: what a standing result is
/// current against, which no inventory, probe or test has. The kept row holds the latest but
/// for the environments the phase reads, which only those three do.
macro_rules! basis {
    ($phase:tt, $n:expr) => {
        $crate::store::ledger::bearing::basis!(latest $phase, $n)
    };
    ($mode:ident $phase:tt, $n:expr) => {
        concat!(
            "coalesce(",
            $crate::store::ledger::bearing::basis!(@read $mode $phase, $n),
            ",(SELECT max(event) FROM event_node WHERE node=",
            $n,
            "))"
        )
    };
    (@read latest $phase:tt, $n:expr) => {
        $crate::store::ledger::bearing::bearing!(@arms $phase, $n, read_latest)
    };
    (@read rested $phase:tt, $n:expr) => {
        concat!("(", $crate::store::ledger::bearing::bearing!(@kept "rested", $phase, $n), ")")
    };
}
pub(in crate::store) use basis;

/// The merge retiring node `$n` into another, none while it is live: the first merge retargeting
/// it, as later ones only repoint it.
macro_rules! retirement {
    ($n:expr) => {
        concat!(
            "(SELECT min(rm.event) FROM node_merge rm WHERE rm.node=",
            $n,
            ")"
        )
    };
}
pub(in crate::store) use retirement;

/// Per phase, the live node `?1` names with its kind and what the phase's work on it rests on
/// now.
macro_rules! lookup {
    ($phase:tt) => {
        concat!(
            "SELECT s.id,s.kind,",
            basis!($phase, "s.id"),
            " FROM node n JOIN node s ON s.id=coalesce(n.merged_into,n.id) WHERE n.id=?1"
        )
    };
}

/// The statement looking up a subject of `phase` with its basis.
pub(in crate::store) const fn lookup(phase: Phase) -> &'static str {
    crate::store::work::tasks::per_phase!(phase, lookup)
}

/// Read the named nodes once, both for the fold and for the subjects that take the event.
/// Direct roles come from the same rules as the history walk. The other subjects read
/// nodes the event names. For a report we can visit each member just once: a test names
/// its candidate with a standing effect, even though history reads tests separately.
const HITS: &str = concat!(
    "WITH named AS MATERIALIZED (SELECT en.event,en.node,en.kind,en.effect,n.kind AS node_kind \
     FROM event_node en CROSS JOIN node n ON n.id=en.node WHERE en.event=?1) \
     SELECT node,node_kind,effect,NULL AS phase,NULL AS role FROM named UNION ALL \
     SELECT DISTINCT h.node,NULL,NULL,h.phase,h.role FROM (SELECT p.name AS phase,en.node,br.role \
     FROM named en CROSS JOIN task_phase p ON p.subject=en.node_kind CROSS JOIN bearing_rule br \
     ON br.phase=p.name AND br.kind=en.kind AND br.effect=en.effect",
    bearing!(@arms "check", _, hits),
    bearing!(@arms "settle", _, hits),
    bearing!(@arms "chain", _, hits),
    bearing!(@arms "review", _, hits),
    bearing!(@hits "report", _; each "en.effect IN ('standing','changed')", bearing!(@group)),
    ") h WHERE NOT ",
    owns!(@ "h.phase", "?1", "h.node")
);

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
    db.scan(HITS, params![event], |row| -> Result<_> {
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

/// Only a proposal on the subject itself, or a report offered other members, can give
/// work fresh tries beyond `rested`. Read the newest direct event (disputes included)
/// rather than searching history for a dispute. Never walk the related nodes twice.
macro_rules! kept {
    (@extra "report") => {
        concat!(
            "(SELECT max(ot.began) FROM task_node otn JOIN task ot ON ot.id=otn.task WHERE \
             otn.phase='report' AND otn.node=n.id AND NOT ",
            reported_as!("ot.began", "n.id"),
            ")"
        )
    };
    (@extra $phase:tt) => {
        concat!(
            "(SELECT eb.event FROM ",
            bearing!(@stored $phase, "n.id"),
            " ORDER BY eb.event DESC LIMIT 1)"
        )
    };
    ($phase:tt) => {
        concat!(
            "SELECT n.id,",
            bearing!(@arms $phase, "n.id", rested),
            ",",
            kept!(@extra $phase),
            " FROM json_each(?1) j CROSS JOIN node n ON n.id=j.value JOIN task_phase p ON \
             p.name='",
            $phase,
            "' AND p.subject=n.kind"
        )
    };
}

/// Derive the basis of `phase`'s work on each of `nodes` again and keep it: those whose kept
/// basis changed.
pub(in crate::store) fn derive(db: &Db, phase: Phase, nodes: &[NodeId]) -> Result<Vec<NodeId>> {
    if nodes.is_empty() {
        return Ok(Vec::new());
    }
    let sql = crate::store::work::tasks::per_phase!(phase, kept);
    let derived = rows(db, sql, params![json_list(nodes)?], |row| {
        let rested = row.get::<Option<i64>>(1)?;
        let latest = rested.max(row.get::<Option<i64>>(2)?);
        Ok((NodeId(row.get(0)?), latest, rested))
    })?;
    let derived = json_list(&derived)?;
    let node = |row: &libsql::Row| Ok(NodeId(row.get(0)?));
    let mut changed = rows(
        db,
        "INSERT INTO subject_basis(node,phase,kind,latest,rested) SELECT \
         j.value->>0,p.name,p.subject,j.value->>1,j.value->>2 FROM json_each(?2) j JOIN \
         task_phase p ON p.name=?1 WHERE j.value->>1 IS NOT NULL ON CONFLICT(node,phase) DO \
         UPDATE SET latest=excluded.latest,rested=excluded.rested WHERE \
         subject_basis.latest!=excluded.latest OR subject_basis.rested IS NOT excluded.rested \
         RETURNING node",
        params![phase, derived.clone()],
        node,
    )?;
    // A bearing holding no event has no row: its reader falls back on the node's latest event.
    changed.extend(rows(
        db,
        "DELETE FROM subject_basis WHERE phase=?1 AND node IN (SELECT j.value->>0 FROM \
         json_each(?2) j WHERE j.value->>1 IS NULL) RETURNING node",
        params![phase, derived],
        node,
    )?);
    Ok(changed)
}

/// The latest counted edit of each node bound as `?1` that `$phase` keeps a basis on, kept
/// beside it where its events give another.
macro_rules! edits {
    ($phase:tt) => {
        concat!(
            "UPDATE subject_basis SET edited=d.edited FROM (SELECT j.value AS node,",
            $crate::store::ledger::standing::edited!(derived $phase, "j.value"),
            " AS edited FROM json_each(?1) j) d WHERE subject_basis.node=d.node AND \
             subject_basis.phase='",
            $phase,
            "' AND subject_basis.edited IS NOT d.edited"
        )
    };
}

/// Keep the latest counted edit where a standing reads one. Each subject already has a
/// basis on its node, which an edit moves.
pub(super) fn edited(db: &Db, phase: Phase, nodes: &[NodeId]) -> Result<()> {
    if nodes.is_empty() {
        return Ok(());
    }
    let sql = match phase {
        Phase::Settle => edits!("settle"),
        Phase::Chain => edits!("chain"),
        Phase::Review => edits!("review"),
        Phase::Test => edits!("test"),
        _ => return Ok(()),
    };
    db.execute(sql, params![json_list(nodes)?])?;
    Ok(())
}
