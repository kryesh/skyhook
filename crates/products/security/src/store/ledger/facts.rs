//! Facts the queues and views share: where a path runs, settling tests, the premises a chain
//! rests on, and the inputs no path reads.

use crate::store::Phase;
use crate::store::ledger::bearing;
use crate::store::ledger::standing::stamp;

/// Where path `p` runs, as a statement selecting each `location`: its steps' and those of its
/// accesses of recorded states.
pub(in crate::store) fn sites(p: &str) -> String {
    sited("wl.location", "", "", p)
}

/// [`sites`] for a reader of many paths, which drives the same two arms from its own list:
/// each site's row `wl` is selected as `select`, read after `driving` and joined on by `joins`.
pub(in crate::store) fn sited(select: &str, driving: &str, joins: &str, p: &str) -> String {
    format!(
        "SELECT {select} FROM {driving}path_step wl{joins} WHERE wl.path={p} AND wl.location IS \
         NOT NULL UNION ALL SELECT {select} FROM {driving}path_state wl{joins} CROSS JOIN state \
         ws ON ws.node=wl.state AND ws.status='recorded' WHERE wl.path={p}"
    )
}

/// Location `l` is no code: a binary's or an interface's. A session has few of those beside
/// its code, so each is sought in its own table.
pub(in crate::store) fn uncoded(l: &str) -> String {
    format!(
        "({l} IN (SELECT location FROM interface_location) OR {l} IN (SELECT location FROM \
         binary_location))"
    )
}

/// State row `s`, of any state, is a live, recorded input that no unretracted path reads. A
/// live input is one holding its `input_state` row, which a merge deletes. A write is no read
/// of it. A merge repoints its paths' accesses to the survivor, so every access a path holds is
/// a live path's.
pub(in crate::store) fn unread_input(s: &str) -> String {
    format!(
        "{s}.status='recorded' AND EXISTS (SELECT 1 FROM input_state ui WHERE ui.state={s}.node) \
         AND NOT EXISTS (SELECT 1 FROM path_state ux JOIN path up ON up.node=ux.path AND \
         up.status!='retracted' WHERE ux.state={s}.node AND ux.access='read')"
    )
}

/// Candidate `pa.candidate` performs a path that relies on premise `pp.premise`: a join, up to
/// its condition. A retracted path stands in no candidate's chain.
const PERFORMS: &str = "candidate_action pa JOIN path_premise pp ON pp.path=pa.path JOIN path ap \
     ON ap.node=pa.path AND ap.status!='retracted' WHERE ";

/// Every candidate bound as `?1` with each premise its chain rests on: its flaws' and those of
/// every path it performs.
pub(in crate::store) fn chain_premises() -> String {
    format!(
        "SELECT cf.candidate,fp.premise FROM json_each(?1) j CROSS JOIN candidate_flaw cf ON \
         cf.candidate=j.value CROSS JOIN flaw_premise fp ON fp.flaw=cf.flaw UNION SELECT \
         pa.candidate,pp.premise FROM json_each(?1) j CROSS JOIN {PERFORMS}pa.candidate=j.value"
    )
}

/// Every premise bound as `?1` with each candidate whose chain rests on it.
pub(in crate::store) fn premise_candidates() -> String {
    format!(
        "SELECT fp.premise,cf.candidate FROM json_each(?1) j CROSS JOIN flaw_premise fp ON \
         fp.premise=j.value CROSS JOIN candidate_flaw cf ON cf.flaw=fp.flaw UNION SELECT \
         pp.premise,pa.candidate FROM json_each(?1) j CROSS JOIN {PERFORMS}pp.premise=j.value"
    )
}

/// The candidates whose chain rests on premise `p`.
pub(in crate::store) fn resting_on(p: &str) -> String {
    format!(
        "SELECT cf.candidate FROM flaw_premise fp JOIN candidate_flaw cf ON cf.flaw=fp.flaw \
         WHERE fp.premise={p} UNION SELECT pa.candidate FROM {PERFORMS}pp.premise={p}"
    )
}

/// The test candidate `c`'s testing stands on: its latest of what is unchanged. What a test
/// demonstrates is unchanged since its work began, or since it was recorded outside a task,
/// while no edit of the test's bearing came after.
pub(in crate::store) fn settling_test(c: &str) -> String {
    format!(
        "(SELECT max(sx.id) FROM test sx WHERE sx.candidate={c} AND \
         ifnull(({edited}),0)<=coalesce({stamp},sx.event))",
        edited = bearing::kept("edited", Phase::Test, c),
        stamp = stamp(Phase::Test, "sx.event", c),
    )
}

/// Candidate `c` has recorded no test since event `began`: its latest test, if any, came
/// before.
pub(in crate::store) fn untested_since(c: &str, began: &str) -> String {
    format!(
        "ifnull((SELECT ux.event FROM test ux WHERE ux.candidate={c} ORDER BY ux.id DESC LIMIT \
         1),0)<{began}"
    )
}
