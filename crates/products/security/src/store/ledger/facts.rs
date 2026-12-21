//! Facts the queues and views share: settling tests, the premises a chain rests on, and
//! the inputs no path reads.

/// Path `$p`'s reads of recorded states its caller supplies, input or handed back, as `$a` rows
/// of `path_state`, to follow a `FROM`; a `JOIN` may follow.
macro_rules! driven_reads {
    ($a:literal, $p:expr) => {
        concat!(
            "path_state ",
            $a,
            " JOIN state ",
            $a,
            "s ON ",
            $a,
            "s.node=",
            $a,
            ".state AND ",
            $a,
            ".path=",
            $p,
            " AND ",
            $a,
            ".access='read' AND ",
            $a,
            "s.scope IN ('input','handed') AND ",
            $a,
            "s.status='recorded'"
        )
    };
}
pub(in crate::store) use driven_reads;

/// State row `$s`, of any state, is a live, recorded input that no unretracted path reads: an
/// input its component's inventory leaves unlinked. A live input is one holding its
/// `input_state` row, which a merge deletes. A write is no read of it. A merge repoints its
/// paths' accesses to the survivor, so every access a path holds is a live path's.
macro_rules! unread_input {
    ($s:literal) => {
        concat!(
            $s,
            ".status='recorded' AND EXISTS (SELECT 1 FROM input_state ui WHERE ui.state=",
            $s,
            ".node) AND NOT EXISTS (SELECT 1 FROM path_state ux JOIN path up ON \
             up.node=ux.path AND up.status!='retracted' WHERE ux.state=",
            $s,
            ".node AND ux.access='read')"
        )
    };
}
pub(in crate::store) use unread_input;

/// Candidate `pa.candidate` performs a path that relies on premise `pp.premise`, where
/// `$filter` holds: a retracted path stands in no candidate's chain.
macro_rules! action_premises {
    ($filter:expr) => {
        concat!(
            "candidate_action pa JOIN path_premise pp ON pp.path=pa.path JOIN path ap ON \
             ap.node=pa.path AND ap.status!='retracted' WHERE ",
            $filter
        )
    };
}
pub(in crate::store) use action_premises;

/// The premises candidate `$c`'s chain rests on: its flaws' and those of every path it performs;
/// with `in`, those the chains of the candidates statement `$c` selects rest on; with `each`,
/// every candidate bound as `?1` with each premise its chain rests on.
macro_rules! chain_premises {
    (in $c:expr) => {
        $crate::store::ledger::facts::chain_premises!(@ concat!(" IN (", $c, ")"))
    };
    (each) => {
        concat!(
            "SELECT cf.candidate,fp.premise FROM json_each(?1) j CROSS JOIN candidate_flaw cf ON \
             cf.candidate=j.value CROSS JOIN flaw_premise fp ON fp.flaw=cf.flaw UNION SELECT \
             pa.candidate,pp.premise FROM json_each(?1) j CROSS JOIN ",
            $crate::store::ledger::facts::action_premises!("pa.candidate=j.value")
        )
    };
    (@ $is:expr) => {
        concat!(
            "SELECT fp.premise FROM candidate_flaw cf JOIN flaw_premise fp ON fp.flaw=cf.flaw \
             WHERE cf.candidate",
            $is,
            " UNION SELECT pp.premise FROM ",
            $crate::store::ledger::facts::action_premises!(concat!("pa.candidate", $is))
        )
    };
    ($c:expr) => {
        $crate::store::ledger::facts::chain_premises!(@ concat!("=", $c))
    };
}
pub(in crate::store) use chain_premises;

/// What a test of candidate `$c` recorded at event `$event` demonstrates is unchanged since its
/// work began, or since it was recorded outside a task: no edit of the test's bearing came after.
macro_rules! tested_unchanged {
    ($c:expr, $event:expr) => {
        concat!(
            "ifnull(",
            $crate::store::ledger::standing::edited!("test", $c),
            ",0)<=coalesce(",
            $crate::store::ledger::standing::stamp!("test", $event, $c),
            ",",
            $event,
            ")"
        )
    };
}
pub(in crate::store) use tested_unchanged;

/// The test candidate `$c`'s testing stands on: its latest of what is unchanged.
macro_rules! settling_test {
    ($c:expr) => {
        concat!(
            "(SELECT max(sx.id) FROM test sx WHERE sx.candidate=",
            $c,
            " AND ",
            $crate::store::ledger::facts::tested_unchanged!($c, "sx.event"),
            ")"
        )
    };
}
pub(in crate::store) use settling_test;

/// Candidate `$c` has recorded no test since event `$began`: its latest test, if any, came
/// before.
macro_rules! untested_since {
    ($c:expr, $began:expr) => {
        concat!(
            "ifnull((SELECT ux.event FROM test ux WHERE ux.candidate=",
            $c,
            " ORDER BY ux.id DESC LIMIT 1),0)<",
            $began
        )
    };
}
pub(in crate::store) use untested_since;

/// The candidates whose chain rests on premise `$p`.
macro_rules! premise_candidates {
    ($p:expr) => {
        concat!(
            "SELECT cf.candidate FROM flaw_premise fp JOIN candidate_flaw cf ON cf.flaw=fp.flaw \
             WHERE fp.premise=",
            $p,
            " UNION SELECT pa.candidate FROM ",
            $crate::store::ledger::facts::action_premises!(concat!("pp.premise=", $p))
        )
    };
}
pub(in crate::store) use premise_candidates;
