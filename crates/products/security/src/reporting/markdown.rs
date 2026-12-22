//! The report as one Markdown document. What the run recorded is set in it by [`prose`]; the
//! rest is said here, in the order a reader decides by: what was asked and examined, what was
//! found, each finding in full, and what the run leaves open.

use std::fmt::Write as _;

use skyhook::product::text::Table;

use super::{
    ASSUMPTIONS, CONDITIONAL, DEFECTS, Need, PATHS, REOPENED, SCENARIOS, UNANSWERED, UNRECORDED,
    UNRESOLVED, UNREVISED, UNWRITTEN, assumed, became, conditions, evidence, fate, listed_as, many,
    models, moment, needs, others, outrun,
    prose::{block, code, line, quote},
    remaining, score, settled, severity, superseded, taken_as, unresolved,
};
use crate::store::{Document, Finding, FlawId, Group, ReportedScenario};

pub(super) fn report(document: &Document) -> String {
    let mut text = String::new();
    opening(&mut text, document);
    answer(&mut text, document);
    overview(&mut text, document);
    let listed = document.findings.iter().chain(&document.not_established);
    for (number, finding) in (1..).zip(listed) {
        section(&mut text, document, (number, finding));
    }
    defects(&mut text, document);
    other_scenarios(&mut text, document);
    assumptions(&mut text, document);
    paths(&mut text, document);
    unresolved_items(&mut text, document);
    text
}

/// `rows` as a table under `header`, set apart from what follows.
fn table(text: &mut String, header: &[&str], rows: impl IntoIterator<Item = Vec<String>>) {
    let table = Table {
        header,
        numeric_from: header.len(),
        rows: rows.into_iter().collect(),
    };
    table.markdown(text);
    text.push('\n');
}

fn paragraph(text: &mut String, words: impl std::fmt::Display) {
    let _ = writeln!(text, "{words}\n");
}

fn opening(text: &mut String, document: &Document) {
    paragraph(
        text,
        format_args!("# Security research: {}", line(&document.target)),
    );
    for request in &document.requests {
        paragraph(text, quote(request, 1).trim_end());
    }
    let examined = match document.revisions.as_slice() {
        [] => UNREVISED.to_owned(),
        [one] => line(&one.revision),
        several => {
            let revisions = several.iter().map(|revision| {
                let from = moment(revision.recorded);
                format!("{} (recorded {from})", line(&revision.revision))
            });
            revisions.collect::<Vec<_>>().join("; ")
        }
    };
    let models = models(document, line).map_or_else(String::new, |(label, used)| {
        format!("<br>\n**{label}:** {used}")
    });
    paragraph(
        text,
        format_args!(
            "**Revision:** {examined}<br>\n**Scope:** {}<br>\n**Run:** Started {}; last updated \
             {}{models}<br>\n**Review threshold:** {}",
            many(document.scope.len(), "component"),
            moment(document.began),
            moment(document.through),
            severity(document.threshold)
        ),
    );
    let remaining = remaining(document);
    if !remaining.is_empty() {
        paragraph(text, "## Remaining work");
        let rows = remaining
            .into_iter()
            .map(|(kind, left)| vec![kind.to_owned(), left]);
        table(text, &["Type", "Remaining"], rows);
    }
}

fn answer(text: &mut String, document: &Document) {
    paragraph(text, "## Answer");
    let Some(answer) = &document.answer else {
        paragraph(text, UNANSWERED);
        return;
    };
    if !answer.current {
        paragraph(text, format_args!("**{}**", superseded(answer)));
    }
    text.push_str(&block(&answer.answer, 2));
    text.push('\n');
}

fn overview(text: &mut String, document: &Document) {
    paragraph(text, "## Findings");
    if document.findings.is_empty() {
        paragraph(text, "No findings.");
        return;
    }
    for group in [Group::Demonstrated, Group::Reviewed, Group::Conditional] {
        let listed = (1..)
            .zip(&document.findings)
            .filter(|(_, finding)| finding.heading().group() == group);
        let rows: Vec<_> = listed.map(row).collect();
        if rows.is_empty() {
            continue;
        }
        paragraph(text, format_args!("### {}", listed_as(group)));
        table(
            text,
            &[
                "#",
                "Finding",
                "Evidence",
                "Attacker",
                "Conditions",
                "Score",
            ],
            rows,
        );
    }
    for shared in &document.shared {
        let findings = numbers(document, &shared.findings);
        paragraph(
            text,
            format_args!(
                "**Shared defect:** {} {}: findings {findings}",
                line(&shared.flaw.title),
                code(&shared.flaw.location.to_string()),
            ),
        );
    }
}

/// The findings `ids` by number.
fn numbers(document: &Document, ids: &[FlawId]) -> String {
    let numbers: Vec<_> = (1_usize..)
        .zip(&document.findings)
        .filter(|(_, finding)| ids.contains(&finding.id))
        .map(|(number, _)| number.to_string())
        .collect();
    numbers.join(", ")
}

fn row((number, finding): (usize, &Finding)) -> Vec<String> {
    let heading = finding.heading();
    let mut scored = score(heading);
    if let Some(higher) = finding.higher() {
        let evidence = evidence(higher).to_lowercase();
        let _ = write!(
            scored,
            "; higher-scoring scenario: {} ({evidence})",
            score(higher)
        );
    }
    vec![
        number.to_string(),
        line(&finding.title),
        shown(heading),
        heading.vector.attacker(),
        needed(heading),
        scored,
    ]
}

/// What shows that `scenario` works, and whether its review is owed again.
fn shown(scenario: &ReportedScenario) -> String {
    let mut shown = evidence(scenario).to_owned();
    if scenario.reopened {
        let _ = write!(shown, "; {}", REOPENED.to_lowercase());
    }
    shown
}

/// What `scenario` needs, on one line; nothing where no record or score says it needs anything.
fn needed(scenario: &ReportedScenario) -> String {
    let needs = needs(scenario).into_iter().map(|need| match need {
        Need::Open(premise) => format!("**If** {}", line(&premise.title)),
        Need::Met(premise) => format!("{} ({})", line(&premise.title), settled(premise)),
        Need::Unrecorded => UNRECORDED.to_owned(),
    });
    needs.collect::<Vec<_>>().join("; ")
}

fn section(text: &mut String, document: &Document, (number, finding): (usize, &Finding)) {
    let heading = finding.heading();
    let mut told = vec![score(heading), shown(heading)];
    if heading.group() == Group::Conditional {
        told.push(CONDITIONAL.to_owned());
    }
    told.extend(finding.cwe.map(|cwe| format!("CWE-{cwe}")));
    paragraph(text, format_args!("## {number}. {}", line(&finding.title)));
    paragraph(
        text,
        format_args!(
            "**{}**<br>\n**Location:** {}<br>\n**Attacker:** {}<br>\n**CVSS:** {}",
            told.join(" · "),
            code(&finding.location.to_string()),
            heading.vector.attacker(),
            code(&heading.vector.to_string()),
        ),
    );
    match &finding.write_up {
        Some(write_up) => {
            if let Some(words) = outrun(finding, write_up) {
                paragraph(text, format_args!("**{words}**"));
            }
            text.push_str(&block(&write_up.summary, 3));
            text.push('\n');
            part(text, "Affected", &write_up.affected);
            condition_table(text, document, finding);
            part(text, "Cause", &write_up.cause);
            part(text, "Reproduction", &write_up.reproduction);
            part(text, "Fix", &write_up.fix);
            part(text, "Not proven", &write_up.not_shown);
        }
        None => {
            paragraph(text, format_args!("**{UNWRITTEN}**"));
            paragraph(text, quote(&heading.body, 3).trim_end());
            if let Some(review) = &heading.review {
                paragraph(text, quote(review, 3).trim_end());
            }
            condition_table(text, document, finding);
        }
    }
    scenarios(text, finding);
}

/// A part of a finding's write-up under `heading`, unless an earlier format's had none.
fn part(text: &mut String, heading: &str, written: &str) {
    if written.is_empty() {
        return;
    }
    let _ = writeln!(text, "### {heading}\n\n{}", block(written, 3));
}

/// What must be true for `finding` to hold, each condition with what it means.
fn condition_table(text: &mut String, document: &Document, finding: &Finding) {
    let mut rows: Vec<_> = conditions(document, finding)
        .into_iter()
        .map(|condition| {
            vec![
                line(&condition.premise.title),
                line(&condition.body),
                taken_as(condition.premise.status).to_owned(),
            ]
        })
        .collect();
    if (finding.scenarios.iter()).any(|scenario| scenario.unrecorded_condition) {
        let unnamed = [UNRECORDED, "", "Unknown"];
        rows.push(unnamed.map(str::to_owned).to_vec());
    }
    if rows.is_empty() {
        return;
    }
    paragraph(text, "### Conditions");
    table(text, &["Condition", "Details", "Status"], rows);
}

fn scenarios(text: &mut String, finding: &Finding) {
    paragraph(text, "### Scenarios");
    let rows = finding.scenarios.iter().map(|scenario| {
        let paths: Vec<_> = scenario
            .paths
            .iter()
            .map(|path| line(&path.title))
            .collect();
        vec![
            line(&scenario.title),
            shown(scenario),
            needed(scenario),
            format!("{} {}", score(scenario), code(&scenario.vector.to_string())),
            paths.join(" → "),
        ]
    });
    let header = ["Scenario", "Evidence", "Conditions", "Score", "Attack path"];
    table(text, &header, rows);
}

fn defects(text: &mut String, document: &Document) {
    let defects = &document.other_defects;
    if defects.is_empty() {
        return;
    }
    paragraph(text, format_args!("## {DEFECTS}"));
    let rows = defects.iter().map(|defect| {
        let severest = defect.scenarios.first().and_then(|of| of.severity);
        vec![
            line(&defect.flaw.title),
            code(&defect.flaw.location.to_string()),
            (defect.flaw.cwe).map_or_else(String::new, |cwe| format!("CWE-{cwe}")),
            severest.map_or_else(String::new, |of| severity(of).to_owned()),
            fate(defect).to_owned(),
        ]
    });
    let header = ["Defect", "Location", "CWE", "Severity", "Status"];
    table(text, &header, rows);
}

fn other_scenarios(text: &mut String, document: &Document) {
    let others = others(document);
    if others.is_empty() {
        return;
    }
    paragraph(text, format_args!("## {SCENARIOS}"));
    let rows = others.iter().map(|scenario| {
        let premises: Vec<_> = (scenario.premises.iter())
            .map(|premise| line(&premise.title))
            .collect();
        vec![
            line(scenario.title),
            premises.join("; "),
            (scenario.severity).map_or_else(String::new, |of| severity(of).to_owned()),
            became(scenario.status).to_owned(),
        ]
    });
    let header = ["Scenario", "Depends on", "Severity", "Status"];
    table(text, &header, rows);
}

fn assumptions(text: &mut String, document: &Document) {
    if document.assumptions.is_empty() {
        return;
    }
    paragraph(text, format_args!("## {ASSUMPTIONS}"));
    let rows = assumed(document).into_iter().map(|(assumption, findings)| {
        let premise = &assumption.premise;
        vec![
            line(&premise.title),
            numbers(document, &findings),
            taken_as(premise.status).to_owned(),
        ]
    });
    table(text, &["Assumption", "Findings", "Status"], rows);
}

/// By component: a large run has hundreds, which the directory and the JSON list.
fn paths(text: &mut String, document: &Document) {
    paragraph(text, format_args!("## {PATHS}"));
    let rows = document.scope.iter().map(|component| {
        vec![
            line(&component.title),
            component.paths.to_string(),
            component.swept.to_string(),
        ]
    });
    let table = Table {
        header: &["Component", "Paths", "Read"],
        numeric_from: 1,
        rows: rows.collect(),
    };
    table.markdown(text);
    text.push('\n');
}

fn unresolved_items(text: &mut String, document: &Document) {
    let unresolved = unresolved(document);
    if unresolved.is_empty() {
        return;
    }
    paragraph(text, format_args!("## {UNRESOLVED}"));
    let rows = unresolved
        .iter()
        .map(|of| vec![line(of.title), of.kind.to_owned(), of.status.to_owned()]);
    table(text, &["Item", "Type", "Status"], rows);
}
