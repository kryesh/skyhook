//! Facts the queues and views share: standings, demonstrations, settling tests, the premises a
//! chain rests on, and the inputs no path reads.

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
/// with `in`, those the chains of the candidates statement `$c` selects rest on.
macro_rules! chain_premises {
    (in $c:expr) => {
        $crate::store::ledger::facts::chain_premises!(@ concat!(" IN (", $c, ")"))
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

/// The standing of candidate `s`, a row of `candidate_core`, where `$noted` holds while another
/// live member of its root group stands validated or conditional and demonstrated at its
/// severity or above.
macro_rules! state {
    ($noted:expr) => {
        concat!(
            "CASE WHEN s.merged_into IS NOT NULL THEN 'merged' WHEN NOT s.assessed_current THEN \
             'identified' WHEN NOT s.shortlisted THEN 'below_threshold' WHEN NOT \
             s.reviewed_current THEN 'shortlisted' WHEN s.conditional AND s.demonstrated THEN \
             'conditional' WHEN s.verdict!='validated' THEN s.verdict WHEN NOT s.demonstrated AND ",
            $noted,
            " THEN 'noted' ELSE 'validated' END"
        )
    };
}
pub(in crate::store) use state;

/// A candidate's standing as its results last left it, current or not, for display: unscored
/// only when never assessed. `$noted` is as in [`state`].
macro_rules! standing_state {
    ($noted:expr) => {
        concat!(
            "CASE WHEN s.merged_into IS NOT NULL THEN 'merged' WHEN s.severity IS NULL THEN \
             'identified' WHEN NOT s.shortlisted THEN 'below_threshold' WHEN s.verdict IS NULL \
             THEN 'shortlisted' WHEN s.conditional AND s.demonstrated THEN 'conditional' WHEN \
             s.verdict!='validated' THEN s.verdict WHEN NOT s.demonstrated AND ",
            $noted,
            " THEN 'noted' ELSE 'validated' END"
        )
    };
}
pub(in crate::store) use standing_state;

/// Whether another live member of a candidate's root group stands validated or conditional and
/// demonstrated at its severity or above, which notes a validated candidate. `members` selects
/// them, as `o`, the candidate being `s`, to follow a `SELECT`'s columns. Its verdict is read
/// before its currency, which costs far more and which most candidates never reach.
macro_rules! noted {
    () => {
        concat!(
            "EXISTS (SELECT 1 ",
            $crate::store::ledger::facts::noted!(members),
            ")"
        )
    };
    (members) => {
        "FROM candidate_root o JOIN candidate_core d ON d.candidate=o.candidate WHERE \
         o.root=s.root AND o.candidate!=s.candidate AND d.verdict IN ('validated','unproven') AND \
         d.merged_into IS NULL AND (d.upheld OR d.conditional) AND d.demonstrated AND \
         d.rank>=s.rank"
    };
}
pub(in crate::store) use noted;

/// The facts of the root groups `$roots` selects, every group without it, read once per
/// statement: their live candidates whose positive verdict and assessment stand, or that stand
/// conditional, each verdict read before its currency as in [`noted`], and the highest severity
/// each group demonstrated.
macro_rules! demonstrations {
    () => {
        $crate::store::ledger::facts::demonstrations!(@ "candidate_core u")
    };
    ($roots:expr) => {
        $crate::store::ledger::facts::demonstrations!(@ concat!(
            "(", $roots, ") ur JOIN candidate_flaw uf ON uf.flaw=ur.root AND uf.position=0 JOIN \
             candidate_core u ON u.candidate=uf.candidate"
        ))
    };
    (@ $upheld:expr) => {
        concat!(
            "upheld AS MATERIALIZED (SELECT u.candidate,u.root,u.rank,u.shortlisted,\
             u.demonstrated FROM ",
            $upheld,
            " WHERE u.verdict IN ('validated','unproven') AND u.merged_into IS NULL AND \
             (u.upheld OR u.conditional)),\
             demonstration(root,rank) AS MATERIALIZED (SELECT root,max(rank) FROM upheld WHERE \
             demonstrated GROUP BY root)"
        )
    };
}
pub(in crate::store) use demonstrations;
