//! A result's standing: the work owning it, what it stands on, and the proposals disputing it.

use crate::store::*;

/// The work event `$event` was recorded within on node `$n` in phase `$phase`, an SQL
/// expression, as rows `wks.basis`: the basis each task of the event's work on the node began
/// on. A task on a node merged away by then is on the node it lived on at the event too: the one
/// the latest merge retargeting it before then pointed it at. A merge is within none: it retires
/// one node into another, which work on the survivor rests on whoever made it. `any`: whether the
/// event was within work of `$phase` on any node, which the tasks' own nodes settle alone.
///
/// The `CROSS JOIN`s keep each lookup on its key: sessions hold no planner statistics.
macro_rules! work {
    (@unmerged $event:expr) => {
        concat!(
            "(SELECT wke.kind FROM event wke WHERE wke.id=",
            $event,
            ")!='merged'"
        )
    };
    (any $phase:expr, $event:expr) => {
        concat!(
            "EXISTS (SELECT 1 FROM event_task wkt CROSS JOIN task_node wkn ON wkn.task=wkt.task \
             WHERE wkt.event=",
            $event,
            " AND wkn.phase=",
            $phase,
            " AND ",
            $crate::store::ledger::standing::work!(@unmerged $event),
            ")"
        )
    };
    ($phase:expr, $event:expr, $n:expr) => {
        concat!(
            "FROM (SELECT wkn.basis FROM event_task wkt CROSS JOIN task_node wkn ON \
             wkn.task=wkt.task AND wkn.node=",
            $n,
            " WHERE wkt.event=",
            $event,
            " AND wkn.phase=",
            $phase,
            " UNION ALL SELECT wkn.basis FROM node_merge wkm CROSS JOIN event_task wkt ON \
             wkt.event=",
            $event,
            " CROSS JOIN task_node wkn ON wkn.task=wkt.task AND wkn.node=wkm.node WHERE \
             wkm.survivor=",
            $n,
            " AND wkm.event<",
            $event,
            " AND wkn.phase=",
            $phase,
            " AND wkm.event=(SELECT max(wkr.event) FROM node_merge wkr WHERE wkr.node=wkm.node \
             AND wkr.event<",
            $event,
            ")) wks WHERE ",
            $crate::store::ledger::standing::work!(@unmerged $event)
        )
    };
}
pub(in crate::store) use work;

/// What `$phase`'s result on node `$n`, recorded by event `$event`, stands on: the latest basis
/// of the work of `$phase` on it the result was recorded within ([`work`]). A result recorded
/// outside one stands on nothing, so its phase owes it.
macro_rules! stamp {
    ($phase:tt, $event:expr, $n:expr) => {
        concat!(
            "(SELECT max(wks.basis) ",
            $crate::store::ledger::standing::work!(concat!("'", $phase, "'"), $event, $n),
            ")"
        )
    };
}
pub(in crate::store) use stamp;

/// Event `$event` was recorded within a task of `$phase` on node `$n` ([`work`]). `@` takes the
/// phase as an SQL expression.
macro_rules! owns {
    (@ $phase:expr, $event:expr, $n:expr) => {
        concat!(
            "EXISTS (SELECT 1 ",
            $crate::store::ledger::standing::work!($phase, $event, $n),
            ")"
        )
    };
    ($phase:tt, $event:expr, $n:expr) => {
        $crate::store::ledger::standing::owns!(@ concat!("'", $phase, "'"), $event, $n)
    };
}
pub(in crate::store) use owns;

/// The event of the latest result in `$table` on node `$n` that the work owning it recorded.
macro_rules! owned {
    ($table:literal, $column:literal, $n:expr) => {
        concat!(
            "(SELECT x.event FROM ",
            $table,
            " x WHERE x.",
            $column,
            "=",
            $n,
            " AND x.owned ORDER BY x.event DESC LIMIT 1)"
        )
    };
}
pub(in crate::store) use owned;

/// The event of the latest result in `$table` on node `$n` after its standing one at `$event`
/// whose `$value` differs from the standing `$held`: a proposal recorded outside the work owning
/// it, which that work decides. One that agrees restates the standing, and one repeating an
/// earlier proposal was answered while the first result the work owning it recorded after that
/// one stands on `$phase`'s kept basis: anything moving it since asks it again, as an environment,
/// which reopens nothing decided, does not.
macro_rules! proposed {
    ($table:literal, $column:literal, $n:expr, $event:expr, $value:literal, $held:expr,
        $phase:tt) => {
        concat!(
            "(SELECT y.event FROM ",
            $table,
            " y WHERE y.",
            $column,
            "=",
            $n,
            " AND y.event>ifnull(",
            $event,
            ",0) AND y.",
            $value,
            " IS NOT ",
            $held,
            " AND NOT EXISTS (SELECT 1 FROM ",
            $table,
            " z WHERE z.",
            $column,
            "=",
            $n,
            " AND z.",
            $value,
            " IS y.",
            $value,
            " AND z.event<y.event AND NOT z.owned AND (SELECT ",
            $crate::store::ledger::standing::stamp!($phase, "x.event", $n),
            " FROM ",
            $table,
            " x WHERE x.",
            $column,
            "=",
            $n,
            " AND x.owned AND x.event>z.event AND x.event<y.event ORDER BY x.event LIMIT 1)>=",
            "(",
            $crate::store::ledger::bearing::bearing!(@kept "latest", $phase, $n),
            ")) ORDER BY y.event DESC LIMIT 1)"
        )
    };
}
pub(in crate::store) use proposed;

/// Row `$a` of `premise_standing` or `flaw_standing`, whose standing was set at its column
/// `$stamp`, is disputed: a proposal disagrees with it, or contradicting evidence came after it,
/// recorded by work other than the work that set what it disputes, the standing or, while none
/// stands, the node's creation. Work never disputes its own result: a check recording a premise
/// with the evidence against it argues its clearing.
macro_rules! disputed {
    ($a:literal, $stamp:literal) => {
        concat!(
            "((",
            $a,
            ".proposed IS NOT NULL AND NOT ",
            $crate::store::ledger::standing::disputed!(@own concat!($a, ".proposed"), $a, $stamp),
            ") OR EXISTS (SELECT 1 FROM evidence d WHERE d.node=",
            $a,
            ".node AND d.stance='contradicts' AND d.event>ifnull(",
            $a,
            ".",
            $stamp,
            ",0) AND NOT ",
            $crate::store::ledger::standing::disputed!(@own "d.event", $a, $stamp),
            "))"
        )
    };
    // A task holds event `$event` and the one that set what it disputes. A node's first event
    // is its creation.
    (@own $event:expr, $a:literal, $stamp:literal) => {
        concat!(
            "EXISTS (SELECT 1 FROM event_task da JOIN event_task db ON db.event=",
            $event,
            " AND db.task=da.task WHERE da.event=coalesce(",
            $a,
            ".",
            $stamp,
            ",(SELECT min(dc.event) FROM event_node dc WHERE dc.node=",
            $a,
            ".node)))"
        )
    };
}
pub(in crate::store) use disputed;

/// The latest decision or dispute of a premise that premise `$p` rests on, but those recorded
/// within its own settle: the arm of its settle's bearing on what it rests on, as a statement.
macro_rules! undermined {
    ($p:expr) => {
        $crate::store::ledger::bearing::bearing!(@arms "settle", $p, last)
    };
}
pub(in crate::store) use undermined;

/// The latest material edit of node `$n`, a merge into it included, but those made within a
/// task of `$phase`, which decides it, and the merge retiring it, which leaves its standing as
/// it stood: kept beside the phase's basis on the node. A review's are its candidate's own
/// edits and merges alone: those changing no flaw or path, the only nodes that carry a change
/// to a candidate. `derived`, as the node's own events give it, newest first.
macro_rules! edited {
    (derived "review", $n:expr) => {
        $crate::store::ledger::standing::edited!(@ "review", $n,
            " AND NOT EXISTS (SELECT 1 FROM event_node oc JOIN node ok ON ok.id=oc.node WHERE \
             oc.event=eb.event AND oc.effect='changed' AND ok.kind IN ('flaw','path'))")
    };
    (derived $phase:tt, $n:expr) => {
        $crate::store::ledger::standing::edited!(@ $phase, $n, "")
    };
    (@ $phase:tt, $n:expr, $own:expr) => {
        concat!(
            "(SELECT eb.event FROM ",
            $crate::store::ledger::bearing::bearing!(@stored $phase, $n),
            " AND br.role='edits' AND eb.event IS NOT ",
            $crate::store::ledger::bearing::retirement!($n),
            $own,
            " ORDER BY eb.event DESC LIMIT 1)"
        )
    };
    ($phase:tt, $n:expr) => {
        concat!("(", $crate::store::ledger::bearing::bearing!(@kept "edited", $phase, $n), ")")
    };
}
pub(in crate::store) use edited;
