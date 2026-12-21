//! The run's reportable roots and the confirmed flaws no finding covers.

use std::{collections::BTreeSet, ops::ControlFlow};

use serde::Serialize;
use skyhook::db::{Db, enum_column, params};

use crate::cvss::{Cvss40, Severity};
use crate::store::work::synthesis;
use crate::store::*;

use super::vector_column;

/// A test a current report states: its scenario's settling test.
#[derive(Clone, Debug, Serialize)]
pub(crate) struct ReportedTest {
    pub(crate) id: TestId,
    pub(crate) result: TestResult,
    pub(crate) note: Option<String>,
    /// The instructions of the environment it ran in.
    pub(crate) environment: Option<String>,
    pub(crate) artifacts: Vec<RecordedArtifact>,
}

/// An artifact as its test recorded it, with the digest its contents had then.
#[derive(Clone, Debug, Serialize)]
pub(crate) struct RecordedArtifact {
    pub(crate) reference: ArtifactReference,
    pub(crate) role: ArtifactRole,
    #[serde(serialize_with = "hex")]
    pub(crate) digest: [u8; 32],
}

fn hex<S: serde::Serializer>(
    digest: &[u8; 32],
    serializer: S,
) -> std::result::Result<S::Ok, S::Error> {
    serializer.collect_str(&skyhook_base::hex::Digest::from_bytes(*digest))
}

/// A path a reported scenario performs.
#[derive(Clone, Debug, Serialize)]
pub(crate) struct ReportedAction {
    pub(crate) path: PathId,
    pub(crate) title: String,
}

/// A scenario a current report states.
#[derive(Clone, Debug, Serialize)]
pub(crate) struct ReportedScenario {
    pub(crate) candidate: CandidateId,
    pub(crate) title: String,
    /// The paths it performs, in order.
    pub(crate) actions: Vec<ReportedAction>,
    /// Its flaws from the root.
    pub(crate) chain: Vec<FlawId>,
    pub(crate) vector: Cvss40,
    pub(crate) severity: Severity,
    pub(crate) state: Status,
    pub(crate) confidence: ConfidenceTier,
    /// The premises of its chain the user left open, which a conditional scenario rests on.
    pub(crate) conditions: Vec<PremiseRef>,
    /// The undecided premises of its chain the user did not leave open, which an unproven
    /// scenario waits on.
    pub(crate) unsettled: Vec<PremiseRef>,
    pub(crate) test: Option<ReportedTest>,
}

/// A root's finding that reports its scenarios as they stand.
#[derive(Clone, Debug, Serialize)]
pub(crate) struct CurrentReport {
    pub(crate) finding: FindingId,
    pub(crate) root: FlawId,
    pub(crate) cwe: Option<u32>,
    pub(crate) title: String,
    pub(crate) body: String,
    /// Those standing validated, noted or conditional, then those standing unproven, each most
    /// severe first.
    pub(crate) scenarios: Vec<ReportedScenario>,
}

/// Root `root`'s scenarios, among the run's premises the user left `open`.
fn scenarios(db: &Db, root: FlawId, open: &[PremiseRef]) -> Result<Vec<ReportedScenario>> {
    let mut scenarios = rows(
        db,
        "SELECT s.candidate,n.title,c.vector,s.severity,s.state,s.confidence FROM \
         finding_scenario s JOIN candidate_result c ON c.candidate=s.candidate JOIN node n ON \
         n.id=s.candidate WHERE s.root=?1 ORDER BY s.state='unproven',s.rank DESC,s.candidate",
        params![root],
        |row| {
            Ok(ReportedScenario {
                candidate: CandidateId(row.get(0)?),
                title: row.get(1)?,
                vector: vector_column(row, 2)?,
                severity: enum_column(row, 3)?,
                state: enum_column(row, 4)?,
                confidence: enum_column(row, 5)?,
                actions: Vec::new(),
                chain: Vec::new(),
                conditions: Vec::new(),
                unsettled: Vec::new(),
                test: None,
            })
        },
    )?;
    let mut premises = super::undecided_premises(db, scenarios.iter().map(|s| s.candidate))?;
    for scenario in &mut scenarios {
        scenario.actions = rows(
            db,
            "SELECT a.path,n.title FROM candidate_action a JOIN node n ON n.id=a.path WHERE \
             a.candidate=?1 ORDER BY a.position",
            params![scenario.candidate],
            |row| {
                Ok(ReportedAction {
                    path: PathId(row.get(0)?),
                    title: row.get(1)?,
                })
            },
        )?;
        scenario.chain = rows(
            db,
            "SELECT flaw FROM candidate_flaw WHERE candidate=?1 ORDER BY position",
            params![scenario.candidate],
            |row| Ok(FlawId(row.get(0)?)),
        )?;
        (scenario.conditions, scenario.unsettled) = premises
            .remove(&scenario.candidate)
            .unwrap_or_default()
            .into_iter()
            .partition(|premise| open.iter().any(|open| open.id == premise.id));
        scenario.test = optional(
            db,
            concat!(
                "SELECT t.id,t.result,e.note,v.instructions FROM test t JOIN event e ON \
                 e.id=t.event LEFT JOIN environment v ON v.id=t.environment WHERE t.id=",
                crate::store::ledger::facts::settling_test!("?1")
            ),
            params![scenario.candidate],
            |row| {
                Ok(ReportedTest {
                    id: TestId(row.get(0)?),
                    result: enum_column(row, 1)?,
                    note: row.get(2)?,
                    environment: row.get(3)?,
                    artifacts: Vec::new(),
                })
            },
        )?;
        if let Some(test) = &mut scenario.test {
            test.artifacts = rows(
                db,
                "SELECT path,role,digest FROM test_artifact WHERE test=?1 ORDER BY path",
                params![test.id],
                |row| {
                    Ok(RecordedArtifact {
                        reference: (row.get::<String>(0)?).parse()?,
                        role: enum_column(row, 1)?,
                        digest: (row.get::<Vec<u8>>(2)?)
                            .try_into()
                            .map_err(|_| corrupt("invalid stored digest"))?,
                    })
                },
            )?;
        }
    }
    Ok(scenarios)
}

/// Why a confirmed flaw is hardening rather than a finding.
#[derive(Clone, Debug, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum HardeningReason {
    /// No validated candidate holds it: why, as the judgement confirming it noted.
    NoChain { note: String },
    /// Its most severe validated candidate is assessed below the run's threshold.
    BelowThreshold {
        candidate: CandidateId,
        severity: Severity,
    },
}

/// A confirmed flaw no scenario standing validated, noted or conditional holds: hardening, not
/// a finding, though the report of an unproven scenario holding it states it too.
#[derive(Clone, Debug, Serialize)]
pub(crate) struct Hardening {
    pub(crate) flaw: FlawId,
    pub(crate) title: String,
    pub(crate) location: Location,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) cwe: Option<u32>,
    pub(crate) reason: HardeningReason,
}

/// What bounded the run's reports.
pub(crate) struct Limits {
    pub(crate) summary: Summary,
    /// The phases the session's modes cannot work, which owe nothing.
    pub(crate) unworkable: Vec<Phase>,
    pub(crate) left_open: Vec<PremiseRef>,
}

fn limits(db: &Db, left_open: Vec<PremiseRef>) -> Result<Limits> {
    let workable: Vec<Phase> = rows(db, "SELECT phase FROM run_phase", Vec::new(), |row| {
        Ok(enum_column(row, 0)?)
    })?;
    Ok(Limits {
        summary: synthesis::summary(db)?,
        unworkable: (Phase::ALL.into_iter())
            .filter(|phase| !workable.contains(phase))
            .collect(),
        left_open,
    })
}

/// A reportable root without a current report. Any existing finding is stale;
/// the title and chain references come from the live records, not that finding.
#[derive(Serialize)]
pub(crate) struct Unpublished {
    pub(crate) root: FlawId,
    pub(crate) title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) finding: Option<FindingId>,
    pub(crate) unproven: bool,
    pub(crate) other_flaws: BTreeSet<FlawId>,
}

/// What the run's reports render, as one snapshot holds it.
pub(crate) struct Reporting {
    /// Every current finding, oldest first, with what it states of its scenarios.
    pub(crate) reports: Vec<CurrentReport>,
    pub(crate) pending: Vec<Unpublished>,
    pub(crate) stale: Vec<Unpublished>,
    /// Oldest first.
    pub(crate) hardening: Vec<Hardening>,
    pub(crate) limits: Limits,
}

impl Reporting {
    pub(crate) fn is_empty(&self) -> bool {
        self.reports.is_empty()
            && self.pending.is_empty()
            && self.stale.is_empty()
            && self.hardening.is_empty()
    }
}

impl Store {
    pub(crate) fn reporting(&self) -> Result<Reporting> {
        self.read(|db| {
            let left_open = super::left_open(db)?;
            let reports = current_reports(db, &left_open)?;
            let (pending, stale) = unpublished(db, &reports)?
                .into_iter()
                .partition(|root| root.finding.is_none());
            Ok(Reporting {
                reports,
                pending,
                stale,
                hardening: hardening(db)?,
                limits: limits(db, left_open)?,
            })
        })
    }
}

fn hardening(db: &Db) -> Result<Vec<Hardening>> {
    rows(
        db,
        concat!(
            "SELECT f.node,n.title,f.cwe,e.note,b.candidate,b.severity,",
            location_columns!(),
            " FROM flaw_standing f JOIN node n ON n.id=f.node JOIN event e ON e.id=f.judged \
             LEFT JOIN (SELECT uf.flaw,u.candidate,u.severity,row_number() OVER (PARTITION BY \
             uf.flaw ORDER BY u.rank DESC,u.candidate) AS nth FROM candidate_flaw uf JOIN \
             candidate_state u ON u.candidate=uf.candidate WHERE ",
            crate::store::ledger::views::validated_or_conditional!("u"),
            " AND NOT u.shortlisted) b ON b.flaw=f.node AND b.nth=1",
            location_joins!("f.location"),
            " WHERE f.status=?1 AND n.merged_into IS NULL AND NOT EXISTS (SELECT 1 FROM \
             candidate_flaw cf JOIN finding_scenario s ON s.candidate=cf.candidate WHERE \
             cf.flaw=f.node AND s.state!='unproven') ORDER BY f.node"
        ),
        params![FlawStatus::Confirmed],
        |row| {
            let reason = match row.get::<Option<i64>>(4)? {
                Some(candidate) => HardeningReason::BelowThreshold {
                    candidate: CandidateId(candidate),
                    severity: enum_column(row, 5)?,
                },
                None => HardeningReason::NoChain { note: row.get(3)? },
            };
            Ok(Hardening {
                flaw: FlawId(row.get(0)?),
                title: row.get(1)?,
                cwe: row.get(2)?,
                reason,
                location: located(row, 6)?,
            })
        },
    )
}

fn current_reports(db: &Db, open: &[PremiseRef]) -> Result<Vec<CurrentReport>> {
    let mut reports = rows(
        db,
        concat!(
            "SELECT f.node,f.root,fl.cwe,n.title,n.body FROM finding f JOIN node n ON \
             n.id=f.node JOIN flaw fl ON fl.node=f.root WHERE ",
            crate::store::work::queues::current_finding!("f.node"),
            " ORDER BY f.node"
        ),
        Vec::new(),
        |row| {
            Ok(CurrentReport {
                finding: FindingId(row.get(0)?),
                root: FlawId(row.get(1)?),
                cwe: row.get(2)?,
                title: row.get(3)?,
                body: row.get(4)?,
                scenarios: Vec::new(),
            })
        },
    )?;
    for report in &mut reports {
        report.scenarios = scenarios(db, report.root, open)?;
    }
    Ok(reports)
}

/// Account for the rest of the same scenario groups that determine hardening.
/// A chain can take several flaws out of hardening, but owes just one report
/// for its root, even when other scenarios share that root.
fn unpublished(db: &Db, reports: &[CurrentReport]) -> Result<Vec<Unpublished>> {
    let current: Vec<_> = reports.iter().map(|report| report.root).collect();
    let mut roots = Vec::<Unpublished>::new();
    db.scan(
        "SELECT s.root,n.title,f.node,s.state='unproven',cf.flaw FROM finding_scenario s \
         JOIN node n ON n.id=s.root LEFT JOIN finding f ON f.root=s.root \
         LEFT JOIN candidate_flaw cf ON cf.candidate=s.candidate AND cf.position>0 \
         WHERE s.root NOT IN (SELECT value FROM json_each(?1)) ORDER BY s.root",
        params![json_list(&current)?],
        |row| -> Result<_> {
            let root = FlawId(row.get(0)?);
            let entry = match roots.last_mut() {
                Some(entry) if entry.root == root => entry,
                _ => roots.push_mut(Unpublished {
                    root,
                    title: row.get(1)?,
                    finding: row.get::<Option<i64>>(2)?.map(FindingId),
                    unproven: true,
                    other_flaws: BTreeSet::new(),
                }),
            };
            entry.unproven &= row.get::<bool>(3)?;
            if let Some(flaw) = row.get::<Option<i64>>(4)? {
                entry.other_flaws.insert(FlawId(flaw));
            }
            Ok(ControlFlow::Continue(()))
        },
    )?;
    Ok(roots)
}
