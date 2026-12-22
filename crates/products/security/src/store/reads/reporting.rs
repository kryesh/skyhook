//! The run's report as its records stand at one moment: the document every format renders.

use std::{collections::BTreeMap, ops::ControlFlow};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use skyhook::db::{Db, enum_column, optional_enum_column, params};
use skyhook::session::ModelUse;
use skyhook_display::identity::SessionId;

use crate::cvss::{AttackRequirements, Cvss40, Severity};
use crate::store::work::synthesis::{self, Uncovered};
use crate::store::*;

use super::{references::References, vector_column};

/// A run's report.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Document {
    pub(crate) format_version: u32,
    pub(crate) run: SessionId,
    /// The name of the directory the run was rooted in.
    pub(crate) target: String,
    /// What the user sent the run's root, each text as sent, in order.
    pub(crate) requests: Vec<String>,
    pub(crate) began: DateTime<Utc>,
    /// When its latest record was made.
    pub(crate) through: DateTime<Utc>,
    /// The models its agents ran on, the one of the most agents first.
    pub(crate) models: Vec<ModelUse>,
    /// Each revision of the target the run recorded that it examines, in order.
    pub(crate) revisions: Vec<Revision>,
    /// The answer to the requests, once the run closed with one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) answer: Option<Answer>,
    /// The lowest severity a scenario is reviewed at.
    pub(crate) threshold: Severity,
    pub(crate) scope: Vec<InScope>,
    /// The paths through the components in scope.
    pub(crate) paths: Vec<ExaminedPath>,
    /// The deployment premises.
    pub(crate) assumptions: Vec<Assumption>,
    /// The roots with a scenario that is established.
    pub(crate) findings: Vec<Finding>,
    /// The roots whose reviewed scenarios all wait on an open question.
    pub(crate) not_established: Vec<Finding>,
    /// The flaws scenarios of several findings hold.
    pub(crate) shared: Vec<Shared>,
    pub(crate) ruled_out: Vec<RuledOut>,
    /// The scenarios a review found do not work, the most severe first.
    pub(crate) disproved: Vec<Disproved>,
    pub(crate) unexamined: Unexamined,
    /// The confirmed flaws no finding holds, those in the most severe scenarios first.
    pub(crate) other_defects: Vec<OtherDefect>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Revision {
    pub(crate) recorded: DateTime<Utc>,
    pub(crate) revision: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Answer {
    pub(crate) recorded: DateTime<Utc>,
    pub(crate) answer: String,
    /// Nothing was recorded after it.
    pub(crate) current: bool,
}

/// A component in the run's scope, with the paths that step through it.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct InScope {
    pub(crate) id: ComponentId,
    pub(crate) title: String,
    pub(crate) paths: u64,
    /// Those of them swept.
    pub(crate) swept: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct ExaminedPath {
    pub(crate) id: PathId,
    pub(crate) title: String,
    pub(crate) body: String,
    /// The component its first step is in.
    pub(crate) component: String,
    /// It was read to its end.
    pub(crate) read: bool,
}

/// A deployment premise, as the run took it.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Assumption {
    #[serde(flatten)]
    pub(crate) premise: PremiseRef,
    pub(crate) body: String,
    /// Why it stands as it does, one left open included.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) reason: Option<String>,
}

/// A root flaw with the scenarios its review left standing, the one it is headed by first.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Finding {
    pub(crate) id: FlawId,
    /// Its write-up's, or without one its heading scenario's.
    pub(crate) title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) cwe: Option<u32>,
    pub(crate) location: Location,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) write_up: Option<WriteUp>,
    pub(crate) scenarios: Vec<ReportedScenario>,
}

/// What a report agent wrote of a finding.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct WriteUp {
    pub(crate) summary: String,
    pub(crate) affected: String,
    pub(crate) cause: String,
    pub(crate) reproduction: String,
    pub(crate) fix: String,
    pub(crate) not_shown: String,
    /// It covers the finding's scenarios as they stand.
    pub(crate) current: bool,
}

/// How far a reviewed scenario is established.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Evidence {
    /// A test carried the attack out.
    Demonstrated,
    /// Its review found it works, and no test has shown it.
    Reviewed,
    /// Its review found a premise it needs undecided.
    NotEstablished,
}

/// A reviewed scenario: an attack, and what it rests on.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct ReportedScenario {
    pub(crate) id: CandidateId,
    pub(crate) title: String,
    pub(crate) body: String,
    pub(crate) evidence: Evidence,
    /// What it rests on has changed since its review, which is owed again: the rest is as the last
    /// one left it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) reopened: bool,
    pub(crate) vector: Cvss40,
    pub(crate) severity: Severity,
    pub(crate) score: f64,
    /// The paths it performs, in order: the attacker starts at the first.
    pub(crate) paths: Vec<PathRef>,
    /// Its flaws from the root.
    pub(crate) chain: Vec<FlawSite>,
    /// The premises its paths and flaws need. One undecided is a condition an established
    /// scenario holds under, and the open question of one that is not.
    pub(crate) premises: Vec<PremiseRef>,
    /// Its score counts a condition of the deployment that none of `premises` names.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) unrecorded_condition: bool,
    /// Its review's reasoning.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) review: Option<String>,
    /// Nothing where no test ran.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) tested: Option<Tested>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct PathRef {
    pub(crate) id: PathId,
    pub(crate) title: String,
}

/// A flaw and where it is.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct FlawSite {
    pub(crate) id: FlawId,
    pub(crate) title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) cwe: Option<u32>,
    pub(crate) location: Location,
}

/// What the tests of a scenario came to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Tested {
    /// They carried it out.
    Confirmed,
    /// They could not.
    Failed,
    /// They showed some of it, or it has changed since.
    Partly,
}

/// A flaw several findings' scenarios hold.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Shared {
    #[serde(flatten)]
    pub(crate) flaw: FlawSite,
    pub(crate) findings: Vec<FlawId>,
}

/// A scenario the deployment premises listed with it exclude, each failing.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct RuledOut {
    pub(crate) id: CandidateId,
    pub(crate) title: String,
    pub(crate) body: String,
    /// Its score, had it been reviewed before a premise of it failed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) severity: Option<Severity>,
    pub(crate) premises: Vec<PremiseRef>,
}

/// A scenario standing disproved.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Disproved {
    pub(crate) id: CandidateId,
    pub(crate) title: String,
    pub(crate) body: String,
    /// As it would be if the scenario worked.
    pub(crate) severity: Severity,
    /// Its review's reasoning.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) review: Option<String>,
}

/// What the run has not examined, or not to its end.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Unexamined {
    /// Per phase, the subjects still owing it, whether or not a task has begun on them.
    pub(crate) left: BTreeMap<Phase, u64>,
    /// What two tasks tried without settling it.
    pub(crate) exhausted: Vec<Tried>,
    /// The phases the session's modes cannot work, which owe nothing.
    pub(crate) unworkable: Vec<Phase>,
    /// The deployment premises for the user to answer.
    pub(crate) asked: Vec<Asked>,
    /// The interfaces no environment serves.
    pub(crate) uncovered: Vec<Uncovered>,
    /// How many suspected flaws no finding holds: nobody confirmed or refuted them.
    pub(crate) suspected: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Tried {
    pub(crate) phase: Phase,
    pub(crate) id: NodeId,
    pub(crate) title: String,
}

/// A confirmed flaw no finding holds.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct OtherDefect {
    #[serde(flatten)]
    pub(crate) flaw: FlawSite,
    /// What is wrong, as recorded.
    pub(crate) body: String,
    /// How it was confirmed, as the judgement that stands noted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) confirmation: Option<String>,
    /// The scenarios holding it, the most severe first.
    pub(crate) scenarios: Vec<Holding>,
    /// Its chain is owed: an attack from it is still to be looked for, first or again.
    pub(crate) chain_owed: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Holding {
    pub(crate) id: CandidateId,
    pub(crate) title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) severity: Option<Severity>,
    /// As its last review left it, but shortlisted while a disproof's is owed again.
    pub(crate) status: Status,
}

/// What a finding is listed under, in the order the report lists them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Group {
    Demonstrated,
    Reviewed,
    Conditional,
    NotEstablished,
}

impl ReportedScenario {
    /// The premises left undecided.
    pub(crate) fn open(&self) -> impl Iterator<Item = &PremiseRef> {
        self.premises
            .iter()
            .filter(|premise| premise.status == PremiseStatus::Undecided)
    }

    pub(crate) fn group(&self) -> Group {
        match self.evidence {
            Evidence::NotEstablished => Group::NotEstablished,
            _ if self.open().next().is_some() => Group::Conditional,
            Evidence::Demonstrated => Group::Demonstrated,
            Evidence::Reviewed => Group::Reviewed,
        }
    }

    /// Those standing on the most first, a demonstrated conditional one before a reviewed one,
    /// each part the most severe first.
    fn order(&self) -> (Group, Evidence, std::cmp::Reverse<u32>, CandidateId) {
        // A score has one decimal.
        let score = (self.score * 10.0).round() as u32;
        (
            self.group(),
            self.evidence,
            std::cmp::Reverse(score),
            self.id,
        )
    }
}

impl Finding {
    /// The scenario it is headed by.
    pub(crate) fn heading(&self) -> &ReportedScenario {
        &self.scenarios[0]
    }

    /// Its most severe established scenario, where that scores above the one heading it.
    pub(crate) fn higher(&self) -> Option<&ReportedScenario> {
        (self.scenarios.iter())
            .filter(|scenario| scenario.evidence != Evidence::NotEstablished)
            .max_by(|a, b| a.score.total_cmp(&b.score))
            .filter(|scenario| scenario.score > self.heading().score)
    }
}

impl Document {
    /// Every text an agent wrote for the run's records.
    fn each_text(&mut self, mut visit: impl FnMut(&mut String)) {
        for of in &mut self.revisions {
            visit(&mut of.revision);
        }
        if let Some(of) = &mut self.answer {
            visit(&mut of.answer);
        }
        for of in &mut self.scope {
            visit(&mut of.title);
        }
        for of in &mut self.paths {
            [&mut of.title, &mut of.body, &mut of.component]
                .into_iter()
                .for_each(&mut visit);
        }
        for of in &mut self.assumptions {
            visit(&mut of.premise.title);
            visit(&mut of.body);
            of.reason.iter_mut().for_each(&mut visit);
        }
        for finding in self.findings.iter_mut().chain(&mut self.not_established) {
            visit(&mut finding.title);
            if let Some(of) = &mut finding.write_up {
                [
                    &mut of.summary,
                    &mut of.affected,
                    &mut of.cause,
                    &mut of.reproduction,
                    &mut of.fix,
                    &mut of.not_shown,
                ]
                .into_iter()
                .for_each(&mut visit);
            }
            for of in &mut finding.scenarios {
                visit(&mut of.title);
                visit(&mut of.body);
                of.review.iter_mut().for_each(&mut visit);
                of.paths.iter_mut().for_each(|of| visit(&mut of.title));
                of.chain.iter_mut().for_each(|of| visit(&mut of.title));
                of.premises.iter_mut().for_each(|of| visit(&mut of.title));
            }
        }
        for of in &mut self.shared {
            visit(&mut of.flaw.title);
        }
        for of in &mut self.ruled_out {
            visit(&mut of.title);
            visit(&mut of.body);
            of.premises.iter_mut().for_each(|of| visit(&mut of.title));
        }
        for of in &mut self.disproved {
            visit(&mut of.title);
            visit(&mut of.body);
            of.review.iter_mut().for_each(&mut visit);
        }
        for of in &mut self.unexamined.exhausted {
            visit(&mut of.title);
        }
        for of in &mut self.unexamined.asked {
            visit(&mut of.title);
        }
        for of in &mut self.other_defects {
            visit(&mut of.flaw.title);
            visit(&mut of.body);
            of.confirmation.iter_mut().for_each(&mut visit);
            of.scenarios.iter_mut().for_each(|of| visit(&mut of.title));
        }
    }

    /// Where each of its flaws is.
    fn each_location(&mut self, mut visit: impl FnMut(&mut Location)) {
        for finding in self.findings.iter_mut().chain(&mut self.not_established) {
            visit(&mut finding.location);
            for flaw in finding.scenarios.iter_mut().flat_map(|of| &mut of.chain) {
                visit(&mut flaw.location);
            }
        }
        let shared = self.shared.iter_mut().map(|of| &mut of.flaw);
        let apart = self.other_defects.iter_mut().map(|of| &mut of.flaw);
        shared
            .chain(apart)
            .for_each(|flaw| visit(&mut flaw.location));
    }
}

/// The findings, then the roots with nothing established, each in the order they are listed.
fn findings(db: &Db) -> Result<(Vec<Finding>, Vec<Finding>)> {
    let mut roots = BTreeMap::<FlawId, Vec<ReportedScenario>>::new();
    db.scan(
        concat!(
            "SELECT s.root,s.candidate,n.title,n.body,s.vector,s.standing,s.demonstrated,e.note,\
             s.stale FROM candidate_state s JOIN node n ON n.id=s.candidate LEFT JOIN event e ON \
             e.id=s.reviewed WHERE ",
            crate::store::ledger::views::scenarios!("s.standing")
        ),
        Vec::new(),
        |row| -> Result<_> {
            let vector = vector_column(row, 4)?;
            let evidence = match (enum_column(row, 5)?, row.get(6)?) {
                (Status::Unproven, _) => Evidence::NotEstablished,
                (_, true) => Evidence::Demonstrated,
                (_, false) => Evidence::Reviewed,
            };
            roots
                .entry(FlawId(row.get(0)?))
                .or_default()
                .push(ReportedScenario {
                    id: CandidateId(row.get(1)?),
                    title: row.get(2)?,
                    body: row.get(3)?,
                    evidence,
                    reopened: row.get(8)?,
                    vector,
                    severity: vector.severity(),
                    score: vector.score(),
                    paths: Vec::new(),
                    chain: Vec::new(),
                    premises: Vec::new(),
                    unrecorded_condition: false,
                    review: row.get(7)?,
                    tested: None,
                });
            Ok(ControlFlow::Continue(()))
        },
    )?;
    let ids = roots.values().flatten().map(|scenario| scenario.id);
    let mut premises = super::chain_premises(db, ids)?;
    let mut findings = Vec::new();
    for (root, mut scenarios) in roots {
        for scenario in &mut scenarios {
            scenario.premises = premises.remove(&scenario.id).unwrap_or_default();
            scenario.unrecorded_condition = scenario.vector.attack_requirements
                == AttackRequirements::Present
                && !(scenario.premises.iter()).any(|premise| {
                    premise.scope == PremiseScope::Deployment
                        || premise.status == PremiseStatus::Undecided
                });
            scenario.paths = paths(db, scenario.id)?;
            scenario.chain = chain(db, scenario.id)?;
            scenario.tested = tested(db, scenario.id)?;
        }
        scenarios.sort_by_key(ReportedScenario::order);
        findings.push(finding(db, root, scenarios)?);
    }
    findings.sort_by_key(|finding| finding.heading().order());
    Ok(findings
        .into_iter()
        .partition(|finding| finding.heading().evidence != Evidence::NotEstablished))
}

fn finding(db: &Db, root: FlawId, scenarios: Vec<ReportedScenario>) -> Result<Finding> {
    let written = optional(
        db,
        concat!(
            "SELECT n.title,n.body,f.affected,f.cause,f.reproduction,f.fix,f.not_shown,",
            crate::store::work::queues::current_finding!("f.node"),
            " FROM finding f JOIN node n ON n.id=f.node WHERE f.root=?1"
        ),
        params![root],
        |row| {
            let write_up = WriteUp {
                summary: row.get(1)?,
                affected: row.get(2)?,
                cause: row.get(3)?,
                reproduction: row.get(4)?,
                fix: row.get(5)?,
                not_shown: row.get(6)?,
                current: row.get(7)?,
            };
            Ok((row.get(0)?, write_up))
        },
    )?;
    let (title, write_up) = match written {
        Some((title, write_up)) => (title, Some(write_up)),
        None => (scenarios[0].title.clone(), None),
    };
    let FlawSite { cwe, location, .. } = scenarios[0].chain[0].clone();
    Ok(Finding {
        id: root,
        title,
        cwe,
        location,
        write_up,
        scenarios,
    })
}

fn paths(db: &Db, candidate: CandidateId) -> Result<Vec<PathRef>> {
    rows(
        db,
        "SELECT a.path,n.title FROM candidate_action a JOIN node n ON n.id=a.path WHERE \
         a.candidate=?1 ORDER BY a.position",
        params![candidate],
        |row| {
            Ok(PathRef {
                id: PathId(row.get(0)?),
                title: row.get(1)?,
            })
        },
    )
}

fn chain(db: &Db, candidate: CandidateId) -> Result<Vec<FlawSite>> {
    rows(
        db,
        concat!(
            "SELECT f.node,n.title,f.cwe,",
            location_columns!(),
            " FROM candidate_flaw cf JOIN flaw f ON f.node=cf.flaw JOIN node n ON n.id=f.node",
            location_joins!("f.location"),
            " WHERE cf.candidate=?1 ORDER BY cf.position"
        ),
        params![candidate],
        flaw_site,
    )
}

/// A flaw's id, title and CWE, then its [`location_columns`].
fn flaw_site(row: &libsql::Row) -> Result<FlawSite> {
    Ok(FlawSite {
        id: FlawId(row.get(0)?),
        title: row.get(1)?,
        cwe: row.get(2)?,
        location: located(row, 3)?,
    })
}

fn tested(db: &Db, candidate: CandidateId) -> Result<Option<Tested>> {
    stored(
        db,
        concat!(
            "SELECT (SELECT result FROM test WHERE id=",
            crate::store::ledger::facts::settling_test!("?1"),
            "),EXISTS(SELECT 1 FROM test t WHERE t.candidate=?1 AND (t.result='confirmed' OR \
             EXISTS(SELECT 1 FROM test_artifact a WHERE a.test=t.id)))"
        ),
        params![candidate],
        |row| {
            Ok(match optional_enum_column(row, 0)? {
                Some(TestResult::Confirmed) => Some(Tested::Confirmed),
                Some(TestResult::Failed) => Some(Tested::Failed),
                Some(TestResult::Unavailable) | None => {
                    row.get::<bool>(1)?.then_some(Tested::Partly)
                }
            })
        },
    )
}

/// The flaws established scenarios of more than one of `findings` hold.
fn shared(findings: &[Finding]) -> Vec<Shared> {
    let mut holding = BTreeMap::<FlawId, Shared>::new();
    for finding in findings {
        let established = (finding.scenarios.iter())
            .filter(|scenario| scenario.evidence != Evidence::NotEstablished);
        for flaw in established.flat_map(|scenario| &scenario.chain) {
            let shared = holding.entry(flaw.id).or_insert_with(|| Shared {
                flaw: flaw.clone(),
                findings: Vec::new(),
            });
            if !shared.findings.contains(&finding.id) {
                shared.findings.push(finding.id);
            }
        }
    }
    holding
        .into_values()
        .filter(|shared| shared.findings.len() > 1)
        .collect()
}

fn scope(db: &Db) -> Result<Vec<InScope>> {
    rows(
        db,
        concat!(
            "SELECT c.node,n.title,count(DISTINCT p.node),count(DISTINCT p.node) FILTER (WHERE \
             p.status='swept') FROM (SELECT c.node",
            crate::store::work::scope::scoped_components!(),
            ") c JOIN node n ON n.id=c.node LEFT JOIN path_step s ON s.component=c.node LEFT JOIN \
             (path p JOIN node pn ON pn.id=p.node AND pn.merged_into IS NULL) ON p.node=s.path \
             AND p.status!='retracted' GROUP BY c.node ORDER BY n.title,c.node"
        ),
        Vec::new(),
        |row| {
            Ok(InScope {
                id: ComponentId(row.get(0)?),
                title: row.get(1)?,
                paths: row.get(2)?,
                swept: row.get(3)?,
            })
        },
    )
}

fn examined_paths(db: &Db) -> Result<Vec<ExaminedPath>> {
    rows(
        db,
        concat!(
            "SELECT p.node,n.title,n.body,(SELECT sn.title FROM path_step f JOIN node sn ON \
             sn.id=f.component WHERE f.path=p.node ORDER BY f.position LIMIT 1),p.status='swept' \
             FROM path p JOIN node n ON n.id=p.node WHERE p.status!='retracted' AND n.merged_into \
             IS NULL AND p.node IN (SELECT s.path FROM path_step s WHERE s.component IN (SELECT \
             c.node",
            crate::store::work::scope::scoped_components!(),
            ")) ORDER BY n.title,p.node"
        ),
        Vec::new(),
        |row| {
            Ok(ExaminedPath {
                id: PathId(row.get(0)?),
                title: row.get(1)?,
                body: row.get(2)?,
                component: row.get(3)?,
                read: row.get(4)?,
            })
        },
    )
}

fn assumptions(db: &Db) -> Result<Vec<Assumption>> {
    rows(
        db,
        "SELECT p.node,n.title,p.scope,p.status,n.body,e.note FROM premise_standing p JOIN node n \
         ON n.id=p.node LEFT JOIN event e ON e.id=p.decided AND (p.status!='undecided' OR \
         p.left_open) WHERE p.scope='deployment' AND n.merged_into IS NULL ORDER BY p.node",
        Vec::new(),
        |row| {
            Ok(Assumption {
                premise: super::premise_ref(row)?,
                body: row.get(4)?,
                reason: row.get(5)?,
            })
        },
    )
}

/// The scenarios standing excluded, the most severe first.
fn ruled_out(db: &Db) -> Result<Vec<RuledOut>> {
    let mut scenarios = rows(
        db,
        "SELECT s.candidate,n.title,s.severity,n.body FROM candidate_state s JOIN node n ON \
         n.id=s.candidate WHERE s.state='excluded' AND s.merged_into IS NULL ORDER BY s.rank \
         DESC,s.candidate",
        Vec::new(),
        |row| {
            Ok(RuledOut {
                id: CandidateId(row.get(0)?),
                title: row.get(1)?,
                severity: optional_enum_column(row, 2)?,
                body: row.get(3)?,
                premises: Vec::new(),
            })
        },
    )?;
    let mut premises = super::chain_premises(db, scenarios.iter().map(|scenario| scenario.id))?;
    for scenario in &mut scenarios {
        scenario.premises = premises.remove(&scenario.id).unwrap_or_default();
        (scenario.premises).retain(|premise| {
            premise.scope == PremiseScope::Deployment && premise.status == PremiseStatus::Fails
        });
    }
    Ok(scenarios)
}

fn disproved(db: &Db) -> Result<Vec<Disproved>> {
    rows(
        db,
        "SELECT s.candidate,n.title,n.body,s.severity,e.note FROM candidate_state s JOIN node n ON \
         n.id=s.candidate LEFT JOIN event e ON e.id=s.reviewed WHERE s.state='disproved' AND \
         s.merged_into IS NULL ORDER BY s.rank DESC,s.candidate",
        Vec::new(),
        |row| {
            Ok(Disproved {
                id: CandidateId(row.get(0)?),
                title: row.get(1)?,
                body: row.get(2)?,
                severity: enum_column(row, 3)?,
                review: row.get(4)?,
            })
        },
    )
}

/// Scenario `s` of `candidate_state` heads or joins a finding.
macro_rules! established {
    () => {
        "s.standing IN ('validated','noted','conditional')"
    };
}

/// The live flaws, as `f`, standing at the status bound as `?1` that no established scenario
/// holds.
macro_rules! unreported {
    ($joins:expr) => {
        concat!(
            " FROM flaw_standing f JOIN node n ON n.id=f.node",
            $joins,
            " WHERE f.status=?1 AND n.merged_into IS NULL AND NOT EXISTS (SELECT 1 FROM \
             candidate_flaw cf JOIN candidate_state s ON s.candidate=cf.candidate WHERE \
             cf.flaw=f.node AND ",
            established!(),
            ")"
        )
    };
}

fn unexamined(db: &Db) -> Result<Unexamined> {
    let work = synthesis::synthesis(db, &queues::Spent::default())?.0;
    let mut left = work.owed;
    for (phase, running) in work.running {
        *left.entry(phase).or_default() += running;
    }
    left.retain(|_, subjects| *subjects > 0);
    let workable: Vec<Phase> = rows(db, "SELECT phase FROM run_phase", Vec::new(), |row| {
        Ok(enum_column(row, 0)?)
    })?;
    Ok(Unexamined {
        left,
        exhausted: (work.exhausted.into_iter())
            .map(|tried| Tried {
                phase: tried.phase,
                id: tried.node,
                title: tried.title,
            })
            .collect(),
        unworkable: (Phase::ALL.into_iter())
            .filter(|phase| !workable.contains(phase))
            .collect(),
        asked: work.asked,
        uncovered: work.uncovered,
        suspected: count(
            db,
            concat!("SELECT count(*)", unreported!("")),
            params![FlawStatus::Suspected],
        )?,
    })
}

fn other_defects(db: &Db) -> Result<Vec<OtherDefect>> {
    let mut defects = rows(
        db,
        concat!(
            "SELECT f.node,n.title,f.cwe,",
            location_columns!(),
            ",n.body,e.note,",
            queues::owing!("chain", "f.node"),
            unreported!(concat!(
                " JOIN event e ON e.id=f.judged",
                location_joins!("f.location")
            )),
            " ORDER BY f.node"
        ),
        params![FlawStatus::Confirmed],
        |row| {
            Ok(OtherDefect {
                flaw: flaw_site(row)?,
                body: row.get(14)?,
                confirmation: row.get(15)?,
                scenarios: Vec::new(),
                chain_owed: row.get(16)?,
            })
        },
    )?;
    let ids: Vec<_> = defects.iter().map(|defect| defect.flaw.id).collect();
    let mut holding = BTreeMap::<FlawId, Vec<Holding>>::new();
    db.scan(
        "SELECT cf.flaw,s.candidate,n.title,s.severity,CASE WHEN s.standing='disproved' AND s.stale \
         THEN 'shortlisted' ELSE s.standing END FROM json_each(?1) j CROSS JOIN candidate_flaw cf \
         ON cf.flaw=j.value CROSS JOIN candidate_state s ON s.candidate=cf.candidate JOIN node n \
         ON n.id=s.candidate WHERE s.merged_into IS NULL ORDER BY s.rank DESC,s.candidate",
        params![json_list(&ids)?],
        |row| -> Result<_> {
            (holding.entry(FlawId(row.get(0)?)).or_default()).push(Holding {
                id: CandidateId(row.get(1)?),
                title: row.get(2)?,
                severity: skyhook::db::optional_enum_column(row, 3)?,
                status: enum_column(row, 4)?,
            });
            Ok(ControlFlow::Continue(()))
        },
    )?;
    for defect in &mut defects {
        defect.scenarios = holding.remove(&defect.flaw.id).unwrap_or_default();
    }
    defects.sort_by_key(|defect| {
        let severest = defect
            .scenarios
            .first()
            .and_then(|holding| holding.severity);
        std::cmp::Reverse(severest)
    });
    Ok(defects)
}

/// The directory the run's root works in.
fn workspace(db: &Db) -> Result<String> {
    stored(
        db,
        "SELECT s.location_workspace FROM agent_start s JOIN entry e ON e.seq=s.entry JOIN agent \
         a ON a.id=e.agent WHERE a.parent IS NULL",
        Vec::new(),
        |row| Ok(row.get(0)?),
    )
}

fn revisions(db: &Db) -> Result<Vec<Revision>> {
    rows(
        db,
        "SELECT min(at),note FROM event WHERE kind=?1 GROUP BY note ORDER BY min(id)",
        params![EventKind::Examined],
        |row| {
            Ok(Revision {
                recorded: time(row.get(0)?)?,
                revision: row.get(1)?,
            })
        },
    )
}

fn answer(db: &Db) -> Result<Option<Answer>> {
    optional(
        db,
        "SELECT at,note,id=(SELECT max(id) FROM event) FROM event WHERE kind=?1 ORDER BY id DESC \
         LIMIT 1",
        params![EventKind::Answered],
        |row| {
            Ok(Answer {
                recorded: time(row.get(0)?)?,
                answer: row.get(1)?,
                current: row.get(2)?,
            })
        },
    )
}

impl Store {
    /// The run's report, read at once.
    pub(crate) fn document(&self) -> Result<Document> {
        self.read(|db| {
            let run = runs::run(db)?;
            let through = stored(db, "SELECT max(at) FROM event", Vec::new(), |row| {
                row.get::<Option<i64>>(0)?.map(time).transpose()
            })?;
            let (findings, not_established) = findings(db)?;
            let workspace = workspace(db)?;
            let name = (workspace.rsplit(['/', '\\'])).find(|part| !part.is_empty());
            let target = name.unwrap_or(&workspace).to_owned();
            let mut document = Document {
                format_version: 1,
                run: run.id,
                target: target.clone(),
                requests: skyhook::session::prompts(db)?,
                began: run.created,
                through: through.unwrap_or(run.created),
                models: skyhook::session::models(db)?,
                revisions: revisions(db)?,
                answer: answer(db)?,
                threshold: run.options.threshold,
                scope: scope(db)?,
                paths: examined_paths(db)?,
                assumptions: assumptions(db)?,
                shared: shared(&findings),
                findings,
                not_established,
                ruled_out: ruled_out(db)?,
                disproved: disproved(db)?,
                unexamined: unexamined(db)?,
                other_defects: other_defects(db)?,
            };
            let references = References::of(db, workspace, target)?;
            document.each_text(|text| *text = references.spelled(text));
            document.each_location(|location| references.place(location));
            Ok(document)
        })
    }

    /// How many findings its report lists.
    pub(crate) fn findings(&self) -> Result<u64> {
        self.read(|db| {
            count(
                db,
                concat!(
                    "SELECT count(DISTINCT s.root) FROM candidate_state s WHERE ",
                    established!()
                ),
                Vec::new(),
            )
        })
    }
}
