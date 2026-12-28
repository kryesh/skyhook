//! A result's standing: the work owning it, what it stands on, and the proposals disputing it.

use crate::store::ledger::bearing;
use crate::store::*;

/// The work event `event` was recorded within on node `n` in phase `phase`, an SQL expression,
/// as rows `wks.basis`, from its `FROM` on: the basis each task of the event's work on the node
/// began on. A task on a node merged away by then is on the node it lived on at the event too:
/// the one the latest merge retargeting it before then pointed it at. A merge is within none: it
/// retires one node into another, which work on the survivor rests on whoever made it.
///
/// The `CROSS JOIN`s keep each lookup on its key: sessions hold no planner statistics.
pub(in crate::store) fn work(phase: &str, event: &str, n: &str) -> String {
    format!(
        "FROM (SELECT wkn.basis FROM event_task wkt CROSS JOIN task_node wkn ON wkn.task=wkt.task \
         AND wkn.node={n} WHERE wkt.event={event} AND wkn.phase={phase} UNION ALL SELECT \
         wkn.basis FROM node_merge wkm CROSS JOIN event_task wkt ON wkt.event={event} CROSS JOIN \
         task_node wkn ON wkn.task=wkt.task AND wkn.node=wkm.node WHERE wkm.survivor={n} AND \
         wkm.event<{event} AND wkn.phase={phase} AND wkm.event=(SELECT max(wkr.event) FROM \
         node_merge wkr WHERE wkr.node=wkm.node AND wkr.event<{event})) wks WHERE (SELECT \
         wke.kind FROM event wke WHERE wke.id={event})!='merged'"
    )
}

/// Event `event` was recorded within work of `phase` on any node, which the tasks' own nodes
/// settle alone ([`work`]).
pub(in crate::store) fn within(phase: Phase, event: &str) -> String {
    format!(
        "EXISTS (SELECT 1 FROM event_task wkt CROSS JOIN task_node wkn ON wkn.task=wkt.task \
         WHERE wkt.event={event} AND wkn.phase='{phase}' AND (SELECT wke.kind FROM event wke \
         WHERE wke.id={event})!='merged')"
    )
}

/// What `phase`'s result on node `n`, recorded by event `event`, stands on: the latest basis of
/// the work of `phase` on it the result was recorded within ([`work`]). A result recorded
/// outside one stands on nothing, so its phase owes it.
pub(in crate::store) fn stamp(phase: Phase, event: &str, n: &str) -> String {
    let work = work(&format!("'{phase}'"), event, n);
    format!("(SELECT max(wks.basis) {work})")
}

/// Event `event` was recorded within a task of `phase` on node `n` ([`work`]).
pub(in crate::store) fn owns(phase: Phase, event: &str, n: &str) -> String {
    let work = work(&format!("'{phase}'"), event, n);
    format!("EXISTS (SELECT 1 {work})")
}

/// Row `a`, a premise's standing as the fold writes it or a row of `flaw_standing`, set at its
/// column `stamp`, is disputed: a proposal disagrees with it, or contradicting evidence came after it,
/// recorded by work other than the work that set what it disputes, the standing or, while none
/// stands, the node's creation. Work never disputes its own result: a check recording a premise
/// with the evidence against it argues its clearing.
pub(in crate::store) fn disputed(a: &str, stamp: &str) -> String {
    // A task holds `event` and the one that set what it disputes. A node's first event is its
    // creation.
    let own = |event: &str| {
        format!(
            "EXISTS (SELECT 1 FROM event_task da JOIN event_task db ON db.event={event} AND \
             db.task=da.task WHERE da.event=coalesce({a}.{stamp},(SELECT min(dc.event) FROM \
             event_node dc WHERE dc.node={a}.node)))"
        )
    };
    format!(
        "(({a}.proposed IS NOT NULL AND NOT {proposal}) OR EXISTS (SELECT 1 FROM evidence d \
         WHERE d.node={a}.node AND d.stance='contradicts' AND d.event>ifnull({a}.{stamp},0) AND \
         NOT {evidence}))",
        proposal = own(&format!("{a}.proposed")),
        evidence = own("d.event"),
    )
}

/// The latest material edit of node `n`, as its own events give it, newest first: a merge into
/// it included, but those made within a task of `phase`, which decides it, and the merge
/// retiring it, which leaves its standing as it stood. A review's are its candidate's own
/// edits and merges alone: those changing no flaw or path, the only nodes that carry a change
/// to a candidate. It is kept beside the phase's basis on the node ([`bearing::kept`]).
pub(in crate::store) fn edited(phase: Phase, n: &str) -> String {
    let own = match phase {
        Phase::Review => {
            " AND NOT EXISTS (SELECT 1 FROM event_node oc JOIN node ok ON ok.id=oc.node WHERE \
             oc.event=eb.event AND oc.effect='changed' AND ok.kind IN ('flaw','path'))"
        }
        _ => "",
    };
    format!(
        "(SELECT eb.event FROM {stored} AND br.role='edits' AND eb.event IS NOT \
         {retirement}{own} ORDER BY eb.event DESC LIMIT 1)",
        stored = bearing::stored(phase, n),
        retirement = bearing::retirement(n),
    )
}

/// One kind of result a phase's work records on its subject. A row is `owned` when that work
/// recorded it, and the latest such row stands; a row recorded elsewhere proposes.
#[derive(Clone, Copy)]
pub(in crate::store) struct Results {
    table: &'static str,
    /// The column naming the node.
    subject: &'static str,
    /// The column holding what a result says.
    value: &'static str,
    phase: Phase,
}

pub(in crate::store) const DECISIONS: Results = Results {
    table: "premise_decision",
    subject: "premise",
    value: "status",
    phase: Phase::Settle,
};
pub(in crate::store) const JUDGEMENTS: Results = Results {
    table: "flaw_judgement",
    subject: "flaw",
    value: "status",
    phase: Phase::Chain,
};
pub(in crate::store) const ASSESSMENTS: Results = Results {
    table: "candidate_assessment",
    subject: "candidate",
    value: "vector",
    phase: Phase::Review,
};
pub(in crate::store) const VERDICTS: Results = Results {
    table: "candidate_verdict",
    subject: "candidate",
    value: "verdict",
    phase: Phase::Review,
};

impl Results {
    /// The event of the latest result on node `n` that the work owning it recorded.
    pub(in crate::store) fn owned(&self, n: &str) -> String {
        let Self { table, subject, .. } = self;
        format!(
            "(SELECT x.event FROM {table} x WHERE x.{subject}={n} AND x.owned ORDER BY x.event \
             DESC LIMIT 1)"
        )
    }

    /// The event of the latest result on node `n` after its standing one at `event` whose value
    /// differs from the standing `held`: a proposal recorded outside the work owning it, which
    /// that work decides. One that agrees restates the standing, and one repeating an earlier
    /// proposal was answered while the first result the work owning it recorded after that one
    /// stands on the phase's kept basis: anything moving it since asks it again, as an
    /// environment, which reopens nothing decided, does not.
    pub(in crate::store) fn proposed(&self, n: &str, event: &str, held: &str) -> String {
        let Self {
            table,
            subject,
            value,
            phase,
        } = *self;
        format!(
            "(SELECT y.event FROM {table} y WHERE y.{subject}={n} AND y.event>ifnull({event},0) \
             AND y.{value} IS NOT {held} AND NOT EXISTS (SELECT 1 FROM {table} z WHERE \
             z.{subject}={n} AND z.{value} IS y.{value} AND z.event<y.event AND NOT z.owned AND \
             (SELECT {stamp} FROM {table} x WHERE x.{subject}={n} AND x.owned AND \
             x.event>z.event AND x.event<y.event ORDER BY x.event LIMIT 1)>=({latest})) ORDER BY \
             y.event DESC LIMIT 1)",
            stamp = stamp(phase, "x.event", n),
            latest = bearing::kept("latest", phase, n),
        )
    }
}
