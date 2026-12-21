//! The views the research tables derive standings with.

/// The views deriving each node's standing from its results and what they rest on.
macro_rules! derived_views {
    () => {
        concat!(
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
SELECT t.*,",
            $crate::store::ledger::standing::proposed!(
                "premise_decision",
                "premise",
                "t.node",
                "t.decided",
                "status",
                "t.status",
                "settle"
            ),
            " AS proposed FROM (SELECT p.node,p.scope,p.location,h.decided,+h.status AS \
             status,h.left_open FROM premise p JOIN premise_held h ON h.premise=p.node) t;
CREATE VIEW flaw_standing AS
SELECT s.*,",
            $crate::store::ledger::standing::proposed!(
                "flaw_judgement",
                "flaw",
                "s.node",
                "s.judged",
                "status",
                "s.status",
                "chain"
            ),
            " AS proposed FROM (SELECT f.node,f.component,f.location,f.cwe,h.judged,+h.status AS \
             status FROM flaw f JOIN flaw_held h ON h.flaw=f.node) s;

-- Each candidate's standing assessment and verdict, the latest recorded within review work on
-- it, and the latest of each recorded since elsewhere that differs and that work has not
-- answered: a proposal its review decides.
CREATE VIEW candidate_result AS
SELECT c.node AS candidate,a.event AS assessed,a.vector,a.severity,",
            $crate::store::ledger::standing::proposed!(
                "candidate_assessment",
                "candidate",
                "c.node",
                "a.event",
                "vector",
                "a.vector",
                "review"
            ),
            " AS assessment_proposed,v.event AS reviewed,v.verdict,",
            $crate::store::ledger::standing::proposed!(
                "candidate_verdict",
                "candidate",
                "c.node",
                "v.event",
                "verdict",
                "v.verdict",
                "review"
            ),
            " AS verdict_proposed FROM candidate c LEFT JOIN candidate_assessment a ON a.event=",
            $crate::store::ledger::standing::owned!("candidate_assessment", "candidate", "c.node"),
            " LEFT JOIN candidate_verdict v ON v.event=",
            $crate::store::ledger::standing::owned!("candidate_verdict", "candidate", "c.node"),
            ";

-- Each candidate's results judged against what they rest on, and its standing among its root
-- group: what `candidate_held` keeps, beside its results and its place in its group.
CREATE VIEW candidate_state AS
SELECT c.candidate,n.merged_into,",
            $crate::store::ledger::views::root!("c.candidate"),
            " AS root,c.severity,k.rank,",
            $crate::store::ledger::views::shortlisted!(),
            " AS shortlisted,
    c.vector,c.assessed,c.assessment_proposed,h.assessed_current,c.verdict,c.reviewed,
    c.verdict_proposed,h.reviewed_current,h.demonstrated,
    +h.state AS state,h.standing,h.stale,h.confidence
FROM candidate_result c JOIN node n ON n.id=c.candidate LEFT JOIN severity_kind k ON
    k.name=c.severity JOIN candidate_held h ON h.candidate=c.candidate;

-- The scenarios a root's finding reports.
CREATE VIEW finding_scenario AS
SELECT r.root,s.candidate,s.state,s.confidence,s.severity,s.rank
",
            $crate::store::ledger::views::scenarios!(),
            ";
"
        )
    };
}
pub(in crate::store) use derived_views;

/// Candidate row `c` of `candidate_result`, with its severity's row `k`, is assessed at or
/// above the run's threshold; null while it is not assessed.
macro_rules! shortlisted {
    () => {
        "k.rank>=(SELECT t.rank FROM run JOIN severity_kind t ON t.name=run.threshold)"
    };
}
pub(in crate::store) use shortlisted;

/// Only unmerged candidates with a standing validation or a conditional verdict reach these
/// tiers. Below the threshold only a validation can do so.
macro_rules! validated_or_conditional {
    ($c:literal) => {
        concat!($c, ".confidence IN ('confirmed','demonstrated')")
    };
}
pub(in crate::store) use validated_or_conditional;

/// Candidate `$c`'s root: the flaw its chain starts at, read by its key. Joined as a view,
/// the roots are scanned whole for each candidate.
macro_rules! root {
    ($c:expr) => {
        concat!(
            "(SELECT rf.flaw FROM candidate_flaw rf WHERE rf.candidate=",
            $c,
            " AND rf.position=0)"
        )
    };
}
pub(in crate::store) use root;

/// The members of each root's finding, from either the standing view or the live states
/// already computed for the page totals.
macro_rules! scenarios {
    () => {
        concat!(
            "FROM candidate_root r JOIN candidate_state s ON s.candidate=r.candidate WHERE ",
            $crate::store::ledger::views::scenarios!("s.state")
        )
    };
    ($state:literal) => {
        concat!($state, " IN ('validated','noted','conditional','unproven')")
    };
}
pub(in crate::store) use scenarios;
