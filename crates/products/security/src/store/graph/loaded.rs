//! What a rule reads the research graph through: [`Graph`], a typed cache over one read
//! snapshot, or over a write's transaction once the write recorded its facts.

use std::collections::{HashMap, hash_map::Entry};
use std::marker::PhantomData;
use std::ops::ControlFlow;
use std::sync::LazyLock;

use skyhook::db::{Cells, Db, Selected, Sql, params};
use skyhook_base::job::JobId;

use crate::store::ledger::bearing::{self, Arm};
use crate::store::ledger::standing::ASSESSMENTS;
use crate::store::ledger::{facts, views};
use crate::store::work::queues::{EXAMINABLE, questions, settled, unlooked, unproven};
use crate::store::work::scope;
use crate::store::*;

/// What one statement reads of each key asked of it, held from then on: a row, the rows of a
/// link, or a fact holding of the keys it selects. The statement binds the keys as `?1`, a JSON
/// list, selects each row's key first and a key's rows together, which driving it from
/// `json_each(?1) j CROSS JOIN` gives; its text is static, so it is prepared once a connection.
pub(in crate::store) struct Read<'db, K, T> {
    db: &'db Db,
    sql: &'static str,
    /// Bound as `?2`, where one statement serves each phase.
    phase: Option<Phase>,
    /// Where the rows of each key asked for lie in `rows`.
    held: HashMap<i64, (u32, u32)>,
    rows: Vec<T>,
    key: PhantomData<fn(K)>,
}

impl<'db, K: Into<i64>, T: Selected> Read<'db, K, T> {
    fn new(db: &'db Db, sql: &'static str, phase: Option<Phase>) -> Self {
        Self {
            db,
            sql,
            phase,
            held: HashMap::new(),
            rows: Vec::new(),
            key: PhantomData,
        }
    }

    /// Hold what the statement reads of each of `keys` not asked of it before: one execution
    /// however many they are, none when it holds them all.
    pub(in crate::store) fn load(&mut self, keys: impl IntoIterator<Item = K>) -> Result<()> {
        let mut asked = Vec::new();
        for key in keys {
            let key = key.into();
            if let Entry::Vacant(unread) = self.held.entry(key) {
                unread.insert((0, 0));
                asked.push(key);
            }
        }
        if asked.is_empty() {
            return Ok(());
        }
        let mut bound = params![json_list(&asked)?];
        bound.extend(self.phase.map(Sql::sql));
        let (held, rows) = (&mut self.held, &mut self.rows);
        let mut close = |read: Option<(i64, u32)>, to: usize| {
            if let Some((key, from)) = read {
                let unread = held.insert(key, (from, to as u32));
                debug_assert_eq!(unread, Some((0, 0)), "a key's rows come together");
            }
        };
        // The key whose rows are being read, and where they began.
        let mut open: Option<(i64, u32)> = None;
        self.db.scan(self.sql, bound, |row| -> Result<_> {
            let mut cells = Cells::of(row);
            let key = cells.integer()?;
            if open.is_none_or(|(reading, _)| reading != key) {
                close(open.replace((key, rows.len() as u32)), rows.len());
            }
            rows.push(cells.read()?);
            Ok(ControlFlow::Continue(()))
        })?;
        close(open, rows.len());
        Ok(())
    }

    /// What the statement read of `key`, in the order it gave them: asked for before.
    pub(in crate::store) fn of(&self, key: K) -> &[T] {
        let key = key.into();
        let Some(&(from, to)) = self.held.get(&key) else {
            panic!("{key} is read before it is loaded: {}", self.sql)
        };
        &self.rows[from as usize..to as usize]
    }

    /// The statement selected `key`: asked for before.
    pub(in crate::store) fn holds(&self, key: K) -> bool {
        !self.of(key).is_empty()
    }

    /// The row of `key`, if it has one: asked for before.
    pub(in crate::store) fn one(&self, key: K) -> Option<&T> {
        self.of(key).first()
    }
}

/// A candidate's standing, as a queue reads it.
#[derive(Clone, Copy, Debug, Selected)]
pub(in crate::store) struct Candidate {
    pub(in crate::store) root: Option<FlawId>,
    /// Its standing assessment's severity, by rank; none while no assessment stands.
    pub(in crate::store) rank: Option<i64>,
    /// `Merged` exactly while it is merged away.
    pub(in crate::store) state: Status,
    /// Its validation or conditional verdict stands.
    pub(in crate::store) upheld: bool,
    pub(in crate::store) demonstrated: bool,
    pub(in crate::store) live: bool,
    /// Its unproven verdict stands.
    pub(in crate::store) unproven: bool,
}

/// A premise's standing, as a queue reads it.
#[derive(Clone, Copy, Debug, Selected)]
pub(in crate::store) struct Premise {
    /// About the code, not a deployment condition.
    pub(in crate::store) code: bool,
    pub(in crate::store) undecided: bool,
    pub(in crate::store) left_open: bool,
}

macro_rules! reads {
    (
        per phase { $($(#[$phased_doc:meta])* $phased:ident: $phased_row:ty = $phased_sql:expr;)* }
        $($(#[$doc:meta])* $name:ident: $key:ty => $row:ty = $sql:expr;)*
    ) => {
        /// The research graph as one snapshot holds it, read as its rules ask. A rule is a
        /// function over a set of subjects: it loads what it reads of them all, each field
        /// below one statement run once for the set and holding what it read from then on,
        /// then decides each subject in plain Rust from what is held. `of`, `one` and `holds`
        /// read nothing and cannot fail; a key never loaded panics, naming the statement, on
        /// every input. What one call applies on top of the graph, as the journal's live
        /// tasks, lives beside it (`work::queues::Queues`).
        ///
        /// A read's statement is driven by `json_each(?1) j CROSS JOIN`, selects `j.value`
        /// first and seeks every further table by a key: sessions hold no planner statistics,
        /// so the join order is stated and the plan read, never assumed. It selects ids and
        /// flags, not text, lets SQLite aggregate what a rule only counts or takes the latest
        /// of, and stays flat: a subquery run a subject, or a derived table joined back to the
        /// list, costs more than a second statement and a line of Rust to combine them. A fact
        /// SQL defines is selected through that definition, never stated again in Rust.
        pub(in crate::store) struct Graph<'db> {
            pub(in crate::store) db: &'db Db,
            /// What a phase's work on a subject rests on, where the phase's bearing is kept
            /// whole: [`Self::basis_of`] reads it of every phase.
            basis: ByPhase<Option<Read<'db, NodeId, EventId>>>,
            $($(#[$doc])* pub(in crate::store) $name: Read<'db, $key, $row>,)*
            $(
                $(#[$phased_doc])*
                pub(in crate::store) $phased: ByPhase<Read<'db, NodeId, $phased_row>>,
            )*
        }

        /// The statement of each read, put together once a process.
        struct Statements {
            $($name: String,)*
            $($phased: String,)*
        }

        static STATEMENTS: LazyLock<Statements> = LazyLock::new(|| Statements {
            $($name: $sql.into(),)*
            $($phased: $phased_sql.into(),)*
        });

        impl<'db> Graph<'db> {
            pub(in crate::store) fn new(db: &'db Db) -> Self {
                let sql = &*STATEMENTS;
                Self {
                    db,
                    basis: ByPhase::of(|phase| {
                        Some(Read::new(db, bearing::BASES[phase].as_deref()?, None))
                    }),
                    $($name: Read::new(db, &sql.$name, None),)*
                    $($phased: ByPhase::of(|phase| Read::new(db, &sql.$phased, Some(phase))),)*
                }
            }

        }
    };
}

reads! {
    per phase {
        /// The tasks of a phase begun on a subject itself, each with the basis it began on.
        tried: (TaskId, EventId) =
            "SELECT j.value,tn.task,tn.basis FROM json_each(?1) j CROSS JOIN task_node tn ON \
             tn.phase=?2 AND tn.node=j.value";
        /// The latest event of a phase's bearing on a subject that its row keeps.
        kept: EventId =
            "SELECT j.value,sb.latest FROM json_each(?1) j CROSS JOIN subject_basis sb ON \
             sb.node=j.value AND sb.phase=?2";
    }

    /// A component has no look standing on what its looks rest on now.
    unlooked: ComponentId => () =
        format!("SELECT j.value FROM json_each(?1) j WHERE {}", unlooked("j.value"));
    /// The latest event a node is named by.
    newest: NodeId => Option<EventId> =
        "SELECT j.value,(SELECT max(event) FROM event_node WHERE node=j.value) FROM \
         json_each(?1) j";
    /// Each site of a path that is no code, of which most paths have none: the latest
    /// environment that may show what it does, and whether a sweep can examine it now.
    sited: PathId => (Option<EventId>, bool) = format!(
        "{} ORDER BY 1",
        facts::sited(
            &format!(
                "j.value,{},{EXAMINABLE}",
                bearing::beside(
                    Phase::Sweep,
                    "j.value",
                    &[Arm::Shows("SELECT xl.id AS location".into())]
                )
            ),
            "json_each(?1) j CROSS JOIN ",
            &format!(
                " CROSS JOIN location xl ON xl.id=wl.location AND {}",
                facts::uncoded("wl.location")
            ),
            "j.value"
        )
    );
    /// The latest environment that may show what a premise's own location does, where that is
    /// no code.
    premised: PremiseId => Option<EventId> = format!(
        "SELECT j.value,{} FROM json_each(?1) j CROSS JOIN premise pm ON pm.node=j.value CROSS \
         JOIN location xl ON xl.id=pm.location AND {}",
        bearing::beside(
            Phase::Settle,
            "j.value",
            &[Arm::Shows("SELECT xl.id AS location".into())]
        ),
        facts::uncoded("pm.location")
    );
    /// The latest of the environments a candidate's test rests on: those for it, or for none.
    prepared: CandidateId => Option<EventId> = format!(
        "SELECT j.value,{} FROM json_each(?1) j",
        bearing::beside(Phase::Test, "j.value", &bearing::arms(Phase::Test, "j.value"))
    );
    /// The premises a candidate's chain rests on, lowest first: its flaws' and those of every
    /// unretracted path it performs.
    grounds: CandidateId => PremiseId = facts::chain_premises();
    /// The candidates whose chain rests on a premise, merged ones included.
    grounded: PremiseId => CandidateId = facts::premise_candidates();

    title: NodeId => String =
        "SELECT j.value,n.title FROM json_each(?1) j CROSS JOIN node n ON n.id=j.value";
    /// The journal's job of a task.
    job: TaskId => JobId =
        "SELECT j.value,t.job FROM json_each(?1) j CROSS JOIN task t ON t.id=j.value";

    /// How many live unswept paths step through a component: the sweeps its look holds back.
    waited: ComponentId => u64 =
        "SELECT j.value,(SELECT count(DISTINCT ws.path) FROM path_step ws JOIN path wp ON \
         wp.node=ws.path AND wp.status='unswept' JOIN node wn ON wn.id=ws.path AND \
         wn.merged_into IS NULL WHERE ws.component=j.value) FROM json_each(?1) j";

    /// The components a path steps through.
    steps: PathId => ComponentId =
        "SELECT j.value,s.component FROM json_each(?1) j CROSS JOIN path_step s ON s.path=j.value";
    /// The recorded handed and instance states a path accesses, each flagged when handed.
    accessed: PathId => (StateId, bool) =
        "SELECT j.value,a.state,s.scope='handed' FROM json_each(?1) j CROSS JOIN path_state a ON \
         a.path=j.value CROSS JOIN state s ON s.node=a.state AND s.scope IN \
         ('handed','instance') AND s.status='recorded'";
    /// The states a path writes.
    written: PathId => StateId =
        "SELECT j.value,w.state FROM json_each(?1) j CROSS JOIN path_state w ON w.path=j.value \
         AND w.access='write'";

    /// Whether a state is handed.
    handed: StateId => bool =
        "SELECT j.value,s.scope='handed' FROM json_each(?1) j CROSS JOIN state s ON s.node=j.value";
    /// The paths accessing a state, each access flagged when a write.
    accessing: StateId => (PathId, bool) =
        "SELECT j.value,a.path,a.access='write' FROM json_each(?1) j CROSS JOIN path_state a ON \
         a.state=j.value";
    /// The unretracted paths writing a state.
    writers: StateId => PathId =
        "SELECT j.value,kw.path FROM json_each(?1) j CROSS JOIN path_state kw ON \
         kw.state=j.value AND kw.access='write' CROSS JOIN path kp ON kp.node=kw.path AND \
         kp.status!='retracted'";
    /// How many unretracted paths access a state: the more, the likelier it keys a bundle.
    reach: StateId => u64 =
        "SELECT j.value,(SELECT count(DISTINCT kc.path) FROM path_state kc JOIN path kq ON \
         kq.node=kc.path AND kq.status!='retracted' WHERE kc.state=j.value) FROM json_each(?1) j";

    premise: PremiseId => Premise =
        "SELECT j.value,p.scope='code',h.status='undecided',h.left_open FROM json_each(?1) j \
         CROSS JOIN premise p ON p.node=j.value CROSS JOIN premise_held h ON h.premise=j.value";
    /// The premises a premise rests on,
    rests: PremiseId => PremiseId =
        "SELECT j.value,b.rests_on FROM json_each(?1) j CROSS JOIN premise_basis b ON \
         b.premise=j.value";
    /// and those resting on it.
    resting: PremiseId => PremiseId =
        "SELECT j.value,b.premise FROM json_each(?1) j CROSS JOIN premise_basis b ON \
         b.rests_on=j.value";
    /// The flaws depending on a premise.
    depending: PremiseId => FlawId =
        "SELECT j.value,fp.flaw FROM json_each(?1) j CROSS JOIN flaw_premise fp ON \
         fp.premise=j.value";

    /// The component a flaw lies in.
    flaw: FlawId => ComponentId =
        "SELECT j.value,f.component FROM json_each(?1) j CROSS JOIN flaw f ON f.node=j.value";
    /// The states a flaw leaves wrong.
    wrongs: FlawId => StateId =
        "SELECT j.value,fs.state FROM json_each(?1) j CROSS JOIN flaw_state fs ON fs.flaw=j.value";
    /// The premises a flaw depends on.
    depends: FlawId => PremiseId =
        "SELECT j.value,fp.premise FROM json_each(?1) j CROSS JOIN flaw_premise fp ON \
         fp.flaw=j.value";
    /// The candidates holding a flaw, merged ones included,
    holding: FlawId => CandidateId =
        "SELECT j.value,cf.candidate FROM json_each(?1) j CROSS JOIN candidate_flaw cf ON \
         cf.flaw=j.value";
    /// and those it roots.
    rooted: FlawId => CandidateId =
        "SELECT j.value,cf.candidate FROM json_each(?1) j CROSS JOIN candidate_flaw cf ON \
         cf.flaw=j.value AND cf.position=0";
    /// The flaws whose locations lie in a named unit with a flaw's own.
    beside: FlawId => FlawId = format!(
        "SELECT j.value,uf.node FROM json_each(?1) j CROSS JOIN flaw uf ON uf.location IN ({})",
        unit_locations("SELECT hf.location FROM flaw hf WHERE hf.node=j.value")
    );
    /// A flaw is live and not reached only from outside the scope.
    depended: FlawId => () = format!(
        "SELECT j.value FROM json_each(?1) j WHERE {} AND NOT {}",
        questions::live_flaw("j.value"),
        scope::flaw_outside("j.value")
    );

    candidate: CandidateId => Candidate = format!(
        "SELECT j.value,{},(SELECT k.rank FROM candidate_assessment a JOIN severity_kind k ON \
         k.name=a.severity WHERE a.event={}),h.state,ifnull(h.confidence IN \
         ('confirmed','demonstrated'),0),h.demonstrated,h.live,{} FROM json_each(?1) j CROSS \
         JOIN candidate_held h ON h.candidate=j.value",
        views::root("j.value"),
        ASSESSMENTS.owned("j.value"),
        unproven("h")
    );
    /// The flaws of a candidate's chain.
    chain: CandidateId => FlawId =
        "SELECT j.value,cf.flaw FROM json_each(?1) j CROSS JOIN candidate_flaw cf ON \
         cf.candidate=j.value";
    /// The paths a candidate performs.
    actions: CandidateId => PathId =
        "SELECT j.value,ca.path FROM json_each(?1) j CROSS JOIN candidate_action ca ON \
         ca.candidate=j.value";
    /// A candidate starts outside the scope.
    outside: CandidateId => () = format!(
        "SELECT j.value FROM json_each(?1) j WHERE {}",
        scope::candidate_outside("j.value")
    );
    /// A candidate's settling test settles its testing.
    settled: CandidateId => () = format!(
        "SELECT j.value FROM json_each(?1) j WHERE {}",
        settled(
            "j.value",
            "(SELECT sk.demonstrated FROM candidate_held sk WHERE sk.candidate=st.candidate)"
        )
    );

}

impl Graph<'_> {
    /// Hold the basis of `phase`'s work on each of `nodes`.
    pub(in crate::store) fn load_bases(&mut self, phase: Phase, nodes: &[NodeId]) -> Result<()> {
        if let Some(kept_whole) = &mut self.basis[phase] {
            return kept_whole.load(nodes.iter().copied());
        }
        self.kept[phase].load(nodes.iter().copied())?;
        let typed = nodes.iter().copied();
        match phase {
            Phase::Sweep => self.sited.load(typed.map(KindId::of))?,
            Phase::Settle => self.premised.load(typed.map(KindId::of))?,
            _ => self.prepared.load(typed.map(KindId::of))?,
        }
        let bare = |node: &NodeId| self.latest(phase, *node).is_none();
        let bare: Vec<NodeId> = nodes.iter().copied().filter(bare).collect();
        self.newest.load(bare)
    }

    /// The latest event of `phase`'s bearing on `node`, where environments bear beside the kept
    /// row: of that row and of what they show. A sweep rests on those that may show what one of
    /// its path's sites does, a settle its premise's own location, a test on those for its
    /// candidate or for none.
    fn latest(&self, phase: Phase, node: NodeId) -> Option<EventId> {
        let shown = match phase {
            Phase::Sweep => {
                let sites = self.sited.of(KindId::of(node)).iter();
                sites.filter_map(|&(shown, _)| shown).max()
            }
            Phase::Settle => self.premised.one(KindId::of(node)).copied().flatten(),
            _ => self.prepared.one(KindId::of(node)).copied().flatten(),
        };
        self.kept[phase].one(node).copied().max(shown)
    }

    /// The basis of `phase`'s work on `node`, the latest event of its bearing, or the node's
    /// latest event while its bearing holds none: asked for before.
    pub(in crate::store) fn basis_of(&self, phase: Phase, node: NodeId) -> EventId {
        let basis = match &self.basis[phase] {
            Some(kept_whole) => kept_whole.one(node).copied(),
            None => (self.latest(phase, node)).or_else(|| self.newest.one(node).copied()?),
        };
        basis.expect("a basis is read of every node asked for")
    }
}
