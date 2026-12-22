use std::{collections::BTreeSet, num::NonZeroU16, path::Path};

use chrono::{DateTime, Utc};
use indexmap::IndexMap;
use skyhook::config::mode::Instructions;
use skyhook::{
    db::{Db, DbResult, Dictionaries, Seeding, bytes, enum_column, params},
    session::{ExtensionDb, ProductImage, Schema, SessionError},
};
use skyhook_display::config::mode::{Mode, ModeName};
use skyhook_display::identity::SessionId;
use skyhook_display::tool::policy::Capability;

use super::*;
use crate::cvss::Severity;

/// The research tables every security session keeps beside its journal. Changes to
/// derived views also need a step here: existing sessions store their definitions.
pub(crate) const SCHEMA: Schema = Schema::extended(
    ProductImage::layered(
        "research",
        concat!(
            include_str!("schema.sql"),
            include_str!("derived.sql"),
            include_str!("search.sql"),
            crate::store::ledger::views::derived_views!()
        ),
        &[(4, merge_probes)],
    ),
    seed,
);

/// A sweep takes the paths a probe did, every component in scope is looked at, a failing
/// deployment premise excludes a candidate by itself, and a write-up has parts. An earlier
/// report stands whole as its summary.
pub(in crate::store) fn merge_probes(db: &Db) -> DbResult<()> {
    db.batch(concat!(
        "DROP VIEW finding_scenario;
         DROP VIEW candidate_state;
         DROP VIEW candidate_result;
         DROP VIEW flaw_standing;
         DROP VIEW premise_standing;
         ALTER TABLE run_probe RENAME TO run_location;
         INSERT INTO run_location(kind) VALUES ('code');
         CREATE INDEX event_examined ON event(id) WHERE kind='examined';
         ALTER TABLE component DROP COLUMN input;
         ALTER TABLE finding ADD COLUMN affected TEXT NOT NULL DEFAULT '';
         ALTER TABLE finding ADD COLUMN cause TEXT NOT NULL DEFAULT '';
         ALTER TABLE finding ADD COLUMN reproduction TEXT NOT NULL DEFAULT '';
         ALTER TABLE finding ADD COLUMN fix TEXT NOT NULL DEFAULT '';
         ALTER TABLE finding ADD COLUMN not_shown TEXT NOT NULL DEFAULT '';
         UPDATE task SET phase='sweep' WHERE phase='probe';
         UPDATE task_node SET phase='sweep' WHERE phase='probe';
         UPDATE candidate_verdict SET verdict='unproven' WHERE verdict='excluded';
         DELETE FROM run_phase WHERE phase='probe';
         DELETE FROM task_phase WHERE name='probe';
         DELETE FROM verdict_kind WHERE name='excluded';
         INSERT INTO event_kind(name) VALUES ('examined'),('answered');
         DELETE FROM bearing_rule;",
        crate::store::ledger::views::derived_views!()
    ))?;
    bearing_rules(db, Seeding::Fill)?;
    crate::store::ledger::fold::rebuild(db).map_err(|error| match error {
        Error::Db(error) => error,
        error => corrupt(error.to_string()),
    })
}

fn seed(db: &Db, seeding: Seeding) -> DbResult<()> {
    let dictionaries = Dictionaries(db, seeding);
    dictionaries.names("node_kind", &NodeKind::ALL)?;
    dictionaries.columns("task_phase", ["subject"], &Phase::ALL, |phase| {
        [libsql::Value::Text(phase.subject().as_str().to_owned())]
    })?;
    dictionaries.names("location_kind", &LocationKind::ALL)?;
    dictionaries.names("trust_kind", &Trust::ALL)?;
    dictionaries.names("state_scope", &StateScope::ALL)?;
    dictionaries.names("state_access", &Access::ALL)?;
    dictionaries.names("premise_scope", &PremiseScope::ALL)?;
    dictionaries.names("premise_status", &PremiseStatus::ALL)?;
    dictionaries.names("flaw_status", &FlawStatus::ALL)?;
    dictionaries.names("path_status", &PathStatus::ALL)?;
    dictionaries.names("record_status", &RecordStatus::ALL)?;
    dictionaries.ranked("severity_kind", &Severity::ALL)?;
    dictionaries.names("verdict_kind", &Verdict::ALL)?;
    dictionaries.names("stance_kind", &Stance::ALL)?;
    dictionaries.names("test_result", &TestResult::ALL)?;
    dictionaries.names("artifact_role", &ArtifactRole::ALL)?;
    dictionaries.names("event_kind", &EventKind::ALL)?;
    dictionaries.ranked("event_effect", &EventEffect::ALL)?;
    dictionaries.names("bearing_role", &BearingRole::ALL)?;
    dictionaries.names("candidate_status", &Status::ALL)?;
    dictionaries.names("confidence_tier", &ConfidenceTier::ALL)?;
    dictionaries.names("fact_kind", &crate::store::work::synthesis::Fact::ALL)?;
    bearing_rules(db, seeding)
}

/// `bearing_rule` holds exactly the rules of a phase's bearing.
fn bearing_rules(db: &Db, seeding: Seeding) -> DbResult<()> {
    let mut rules: Vec<_> = crate::store::ledger::bearing::rules().collect();
    rules.sort_unstable();
    if let Seeding::Fill = seeding {
        for [phase, kind, effect, role] in &rules {
            db.execute(
                "INSERT INTO bearing_rule(phase,kind,effect,role) VALUES (?1,?2,?3,?4)",
                params![*phase, *kind, *effect, *role],
            )?;
        }
    }
    let held = db.query_as(
        "SELECT phase,kind,effect,role FROM bearing_rule ORDER BY phase,kind,effect",
        Vec::new(),
        |row| -> DbResult<_> {
            let cell = |at| row.get::<String>(at);
            Ok([cell(0)?, cell(1)?, cell(2)?, cell(3)?])
        },
    )?;
    match held == rules {
        true => Ok(()),
        false => Err(skyhook::db::DbError::Dictionary("bearing_rule")),
    }
}

/// The run: its session, when it began, and its options.
#[derive(Clone, Debug)]
pub(crate) struct Run {
    pub(crate) id: SessionId,
    pub(crate) created: DateTime<Utc>,
    pub(crate) options: RunOptions,
}

/// The run, once its session recorded it.
fn started(db: &Db) -> Result<Option<Run>> {
    optional(
        db,
        "SELECT s.public_id,r.created,r.threshold,r.workers FROM run r JOIN session s",
        Vec::new(),
        |row| {
            Ok(Run {
                id: SessionId::from_bytes(bytes(row.get(0)?)?),
                created: time(row.get(1)?)?,
                options: RunOptions {
                    threshold: enum_column(row, 2)?,
                    workers: u16::try_from(row.get::<i64>(3)?)
                        .ok()
                        .and_then(std::num::NonZeroU16::new)
                        .ok_or_else(|| corrupt("invalid stored worker count"))?,
                },
            })
        },
    )
}

pub(super) fn run(db: &Db) -> Result<Run> {
    started(db)?.ok_or(Error::NotFound {
        record: Record::Run,
        id: None,
    })
}

impl Store {
    /// The research tables of an open session, which its harness opened with
    /// [`SCHEMA`].
    pub(crate) fn of(db: &ExtensionDb) -> Self {
        Self(db.clone())
    }

    /// The research of a session, when its harness opened it with [`SCHEMA`].
    pub(crate) fn of_session(db: Option<&ExtensionDb>) -> Result<Self> {
        db.map(Self::of).ok_or(Error::NoResearch)
    }

    /// A security session's research, read-only, whether or not it is open elsewhere.
    pub(crate) async fn inspect(
        root: &Path,
        id: SessionId,
    ) -> std::result::Result<Self, SessionError> {
        let host = crate::product::Security::host();
        Ok(Self(ExtensionDb::inspect(root, id, &host, SCHEMA).await?))
    }

    /// The session, which is the run.
    pub(crate) fn id(&self) -> SessionId {
        self.0.session()
    }

    /// The count of research writes committed so far through the owning session: what a
    /// read derives stays current while it holds. An inspected run has none.
    pub(crate) fn generation(&self) -> Option<u64> {
        self.0.generation()
    }

    /// The run, once recorded: setting it up is the session's first write, which an
    /// interruption can leave undone.
    pub(crate) fn started(&self) -> Result<Option<Run>> {
        self.read(started)
    }

    /// Record that the run examines `revision` of its target from now.
    pub(crate) fn examined(&self, actor: &AgentId, revision: &Text) -> Result<EventId> {
        self.note(actor, EventKind::Examined, revision)
    }

    /// Record the answer to the user's request, in place of any before it.
    pub(crate) fn answer(&self, actor: &AgentId, answer: &Text) -> Result<EventId> {
        self.note(actor, EventKind::Answered, answer)
    }

    /// Record `note` of the run itself, which bears on no node.
    fn note(&self, actor: &AgentId, kind: EventKind, note: &Text) -> Result<EventId> {
        self.write(|db| {
            audit(db, actor, kind, Some(note), |event| {
                Ok((event, Marks::default()))
            })
        })
    }

    /// Record the run as its session first opens, with `options`, and as it opens each time,
    /// what its modes can work.
    pub(crate) fn open_run(&self, options: Option<RunOptions>, workable: &Workable) -> Result<()> {
        let phases = json_list(&Vec::from_iter(&workable.phases))?;
        let locations = json_list(&Vec::from_iter(&workable.locations))?;
        self.write(|db| {
            if let Some(options) = options {
                db.execute(
                    "INSERT INTO run(id,created,threshold,workers) VALUES (1,?1,?2,?3)",
                    params![now(), options.threshold, options.workers.get()],
                )?;
            }
            let examined = |db: &Db| {
                rows(
                    db,
                    "SELECT kind FROM run_location ORDER BY kind",
                    Vec::new(),
                    |row| Ok(row.get::<String>(0)?),
                )
            };
            let before = examined(db)?;
            db.execute("DELETE FROM run_phase", Vec::new())?;
            db.execute("DELETE FROM run_location", Vec::new())?;
            db.execute(
                "INSERT INTO run_phase(phase) SELECT value FROM json_each(?1)",
                params![phases],
            )?;
            db.execute(
                "INSERT INTO run_location(kind) SELECT value FROM json_each(?1)",
                params![locations],
            )?;
            if examined(db)? != before {
                crate::store::ledger::fold::reopened(db)?;
            }
            Ok(())
        })
    }
}

/// The work a session's modes can do: each phase whose mode its root is offered, and the
/// kinds of location its sweeps can examine: code by reading, a binary with `exec`, an interface
/// with live work and `network`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Workable {
    phases: BTreeSet<Phase>,
    locations: BTreeSet<LocationKind>,
}

impl Workable {
    pub(crate) fn of(modes: &IndexMap<ModeName, Mode<Instructions>>) -> Self {
        let root = modes.get(&crate::modes::root());
        let offered = |mode: ModeName| {
            let mode = modes.get(&mode)?;
            (mode.offered_to(root?.capabilities.set())).then(|| mode.capabilities.set())
        };
        let phases = Phase::ALL
            .into_iter()
            .filter(|phase| offered(phase.mode()).is_some());
        let live = crate::capabilities::SecurityCapability::Live.capability();
        let probe = offered(crate::modes::probe());
        let probes = |capabilities: &[Capability]| {
            probe.is_some_and(|held| capabilities.iter().all(|c| held.contains(c)))
        };
        let locations = LocationKind::ALL.into_iter().filter(|kind| match kind {
            LocationKind::Code => offered(Phase::Sweep.mode()).is_some(),
            LocationKind::Binary => probes(&[Capability::Exec]),
            LocationKind::Interface => probes(&[live.clone(), Capability::Network]),
        });
        Self {
            phases: phases.collect(),
            locations: locations.collect(),
        }
    }
}

/// A run's settings, persisted with it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RunOptions {
    /// The lowest conditional severity a review goes on to judge.
    pub(crate) threshold: Severity,
    /// How many agents the orchestrator's scheduler runs at once.
    pub(crate) workers: NonZeroU16,
}
impl Default for RunOptions {
    fn default() -> Self {
        Self {
            threshold: Severity::High,
            workers: const { NonZeroU16::new(6).unwrap() },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A phase is workable only where its mode is offered to the root: a configured mode
    /// without a hint meets what it requires but is offered to no one, so its phase is not.
    #[test]
    fn a_phase_is_workable_where_its_mode_is_offered() {
        let report = crate::modes::name("report");
        let mut unhinted = crate::modes::modes()[&report].clone();
        unhinted.hint = None;
        let modes = crate::modes::configured(&[(report, unhinted)].into_iter().collect());
        let workable = Workable::of(&modes);
        let phases = Phase::ALL
            .into_iter()
            .filter(|phase| *phase != Phase::Report);
        assert_eq!(workable.phases, phases.collect());
    }
}
