//! The views the research tables derive standings with.

use crate::store::ledger::standing::{ASSESSMENTS, DECISIONS, JUDGEMENTS, VERDICTS};

/// Candidate row `c` of `candidate_result`, with its severity's row `k`, is assessed at or
/// above the run's threshold; null while it is not assessed.
pub(in crate::store) const SHORTLISTED: &str =
    "k.rank>=(SELECT t.rank FROM run JOIN severity_kind t ON t.name=run.threshold)";

/// Candidate `c`'s root: the flaw its chain starts at, read by its key. Joined as a view,
/// the roots are scanned whole for each candidate.
pub(in crate::store) fn root(c: &str) -> String {
    format!("(SELECT rf.flaw FROM candidate_flaw rf WHERE rf.candidate={c} AND rf.position=0)")
}

/// A candidate standing at `state` is a scenario of its root's finding.
pub(in crate::store) fn scenario(state: &str) -> String {
    format!("{state} IN ('validated','noted','conditional','unproven')")
}

/// The views deriving each node's standing from its results and what they rest on.
pub(in crate::store) fn derived() -> String {
    format!(
        "
-- A status read through one of these views is a value, never a key: the views' readers find
-- their rows by node, and the kept tables' status indexes serve the statements naming them.
-- A premise's or flaw's standing is its latest status set by the work owning it: a code
-- premise's settle, a deployment premise's answer outside every task, a flaw's chain. It reads
-- undecided or suspected while none was, or after a material edit since: what `premise_held`
-- and `flaw_held` keep. A later status set elsewhere that differs from it is a proposal, which
-- disputes it, unless its work already answered that status proposed before. A deployment
-- premise the user answered undecided, with no edit since, is left open: its candidates are
-- reviewed, tested and reported on it.
CREATE VIEW premise_standing AS
SELECT t.*,{decision} AS proposed FROM (SELECT p.node,p.scope,p.location,h.decided,+h.status AS \
         status,h.left_open,h.disputed FROM premise p JOIN premise_held h ON h.premise=p.node) t;
CREATE VIEW flaw_standing AS
SELECT s.*,{judgement} AS proposed FROM (SELECT f.node,f.component,f.location,f.cwe,h.judged,\
         +h.status AS status FROM flaw f JOIN flaw_held h ON h.flaw=f.node) s;

-- Each candidate's standing assessment and verdict, the latest recorded within review work on
-- it, and the latest of each recorded since elsewhere that differs and that work has not
-- answered: a proposal its review decides.
CREATE VIEW candidate_result AS
SELECT c.node AS candidate,a.event AS assessed,a.vector,a.severity,{assessment} AS \
         assessment_proposed,v.event AS reviewed,v.verdict,{verdict} AS verdict_proposed FROM \
         candidate c LEFT JOIN candidate_assessment a ON a.event={assessed} LEFT JOIN \
         candidate_verdict v ON v.event={reviewed};

-- Each candidate's results judged against what they rest on, and its standing among its root
-- group: what `candidate_held` keeps, beside its results and its place in its group.
CREATE VIEW candidate_state AS
SELECT c.candidate,n.merged_into,{root} AS root,c.severity,k.rank,{SHORTLISTED} AS shortlisted,
    c.vector,c.assessed,c.assessment_proposed,h.assessed_current,c.verdict,c.reviewed,
    c.verdict_proposed,h.reviewed_current,h.demonstrated,
    +h.state AS state,h.standing,h.stale,h.confidence
FROM candidate_result c JOIN node n ON n.id=c.candidate LEFT JOIN severity_kind k ON
    k.name=c.severity JOIN candidate_held h ON h.candidate=c.candidate;

-- The scenarios a root's finding reports.
CREATE VIEW finding_scenario AS
SELECT r.root,s.candidate,s.state,s.confidence,s.severity,s.rank
FROM candidate_root r JOIN candidate_state s ON s.candidate=r.candidate WHERE {scenario};
",
        decision = DECISIONS.proposed("t.node", "t.decided", "t.status"),
        judgement = JUDGEMENTS.proposed("s.node", "s.judged", "s.status"),
        assessment = ASSESSMENTS.proposed("c.node", "a.event", "a.vector"),
        verdict = VERDICTS.proposed("c.node", "v.event", "v.verdict"),
        assessed = ASSESSMENTS.owned("c.node"),
        reviewed = VERDICTS.owned("c.node"),
        root = root("c.candidate"),
        scenario = scenario("s.state"),
    )
}
