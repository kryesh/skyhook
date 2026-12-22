//! A run's report as its reader gets it: the store's [`Document`] in Markdown or as JSON.
//! What the renderers say of its facts is here, so they use one word for one thing.

mod export;
mod html;
mod markdown;
mod prose;

pub use export::ExportError;

use std::fmt::Write as _;

use skyhook_display::provider::model::Effort;

use crate::{
    cvss::Severity,
    store::{
        Answer, Assumption, CandidateId, Document, Evidence, Finding, FlawId, Group, OtherDefect,
        Phase, PremiseId, PremiseRef, PremiseScope, PremiseStatus, ReportedScenario, Status,
        Tested, WriteUp,
    },
};

/// A run's report, from the document its product answers a host's
/// [`report`](skyhook::product::Product::report) with.
pub struct Report(Document);

impl std::str::FromStr for Report {
    type Err = serde_json::Error;

    fn from_str(document: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str(document).map(Self)
    }
}

impl Report {
    /// The whole report as one Markdown document.
    pub fn markdown(&self) -> String {
        markdown::report(&self.0)
    }

    /// Everything the report states, for programs.
    pub fn json(&self) -> String {
        let mut json = serde_json::to_string_pretty(&self.0).expect("the document is plain data");
        json.push('\n');
        json
    }
}

/// Something a scenario needs beside its attacker.
enum Need<'a> {
    /// Nobody has said whether it is true of the deployment.
    Open(&'a PremiseRef),
    /// It is taken as true of the deployment.
    Met(&'a PremiseRef),
    /// Its score counts a condition no record names.
    Unrecorded,
}

fn needs(scenario: &ReportedScenario) -> Vec<Need<'_>> {
    let met = (scenario.premises.iter()).filter(|premise| {
        premise.scope == PremiseScope::Deployment && premise.status == PremiseStatus::Holds
    });
    (scenario.open().map(Need::Open))
        .chain(met.map(Need::Met))
        .chain(scenario.unrecorded_condition.then_some(Need::Unrecorded))
        .collect()
}

const UNRECORDED: &str = "Unnamed condition";

const UNREVISED: &str = "Not recorded";
const UNANSWERED: &str = "No answer has been recorded.";

/// Explain why the answer may not reflect the latest results.
fn superseded(answer: &Answer) -> String {
    let recorded = moment(answer.recorded);
    format!("This answer is outdated. The run continued after {recorded}.")
}

const OUTDATED: &str = "This write-up is outdated. The scenarios below are current.";
const CHANGED: &str =
    "This finding needs another review because the underlying information changed.";

/// Explain why this write-up may be out of date.
fn outrun(finding: &Finding, write_up: &WriteUp) -> Option<&'static str> {
    if finding.heading().reopened {
        Some(CHANGED)
    } else {
        (!write_up.current).then_some(OUTDATED)
    }
}

const REOPENED: &str = "Needs another review";
const UNWRITTEN: &str = "No write-up yet.";

/// `High 8.7`.
fn score(scenario: &ReportedScenario) -> String {
    format!("{} {:.1}", severity(scenario.severity), scenario.score)
}

fn severity(severity: Severity) -> &'static str {
    match severity {
        Severity::None => "None",
        Severity::Low => "Low",
        Severity::Medium => "Medium",
        Severity::High => "High",
        Severity::Critical => "Critical",
    }
}

/// What shows that `scenario` works.
fn evidence(scenario: &ReportedScenario) -> &'static str {
    match scenario.evidence {
        Evidence::NotEstablished => UNCONFIRMED,
        Evidence::Demonstrated => "Demonstrated",
        Evidence::Reviewed => match scenario.tested {
            Some(Tested::Confirmed) => "Reviewed, test disputed",
            Some(Tested::Failed) => "Reviewed, not reproduced",
            Some(Tested::Partly) => "Reviewed, partly tested",
            None => "Reviewed, untested",
        },
    }
}

/// [`evidence`], of a scenario of any test.
fn shown_by(evidence: Evidence) -> &'static str {
    match evidence {
        Evidence::Demonstrated => "Demonstrated",
        Evidence::Reviewed => "Reviewed",
        Evidence::NotEstablished => UNCONFIRMED,
    }
}

/// Beside the evidence of a scenario that holds only under one.
const CONDITIONAL: &str = "Conditional";
const UNCONFIRMED: &str = "Unconfirmed";

/// The heading a report lists findings under.
fn listed_as(group: Group) -> &'static str {
    match group {
        Group::Demonstrated => "Demonstrated",
        Group::Reviewed => "Reviewed",
        Group::Conditional => CONDITIONAL,
        Group::NotEstablished => UNCONFIRMED,
    }
}

/// What a phase works through: its subject, then what is counted while any is left.
fn subject(phase: Phase) -> (&'static str, &'static str) {
    match phase {
        Phase::Inventory => ("Component", "Components"),
        Phase::Sweep => ("Path", "Paths"),
        Phase::Check => ("State", "States"),
        Phase::Settle => ("Question", "Questions"),
        Phase::Chain => ("Defect", "Defects"),
        Phase::Review => ("Scenario", "Reviews"),
        Phase::Test => ("Scenario", "Tests"),
        Phase::Report => ("Finding", "Write-ups"),
    }
}

/// What became of a scenario holding a defect that is in no finding.
fn became(status: Status) -> &'static str {
    match status {
        Status::Identified => "Not scored",
        Status::BelowThreshold => "Below threshold",
        Status::Shortlisted => "Awaiting review",
        Status::Disproved => "Disproved",
        Status::Excluded => "Out of scope",
        Status::Unproven => UNCONFIRMED,
        Status::Validated | Status::Noted | Status::Conditional => "Reported",
        Status::Merged => "Merged",
    }
}

/// What became of `defect` as a list shows it: of its most severe scenario, or of the search for
/// one.
fn fate(defect: &OtherDefect) -> &'static str {
    match defect.scenarios.first() {
        Some(holding) => became(holding.status),
        None if defect.chain_owed => "No attack found yet",
        None => "No attack found",
    }
}

const DEFECTS: &str = "Other defects";
const SCENARIOS: &str = "Other scenarios";
const ASSUMPTIONS: &str = "Assumptions";
const PATHS: &str = "Paths";
const UNRESOLVED: &str = "Unresolved";

/// A scenario that is in no finding.
struct Other<'a> {
    id: CandidateId,
    title: &'a str,
    body: &'a str,
    /// None for one excluded before it was scored.
    severity: Option<Severity>,
    status: Status,
    premises: Vec<&'a PremiseRef>,
    review: Option<&'a str>,
}

fn others(document: &Document) -> Vec<Other<'_>> {
    let unconfirmed = (document.findings.iter().chain(&document.not_established))
        .flat_map(|root| &root.scenarios)
        .filter(|scenario| scenario.evidence == Evidence::NotEstablished)
        .map(|scenario| Other {
            id: scenario.id,
            title: &scenario.title,
            body: &scenario.body,
            severity: Some(scenario.severity),
            status: Status::Unproven,
            premises: scenario.open().collect(),
            review: scenario.review.as_deref(),
        });
    let excluded = document.ruled_out.iter().map(|scenario| Other {
        id: scenario.id,
        title: &scenario.title,
        body: &scenario.body,
        severity: scenario.severity,
        status: Status::Excluded,
        premises: scenario.premises.iter().collect(),
        review: None,
    });
    let disproved = document.disproved.iter().map(|scenario| Other {
        id: scenario.id,
        title: &scenario.title,
        body: &scenario.body,
        severity: Some(scenario.severity),
        status: Status::Disproved,
        premises: Vec::new(),
        review: scenario.review.as_deref(),
    });
    unconfirmed.chain(excluded).chain(disproved).collect()
}

/// `true`, `false` or neither, of an assumption.
fn taken_as(status: PremiseStatus) -> &'static str {
    match status {
        PremiseStatus::Holds => "True",
        PremiseStatus::Fails => "False",
        PremiseStatus::Undecided => "Unknown",
    }
}

/// The run's assumptions, each with the findings that rest on it, those with any first.
fn assumed(document: &Document) -> Vec<(&Assumption, Vec<FlawId>)> {
    let relying = |premise: PremiseId| {
        let rests =
            |scenario: &ReportedScenario| scenario.premises.iter().any(|of| of.id == premise);
        (document.findings.iter())
            .filter(|finding| finding.scenarios.iter().any(rests))
            .map(|finding| finding.id)
            .collect()
    };
    let mut assumed: Vec<(_, Vec<_>)> = (document.assumptions.iter())
        .map(|assumption| (assumption, relying(assumption.premise.id)))
        .collect();
    assumed.sort_by_key(|(_, findings)| findings.is_empty());
    assumed
}

/// The assumptions the scenarios of `finding` hold under, each once, the undecided ones first.
fn conditions<'a>(document: &'a Document, finding: &Finding) -> Vec<&'a Assumption> {
    let mut conditions: Vec<&Assumption> = Vec::new();
    for need in finding.scenarios.iter().flat_map(needs) {
        let (Need::Open(premise) | Need::Met(premise)) = need else {
            continue;
        };
        if !conditions
            .iter()
            .any(|known| known.premise.id == premise.id)
        {
            conditions.extend(
                (document.assumptions.iter()).find(|stated| stated.premise.id == premise.id),
            );
        }
    }
    conditions.sort_by_key(|of| of.premise.status != PremiseStatus::Undecided);
    conditions
}

/// Whether a path was read.
fn read(read: bool) -> &'static str {
    if read { "Read" } else { "Not read" }
}

/// Something the run could not bring to an end.
struct Unresolved<'a> {
    title: &'a str,
    kind: &'static str,
    status: &'static str,
}

fn unresolved(document: &Document) -> Vec<Unresolved<'_>> {
    let unexamined = &document.unexamined;
    let asked = unexamined.asked.iter().map(|asked| Unresolved {
        title: &asked.title,
        kind: "Question",
        status: "Awaiting answer",
    });
    let tried = unexamined.exhausted.iter().map(|tried| Unresolved {
        title: &tried.title,
        kind: subject(tried.phase).0,
        status: "Inconclusive",
    });
    let unserved = unexamined.uncovered.iter().map(|uncovered| Unresolved {
        title: uncovered.interface.as_str(),
        kind: "Interface",
        status: "No running target",
    });
    asked.chain(tried).chain(unserved).collect()
}

/// The work left of each kind, counted, and that this session cannot do.
fn remaining(document: &Document) -> Vec<(&'static str, String)> {
    let unexamined = &document.unexamined;
    let left = (unexamined.left.iter()).map(|(phase, left)| (subject(*phase).1, left.to_string()));
    let unworkable =
        (unexamined.unworkable.iter()).map(|phase| (subject(*phase).1, "Not available".to_owned()));
    left.chain(unworkable).collect()
}

/// `count` and `noun`, plural but for one.
fn many(count: usize, noun: &str) -> String {
    match count {
        1 => format!("1 {noun}"),
        _ => format!("{count} {noun}s"),
    }
}

/// What the run settled of `premise`.
fn settled(premise: &PremiseRef) -> &'static str {
    match (premise.scope, premise.status) {
        (PremiseScope::Deployment, PremiseStatus::Holds) => "assumed true",
        (PremiseScope::Deployment, PremiseStatus::Fails) => "assumed false",
        (PremiseScope::Deployment, PremiseStatus::Undecided) => "unknown",
        (PremiseScope::Code, PremiseStatus::Holds) => "confirmed",
        (PremiseScope::Code, PremiseStatus::Fails) => "refuted",
        (PremiseScope::Code, PremiseStatus::Undecided) => "unconfirmed",
    }
}

/// The models that did the work, under what they are named: `gpt-6-sol (high)`,
/// with the agents of each where there are several. `esc` sets a model's recorded name.
fn models(document: &Document, esc: impl Fn(&str) -> String) -> Option<(&'static str, String)> {
    let several = document.models.len() > 1;
    let used = document.models.iter().map(|used| {
        let mut words = esc(used.model.as_str());
        match used.reasoning {
            None => {}
            Some(Effort::None | Effort::Off) => words.push_str(" (no reasoning)"),
            Some(effort) => {
                let _ = write!(words, " ({effort})");
            }
        }
        if several {
            let _ = write!(words, ": {}", many(used.agents as usize, "agent"));
        }
        words
    });
    let used = used.collect::<Vec<_>>().join("; ");
    let label = if several { "Models" } else { "Model" };
    (!used.is_empty()).then_some((label, used))
}

fn moment(at: chrono::DateTime<chrono::Utc>) -> String {
    at.format("%Y-%m-%d %H:%M UTC").to_string()
}

#[cfg(test)]
mod tests {
    use skyhook::session::ModelUse;
    use skyhook_display::identity::AgentId;

    use super::*;
    use crate::store::{
        Begin, Edge, FlawStatus, Listed, PremiseId, Store, TestResult, Verdict,
        tests::{
            self, HIGH, Scenario, candidate, decide, fixture, judge, path, premise, revalidate,
            review_at, scenario, sweep, test, text, validated, write_up,
        },
    };

    /// Assessed below the fixture run's threshold.
    const MEDIUM: &str = "CVSS:4.0/AV:L/AC:L/AT:N/PR:N/UI:A/VC:L/VI:N/VA:N/SC:N/SI:N/SA:N";
    /// Assessed at the fixture run's threshold, less severe than `HIGH`.
    const LOCAL: &str = "CVSS:4.0/AV:L/AC:L/AT:N/PR:N/UI:N/VC:H/VI:H/VA:H/SC:N/SI:N/SA:N";
    /// As `HIGH`, counting a condition of the deployment.
    const GIVEN: &str = "CVSS:4.0/AV:N/AC:L/AT:P/PR:N/UI:N/VC:H/VI:H/VA:H/SC:N/SI:N/SA:N";

    /// `store`'s report, read from the JSON a host is answered.
    fn report(store: &Store) -> Report {
        let document = serde_json::to_string(&store.document().unwrap()).unwrap();
        document.parse().unwrap()
    }

    /// The page at `path` of `report` as a directory.
    fn page(report: &Report, path: &str) -> String {
        let page = html::pages(&report.0).find(|(at, _)| at == path);
        page.expect("the report has the page").1
    }

    /// A deployment premise `scenario`'s flaw needs, left as the user answers `status`.
    fn condition(
        store: &Store,
        actor: &AgentId,
        scenario: &Scenario,
        status: PremiseStatus,
    ) -> PremiseId {
        let id = premise(store, actor, PremiseScope::Deployment);
        let rests = Edge::FlawPremise {
            flaw: scenario.flaw,
            premise: id,
        };
        store.relink(actor, &[rests], &[]).unwrap();
        let answer = crate::store::StatusChange::Premise { id, status };
        store.set_status(actor, answer, &text("answered")).unwrap();
        id
    }

    /// The findings under `heading` in `markdown`, as their table's rows.
    fn listed<'a>(markdown: &'a str, heading: &str) -> Vec<&'a str> {
        let (_, after) = markdown.split_once(heading).unwrap_or_default();
        let under = after.split("\n#").next().unwrap();
        let rows = under.lines().filter(|line| line.starts_with("| "));
        rows.skip(2).collect()
    }

    /// A finding is reported once its review validates it, before anyone writes it up, moves to
    /// the demonstrated once a test shows it, and keeps a write-up its scenarios have outrun,
    /// which says so. Owed another review it stays as the last one left it, marked, until what it
    /// rests on contradicts it.
    #[test]
    fn a_finding_is_reported_from_its_review_on() {
        let (_session, store, actor) = fixture();
        let found = scenario(&store, &actor, "parser");
        sweep(&store, found.path);
        assert!(report(&store).markdown().contains("No finding"));
        review_at(&store, found.candidate, HIGH, Verdict::Validated);
        let markdown = report(&store).markdown();
        let row = "| 1 | overflow | Reviewed, untested | Remote, no account |  | Critical 9.3 |";
        assert_eq!(listed(&markdown, "### Reviewed"), [row]);
        assert!(
            markdown.contains(UNWRITTEN) && markdown.contains("> reviewed"),
            "{markdown}"
        );
        assert_eq!(store.findings().unwrap(), 1);

        test(&store, &actor, found.candidate, TestResult::Confirmed);
        write_up(&store, &actor, found.flaw, "Unchecked size in the parser");
        let markdown = report(&store).markdown();
        let row = (row.replace("overflow", "Unchecked size in the parser"))
            .replace("Reviewed, untested", "Demonstrated");
        assert_eq!(listed(&markdown, "### Demonstrated"), [row]);
        assert!(
            markdown.contains("### Fix\n\ncheck the length"),
            "{markdown}"
        );
        assert!(!markdown.contains(OUTDATED) && !markdown.contains(UNWRITTEN));
        revalidate(&store, found.candidate);
        let markdown = report(&store).markdown();
        assert!(markdown.contains(OUTDATED), "{markdown}");
        assert!(
            markdown.contains("### Fix\n\ncheck the length"),
            "{markdown}"
        );

        condition(&store, &actor, &found, PremiseStatus::Undecided);
        review_at(&store, found.candidate, GIVEN, Verdict::Unproven);
        assert!(!report(&store).markdown().contains(CHANGED));
        condition(&store, &actor, &found, PremiseStatus::Undecided);
        let markdown = report(&store).markdown();
        assert!(markdown.contains(CHANGED), "{markdown}");
        assert!(
            listed(&markdown, "### Conditional")[0].contains("; needs another review |"),
            "{markdown}"
        );
        judge(&store, found.flaw, FlawStatus::Refuted);
        assert_eq!(store.findings().unwrap(), 0);
        assert!(report(&store).markdown().contains("No finding"));
    }

    /// A finding holding only under a premise nobody decided is listed apart, however severe or
    /// demonstrated, those demonstrated first, with that condition beside its score. A premise the
    /// user affirmed is named as needed, and a condition only the score counts is said to be
    /// unnamed.
    #[test]
    fn a_score_names_the_condition_it_assumes() {
        let (_session, store, actor) = fixture();
        let needs = |name, status| {
            let found = scenario(&store, &actor, name);
            sweep(&store, found.path);
            condition(&store, &actor, &found, status);
            found
        };
        let open = needs("open", PremiseStatus::Undecided);
        review_at(&store, open.candidate, GIVEN, Verdict::Unproven);
        test(&store, &actor, open.candidate, TestResult::Confirmed);
        let untested = needs("untested", PremiseStatus::Undecided);
        review_at(&store, untested.candidate, HIGH, Verdict::Unproven);
        let met = needs("met", PremiseStatus::Holds);
        review_at(&store, met.candidate, GIVEN, Verdict::Validated);
        let unnamed = scenario(&store, &actor, "unnamed");
        review_at(&store, unnamed.candidate, GIVEN, Verdict::Validated);
        let markdown = report(&store).markdown();
        let row = |number, shown, needs| {
            format!(
                "| {number} | overflow | {shown} | Remote, no account | {needs} | Critical 9.2 |"
            )
        };
        assert_eq!(
            listed(&markdown, "### Conditional"),
            [
                row(3, "Demonstrated", "**If** the length is checked"),
                row(4, "Reviewed, untested", "**If** the length is checked").replace("9.2", "9.3"),
            ]
        );
        assert_eq!(
            listed(&markdown, "### Reviewed"),
            [
                row(
                    1,
                    "Reviewed, untested",
                    "the length is checked (assumed true)"
                ),
                row(2, "Reviewed, untested", UNRECORDED)
            ]
        );
        assert!(!markdown.contains("### Demonstrated"), "{markdown}");
    }

    /// Titles and locations name neither the machine the run was on nor its records' numbers, in
    /// the text citing them too. A write-up of an earlier format, all summary, shows no empty
    /// part.
    #[test]
    fn a_report_stands_apart_from_the_run() {
        let (session, store, actor) = fixture();
        let workspace = session.directory.path().canonicalize().unwrap();
        let file = format!("{}/lib.c", workspace.display());
        let found = scenario(&store, &actor, "parser");
        let edit = |change| store.upsert(&actor, &serde_json::from_value(change).unwrap());
        edit(serde_json::json!({
            "kind": "flaw", "id": found.flaw, "title": format!("{file} copies past path {}", found.path),
            "location": {"code": {"file": file, "start_line": 3, "end_line": 3}},
        }))
        .unwrap();
        edit(serde_json::json!({
            "kind": "candidate", "id": found.candidate, "title": format!("Overrun by flaw {}", found.flaw),
        }))
        .unwrap();
        review_at(&store, found.candidate, HIGH, Verdict::Validated);
        write_up(&store, &actor, found.flaw, "report");
        let mut report = report(&store);
        let document = serde_json::to_string(&report.0).unwrap();
        assert!(
            !document.contains(workspace.to_str().unwrap()),
            "{document}"
        );
        let [finding] = report.0.findings.as_mut_slice() else {
            panic!("one finding");
        };
        assert_eq!(finding.location.to_string(), "lib.c:3-3");
        let title = &finding.scenarios[0].title;
        assert!(
            title.starts_with("Overrun by flaw \u{201c}lib.c copies past path \u{201c}"),
            "{title}"
        );
        let written = finding.write_up.as_mut().unwrap();
        written.fix.clear();
        assert!(!report.markdown().contains("### Fix") && report.markdown().contains("### Cause"));
        let page = page(&report, "findings/1.html");
        assert!(!page.contains("id=\"fix\"") && page.contains("id=\"cause\""));
    }

    /// One model reads as its name and effort; several each say how many agents ran on them.
    #[test]
    fn a_report_names_the_models_that_did_the_work() {
        let (_session, store, _) = fixture();
        let mut report = report(&store);
        assert!(!report.markdown().contains("**Model"));
        let used = |model: &str, reasoning, agents| ModelUse {
            model: model.parse().unwrap(),
            reasoning,
            agents,
        };
        report.0.models = vec![used("big", Some(Effort::High), 12)];
        assert!(
            report
                .markdown()
                .contains("<br>\n**Model:** big (high)<br>\n")
        );
        let others = [
            used("<b>small</b>", Some(Effort::Off), 1),
            used("plain", None, 2),
        ];
        report.0.models.extend(others);
        let told = |name: &str| {
            format!(
                "big (high): 12 agents; {name} (no reasoning): 1 agent; plain: 2 \
                 agents"
            )
        };
        let markdown = told(&prose::line("<b>small</b>"));
        assert!(
            report
                .markdown()
                .contains(&format!("**Models:** {markdown}<br>\n"))
        );
        let html = told("&lt;b&gt;small&lt;/b&gt;");
        assert!(page(&report, "index.html").contains(&format!("<dt>Models</dt><dd>{html}</dd>")));
    }

    /// An assumption is listed by how the run took it, with why and the findings that rest on it,
    /// those with any first, and a finding's conditions lead to them.
    #[test]
    fn the_run_says_what_it_assumed_of_the_deployment() {
        let (_session, store, actor) = fixture();
        assert!(!report(&store).markdown().contains(ASSUMPTIONS));
        let needs = |name, status| {
            let found = scenario(&store, &actor, name);
            let premise = condition(&store, &actor, &found, status);
            (found, premise)
        };
        let (_, met) = needs("met", PremiseStatus::Holds);
        needs("excluded", PremiseStatus::Fails);
        needs("unneeded", PremiseStatus::Undecided);
        let (open, _) = needs("open", PremiseStatus::Undecided);
        review_at(&store, open.candidate, GIVEN, Verdict::Unproven);

        let report = report(&store);
        let markdown = report.markdown();
        let row = |findings, status| format!("| the length is checked | {findings} | {status} |");
        assert_eq!(
            listed(&markdown, "## Assumptions"),
            [
                row("1", "Unknown"),
                row("", "True"),
                row("", "False"),
                row("", "Unknown"),
            ]
        );
        let assumptions = page(&report, "assumptions.html");
        let (_, told) = (assumptions.split_once(&format!("id=\"assumption-{met}\""))).unwrap();
        assert!(told.contains("<h3>Reason</h3><div class=\"prose\"><p>answered</p>"));
        let finding = page(&report, "findings/1.html");
        let (_, told) = finding.split_once("id=\"conditions\"").unwrap();
        assert!(told.contains("the length is checked") && told.contains("Unknown"));
    }

    /// A finding is headed by the scenario standing on the most, and says where another of its
    /// scenarios scores higher. One resting on an undecided premise of the code is no finding:
    /// it is listed with that question, and its finding still lists it as not established.
    #[test]
    fn a_finding_is_headed_by_what_stands_on_the_most() {
        let (_session, store, actor) = fixture();
        let found = validated(&store, &actor, "parser");
        review_at(&store, found.candidate, LOCAL, Verdict::Validated);
        let branch = |name| {
            let path = path(&store, &actor, name, &[found.component]);
            sweep(&store, path);
            (path, candidate(&store, &actor, path, &[found.flaw]))
        };
        let ((_, higher), (questioned, open)) = (branch("higher"), branch("open"));
        test(&store, &actor, found.candidate, TestResult::Confirmed);
        review_at(&store, higher, HIGH, Verdict::Validated);
        test(&store, &actor, higher, TestResult::Unavailable);
        let code = premise(&store, &actor, PremiseScope::Code);
        let rests = Edge::PathPremise {
            path: questioned,
            premise: code,
        };
        store.relink(&actor, &[rests], &[]).unwrap();
        review_at(&store, open, HIGH, Verdict::Unproven);
        let report = report(&store);
        let [finding] = report.0.findings.as_slice() else {
            panic!("one finding");
        };
        let ids: Vec<_> = finding
            .scenarios
            .iter()
            .map(|scenario| scenario.id)
            .collect();
        assert_eq!(ids, [found.candidate, higher, open]);
        let markdown = report.markdown();
        let score = "High 8.6; higher-scoring scenario: Critical 9.3 (reviewed, untested)";
        let row = format!("| 1 | overflow | Demonstrated | Local, no account |  | {score} |");
        assert_eq!(listed(&markdown, "### Demonstrated"), [row]);
        assert_eq!(
            listed(&markdown, "## Other scenarios"),
            ["| overflow | the length is checked | Critical | Unconfirmed |"]
        );
        assert!(report.0.not_established.is_empty());
        decide(&store, code, PremiseStatus::Holds);
        review_at(&store, open, HIGH, Verdict::Validated);
        assert!(
            !self::report(&store)
                .markdown()
                .contains("## Other scenarios")
        );
    }

    /// Findings whose scenarios hold one flaw say so, and a scenario the user's scope excludes is
    /// listed by the premise that fails.
    #[test]
    fn a_flaw_findings_share_and_an_excluded_scenario_are_listed() {
        let (_session, store, actor) = fixture();
        let [first, second] = ["a", "b"].map(|name| validated(&store, &actor, name));
        let both = candidate(&store, &actor, second.path, &[second.flaw, first.flaw]);
        review_at(&store, both, HIGH, Verdict::Validated);
        let excluded = scenario(&store, &actor, "excluded");
        condition(&store, &actor, &excluded, PremiseStatus::Fails);
        let markdown = report(&store).markdown();
        let shared = "unbounded copy `lib.c:7-7`: findings 1, 2";
        assert!(markdown.contains(shared), "{markdown}");
        assert_eq!(
            listed(&markdown, "## Other scenarios"),
            ["| overflow | the length is checked |  | Out of scope |"]
        );
    }

    /// A confirmed flaw no finding holds is listed by what became of the most severe scenario
    /// holding it, and its page says what became of each and what is left to look for, leading
    /// from one that does not work to its review. It is listed no more once one of them is a
    /// finding, and a suspected flaw is only counted.
    #[test]
    fn a_defect_says_why_it_is_not_a_finding() {
        let (_session, store, actor) = fixture();
        let defect = |name| {
            let found = scenario(&store, &actor, name);
            judge(&store, found.flaw, FlawStatus::Confirmed);
            found
        };
        let excluded = defect("excluded");
        condition(&store, &actor, &excluded, PremiseStatus::Fails);
        let on_code = |found: &Scenario, status, verdict| {
            let premise = premise(&store, &actor, PremiseScope::Code);
            let rests = Edge::PathPremise {
                path: found.path,
                premise,
            };
            store.relink(&actor, &[rests], &[]).unwrap();
            decide(&store, premise, status);
            review_at(&store, found.candidate, HIGH, verdict);
        };
        let disproved = defect("disproved");
        on_code(&disproved, PremiseStatus::Fails, Verdict::Disproved);
        let open = defect("open");
        on_code(&open, PremiseStatus::Undecided, Verdict::Unproven);
        let waiting = defect("waiting");
        tests::assess(&store, waiting.candidate, HIGH);
        let minor = defect("minor");
        review_at(&store, minor.candidate, MEDIUM, Verdict::Validated);
        candidate(&store, &actor, minor.path, &[minor.flaw]);
        let [apart, sought] = ["apart", "sought"].map(|_| {
            let flaw = tests::flaw(&store, &actor, minor.component);
            judge(&store, flaw, FlawStatus::Confirmed);
            flaw
        });
        let holds = premise(&store, &actor, PremiseScope::Code);
        let rests = Edge::FlawPremise {
            flaw: sought,
            premise: holds,
        };
        store.relink(&actor, &[rests], &[]).unwrap();
        tests::flaw(&store, &actor, minor.component);

        let report = || self::report(&store);
        let row = |scenario| format!("| unbounded copy | `lib.c:7-7` |  | {scenario} |");
        let markdown = report().markdown();
        assert_eq!(
            listed(&markdown, "## Other defects"),
            [
                row("Critical | Disproved"),
                row("Critical | Unconfirmed"),
                row("Critical | Awaiting review"),
                row("Medium | Below threshold"),
                row(" | Out of scope"),
                row(" | No attack found"),
                row(" | No attack found yet"),
            ]
        );

        let defects = page(&report(), "defects.html");
        let explained = |flaw| {
            let (_, row) = defects
                .split_once(&format!("id=\"defect-{flaw}\""))
                .unwrap();
            row.split_once("</details>").unwrap().0
        };
        let told = explained(minor.flaw);
        assert!(told.contains("<h3>Confirmation</h3><div class=\"prose\"><p>chained</p>"));
        assert!(told.contains("Below threshold</li>"), "{told}");
        assert!(told.contains("Not scored</li>"), "{told}");
        assert!(explained(apart).contains("No attack found</li>"));
        assert!(explained(sought).contains("No attack found yet</li>"));

        let review = format!("scenario-{}", disproved.candidate);
        assert!(explained(disproved.flaw).contains(&format!("href=\"scenarios.html#{review}\"")));
        let rejected = page(&report(), "scenarios.html");
        let (_, told) = rejected.split_once(&format!("id=\"{review}\"")).unwrap();
        assert!(told.contains("<h3>Review</h3><div class=\"prose\"><p>reviewed</p>"));

        // Owed another review, one waiting on a question stays unconfirmed, as it is listed among
        // the scenarios, and one disproved is no longer.
        for candidate in [open.candidate, disproved.candidate] {
            tests::reword(&store, &actor, candidate, "another way in");
        }
        let markdown = report().markdown();
        assert_eq!(
            listed(&markdown, "## Other defects")[..2],
            [
                row("Critical | Awaiting review"),
                row("Critical | Unconfirmed"),
            ]
        );
        assert!(!markdown.contains("| Disproved |"), "{markdown}");

        review_at(&store, waiting.candidate, HIGH, Verdict::Validated);
        let defects = page(&report(), "defects.html");
        assert!(!defects.contains(&format!("id=\"defect-{}\"", waiting.flaw)));
    }

    /// The report opens with each revision recorded once, dated where there are several, and the
    /// last answer, which says so once anything is recorded after it.
    #[test]
    fn the_report_opens_with_what_was_examined_and_the_answer() {
        let (_session, store, actor) = fixture();
        let markdown = || report(&store).markdown();
        let opening = markdown();
        assert!(
            opening.contains(UNREVISED) && opening.contains(UNANSWERED),
            "{opening}"
        );
        store.examined(&actor, &text("one, clean")).unwrap();
        assert!(markdown().contains("**Revision:** one, clean<br>"));
        store.answer(&actor, &text("first thoughts")).unwrap();
        store.answer(&actor, &text("Nothing reaches it.")).unwrap();
        let answered = markdown();
        assert!(
            answered.contains("## Answer\n\nNothing reaches it.\n"),
            "{answered}"
        );
        for revision in ["one, clean", "two"] {
            store.examined(&actor, &text(revision)).unwrap();
        }
        let resumed = markdown();
        let (_, examined) = resumed.split_once("**Revision:** ").unwrap();
        let examined = examined.split_once("<br>").unwrap().0;
        assert_eq!(examined.matches("one, clean").count(), 1, "{examined}");
        assert!(
            examined.starts_with("one, clean (recorded ")
                && examined.contains(" UTC); two (recorded "),
            "{examined}"
        );
        assert!(resumed.contains("This answer is outdated."), "{resumed}");
    }

    /// A run with work left says so before its findings, with what is left, a task still on it
    /// included, and each path is listed by whether it was read.
    #[test]
    fn an_unfinished_run_says_what_is_left() {
        let (_session, store, actor) = fixture();
        let found = scenario(&store, &actor, "parser");
        let unread = || {
            let report = report(&store);
            let markdown = report.markdown();
            let (opening, _) = markdown.split_once("## Answer").unwrap();
            assert!(opening.contains("## Remaining work") && opening.contains("| Paths | 1 |"));
            assert!(markdown.contains("| parser | 1 | 0 |"), "{markdown}");
            let paths = page(&report, "paths.html");
            assert!(paths.contains("data-component=\"parser\" data-status=\"Not read\""));
        };
        unread();
        tests::begun(&store, &Begin::Sweep(Listed::of([found.path])));
        unread();
        sweep(&store, found.path);
        assert!(page(&report(&store), "paths.html").contains("data-status=\"Read\""));
    }
}
