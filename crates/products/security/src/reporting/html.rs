//! The report as pages a browser opens from a folder: an overview, a page per finding and one per
//! list, each whole without its script. Everything recorded is set as text by [`prose`], and the
//! pages' own policy lets them load only the folder's style, fonts and script.

use std::fmt::Write as _;

use super::{
    ASSUMPTIONS, CONDITIONAL, DEFECTS, Need, PATHS, REOPENED, SCENARIOS, UNANSWERED, UNRECORDED,
    UNRESOLVED, UNREVISED, UNWRITTEN, assumed, became, conditions, evidence, fate, listed_as, many,
    models, moment, needs, others, outrun,
    prose::{escaped_html as esc, html as prose},
    read, remaining, settled, severity, shown_by, superseded, taken_as, unresolved,
};
use crate::cvss::Severity;
use crate::store::{
    Document, Evidence, Finding, FlawId, Group, Holding, OtherDefect, ReportedScenario, Status,
};

/// The overview, which leads to every other page.
pub(super) const INDEX: &str = "index.html";
const DEFECTS_PAGE: &str = "defects.html";
const SCENARIOS_PAGE: &str = "scenarios.html";
const ASSUMPTIONS_PAGE: &str = "assumptions.html";
const PATHS_PAGE: &str = "paths.html";
const UNRESOLVED_PAGE: &str = "unresolved.html";

/// The way from the page at `here` to the folder's top.
fn up(here: &str) -> String {
    "../".repeat(here.matches('/').count())
}

/// Each page by its path in the folder, made as it is taken, the overview last: it is what makes
/// the rest a report.
pub(super) fn pages(document: &Document) -> impl Iterator<Item = (String, String)> {
    let listed: Vec<_> = (document.findings.iter())
        .chain(&document.not_established)
        .collect();
    let findings = (0..listed.len()).map(move |at| {
        let page = finding_page(document, &listed, at);
        (path(at), page)
    });
    let lists = lists(document).map(|list| (list.at.to_owned(), (list.page)(document)));
    let overview = std::iter::once_with(|| (INDEX.to_owned(), overview(document)));
    findings.chain(lists).chain(overview)
}

/// A list with a page of its own.
struct List {
    at: &'static str,
    name: &'static str,
    rows: usize,
    page: fn(&Document) -> String,
}

/// The lists that hold anything, as the menu orders them.
fn lists(document: &Document) -> impl Iterator<Item = List> {
    let list = |at, name, rows, page| List {
        at,
        name,
        rows,
        page,
    };
    [
        list(DEFECTS_PAGE, DEFECTS, document.other_defects.len(), defects),
        list(
            SCENARIOS_PAGE,
            SCENARIOS,
            others(document).len(),
            other_scenarios,
        ),
        list(
            ASSUMPTIONS_PAGE,
            ASSUMPTIONS,
            document.assumptions.len(),
            assumptions,
        ),
        list(PATHS_PAGE, PATHS, document.paths.len(), paths),
        list(
            UNRESOLVED_PAGE,
            UNRESOLVED,
            unresolved(document).len(),
            unresolved_page,
        ),
    ]
    .into_iter()
    .filter(|list| list.rows > 0)
}

/// The page of the finding listed after `before` others.
fn path(before: usize) -> String {
    format!("findings/{}.html", before + 1)
}

/// A part of a page: the name a link leads to it by, its heading and what it holds.
type Section = (&'static str, &'static str, String);

/// The page at `here`, titled `title`, with `head` above its sections. The pane beside it leads
/// to every page of the report and to each of these sections.
fn page(
    document: &Document,
    (title, here): (&str, &str),
    (head, sections, foot): (String, Vec<Section>, String),
) -> String {
    let target = esc(&document.target);
    let up = up(here);
    let marked = |at: &str| match at == here {
        true => " aria-current=\"page\"",
        false => "",
    };
    let mut side = format!(
        "<a class=\"home\" href=\"{up}{INDEX}\"><span>Security research</span>\
         <strong>{target}</strong></a>\n<ul>\n<li><a href=\"{up}{INDEX}\"{}>Overview</a></li>\n",
        marked(INDEX)
    );
    let mut item = |at: &str, name, count| {
        let _ = writeln!(
            side,
            "<li><a href=\"{up}{at}\"{}>{name} <span class=\"id\">{count}</span></a></li>",
            marked(at)
        );
    };
    if !document.findings.is_empty() {
        let at = format!("{INDEX}#findings");
        item(&at, "Findings", document.findings.len());
    }
    for list in lists(document) {
        item(list.at, list.name, list.rows);
    }
    side.push_str("</ul>\n");
    if here != INDEX && !sections.is_empty() {
        side.push_str("<p class=\"label\">On this page</p>\n<ul>\n");
        for (id, heading, _) in &sections {
            let _ = writeln!(side, "<li><a href=\"#{id}\">{heading}</a></li>");
        }
        side.push_str("</ul>\n");
    }
    let mut main = head;
    for (id, heading, body) in sections {
        let _ = writeln!(
            main,
            "<section id=\"{id}\">\n<h2>{heading}{}</h2>\n{body}\n</section>",
            anchor(id, heading)
        );
    }
    let mut before = 0;
    for (group, listed) in groups(&document.findings).chain(groups(&document.not_established)) {
        let _ = writeln!(side, "<p class=\"label\">{}</p>\n<ol>", listed_as(group));
        for finding in listed {
            let heading = finding.heading();
            let at = path(before);
            before += 1;
            let _ = writeln!(
                side,
                "<li><a href=\"{up}{at}\"{}><span class=\"score {}\">{:.1}</span>\
                 <span>{}</span></a></li>",
                marked(&at),
                tone(heading.severity),
                heading.score,
                esc(&finding.title)
            );
        }
        side.push_str("</ol>\n");
    }
    format!(
        "<!doctype html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n\
         <meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; \
         style-src 'self'; font-src 'self'; script-src 'self'; base-uri 'none'; \
         form-action 'none'\">\n\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n\
         <title>{title}</title>\n\
         <link rel=\"stylesheet\" href=\"{up}viewer/style/report.css\">\n\
         <script src=\"{up}viewer/report.js\" defer></script>\n</head>\n<body>\n\
         <nav class=\"side\" aria-label=\"Report\">\n{side}</nav>\n<main>\n{main}{foot}</main>\n\
         </body>\n</html>\n"
    )
}

/// A heading's link to itself.
fn anchor(id: &str, heading: &str) -> String {
    format!(" <a class=\"anchor\" href=\"#{id}\" aria-label=\"Link to {heading}\">#</a>")
}

/// The findings, those of each group together, as they are listed.
fn groups(findings: &[Finding]) -> impl Iterator<Item = (Group, &[Finding])> {
    findings
        .chunk_by(|a, b| a.heading().group() == b.heading().group())
        .map(|listed| (listed[0].heading().group(), listed))
}

/// The tone a severity is drawn in, as the Research page draws it.
fn tone(severity: Severity) -> &'static str {
    match severity {
        Severity::Critical => "bad",
        Severity::High => "caution",
        Severity::Medium => "warn",
        Severity::Low => "plain",
        Severity::None => "muted",
    }
}

fn score(scenario: &ReportedScenario) -> String {
    format!(
        "<span class=\"score {}\">{}</span>",
        tone(scenario.severity),
        super::score(scenario)
    )
}

fn evidence_tag(scenario: &ReportedScenario) -> String {
    let tone = match scenario.evidence {
        Evidence::Demonstrated => "good",
        Evidence::Reviewed => "neutral",
        Evidence::NotEstablished => "warn",
    };
    let conditional = match scenario.group() {
        Group::Conditional => format!(" <span class=\"tag warn\">{CONDITIONAL}</span>"),
        _ => String::new(),
    };
    let reopened = match scenario.reopened {
        true => format!(" <span class=\"tag warn\">{REOPENED}</span>"),
        false => String::new(),
    };
    format!(
        "<span class=\"tag {tone}\">{}</span>{conditional}{reopened}",
        evidence(scenario)
    )
}

/// What `scenario` needs, an item each.
fn needed(scenario: &ReportedScenario) -> String {
    let items = needs(scenario).into_iter().map(|need| match need {
        Need::Open(open) => format!("<li><b>If</b> {}</li>", esc(&open.title)),
        Need::Met(met) => format!("<li>{} ({})</li>", esc(&met.title), settled(met)),
        Need::Unrecorded => format!("<li>{UNRECORDED}</li>"),
    });
    format!("<ul class=\"needs\">{}</ul>", items.collect::<String>())
}

/// The findings `ids`, by title, as a cell lists them from the folder's top.
fn titled(document: &Document, ids: &[FlawId]) -> String {
    let items = (document.findings.iter().enumerate())
        .filter(|(_, finding)| ids.contains(&finding.id))
        .map(|(before, finding)| {
            let title = esc(&finding.title);
            format!("<li><a href=\"{}\">{title}</a></li>", path(before))
        });
    format!("<ul class=\"needs\">{}</ul>", items.collect::<String>())
}

fn notice(words: &str) -> String {
    format!("<p class=\"notice\">{words}</p>\n")
}

fn overview(document: &Document) -> String {
    let mut head = format!("<h1>{}</h1>\n", esc(&document.target));
    for request in &document.requests {
        let _ = writeln!(
            head,
            "<blockquote class=\"asked\">{}</blockquote>",
            prose(request)
        );
    }
    let examined = match document.revisions.as_slice() {
        [] => UNREVISED.to_owned(),
        [one] => prose(&one.revision),
        several => {
            let recorded = several.iter().map(|revision| {
                let from = moment(revision.recorded);
                format!("<li>Recorded {from}: {}</li>", prose(&revision.revision))
            });
            format!(
                "<details><summary>{} revisions</summary><ul class=\"plainlist\">{}</ul>\
                 </details>",
                several.len(),
                recorded.collect::<String>()
            )
        }
    };
    let models = models(document, esc).map_or_else(String::new, |(label, used)| {
        format!("<dt>{label}</dt><dd>{used}</dd>\n")
    });
    let _ = writeln!(
        head,
        "<dl class=\"facts\">\n<dt>Revision</dt><dd>{examined}</dd>\n<dt>Scope</dt><dd>{}</dd>\n<dt>Run</dt><dd>Started {}; last updated {}</dd>\n\
         {models}<dt>Review threshold</dt><dd>{}</dd>\n<dt>Report files</dt><dd><code>report.md</code>, \
         <a href=\"report.json\">report.json</a></dd>\n</dl>",
        many(document.scope.len(), "component"),
        moment(document.began),
        moment(document.through),
        severity(document.threshold)
    );
    let mut sections = vec![("answer", "Answer", answer(document))];
    let remaining = remaining(document);
    if !remaining.is_empty() {
        let mut body = String::from("<table class=\"counts\">\n<tbody>\n");
        for (kind, left) in remaining {
            let _ = writeln!(
                body,
                "<tr><td>{kind}</td><td class=\"end\">{left}</td></tr>"
            );
        }
        body.push_str("</tbody>\n</table>");
        sections.push(("remaining", "Remaining work", body));
    }
    sections.push(("findings", "Findings", findings(document)));
    let title = format!("Security research: {}", esc(&document.target));
    page(document, (&title, INDEX), (head, sections, String::new()))
}

fn answer(document: &Document) -> String {
    let Some(answer) = &document.answer else {
        return format!("<p class=\"about\">{UNANSWERED}</p>");
    };
    let mut body = String::new();
    if !answer.current {
        body = notice(&superseded(answer));
    }
    let _ = write!(body, "<div class=\"prose\">{}</div>", prose(&answer.answer));
    body
}

/// What a row can be picked by beside its text.
struct Pick {
    name: &'static str,
    any: &'static str,
    /// Each value the rows hold, as the page's data and in words, once, as they are offered.
    offered: Vec<(String, String)>,
}

impl Pick {
    fn new(
        name: &'static str,
        any: &'static str,
        rows: impl Iterator<Item = (String, String)>,
    ) -> Self {
        let mut offered = Vec::new();
        for value in rows {
            if !offered.contains(&value) {
                offered.push(value);
            }
        }
        Self { name, any, offered }
    }

    /// Offers the highest first.
    fn severity(rows: impl Iterator<Item = Severity>) -> Self {
        let mut rows: Vec<_> = rows.collect();
        rows.sort_unstable_by(|a, b| b.cmp(a));
        let rows = (rows.into_iter()).map(|of| (of.to_string(), severity(of).to_owned()));
        Self::new("severity", "Any severity", rows)
    }
}

/// The controls over table `table`, which the script shows.
fn filters(table: &str, what: &str, picks: &[Pick]) -> String {
    let mut bar = format!(
        "<div class=\"filters\" data-table=\"{table}\" hidden>\n<input type=\"search\" \
         placeholder=\"Filter {what}\" aria-label=\"Filter {what} by text\">\n"
    );
    for Pick { name, any, offered } in picks {
        let _ = write!(
            bar,
            "<select name=\"{name}\" aria-label=\"{any}\"><option value=\"\">{any}</option>"
        );
        for (value, words) in offered {
            let _ = write!(
                bar,
                "<option value=\"{}\">{}</option>",
                esc(value),
                esc(words)
            );
        }
        bar.push_str("</select>\n");
    }
    let _ = write!(
        bar,
        "<button type=\"button\">Clear</button>\n<span class=\"count\" role=\"status\"></span>\n\
         <span class=\"none\" hidden>No matches</span>\n</div>\n"
    );
    bar
}

/// What a finding's needs come to, as its rows are picked by.
fn condition(scenario: &ReportedScenario) -> (&'static str, &'static str) {
    match needs(scenario).as_slice() {
        [] => ("none", "No conditions"),
        [Need::Open(_), ..] => ("open", CONDITIONAL),
        [Need::Unrecorded, ..] => ("unrecorded", "Unnamed condition"),
        [Need::Met(_), ..] => ("met", "Assumed true"),
    }
}

fn findings(document: &Document) -> String {
    let findings = &document.findings;
    if findings.is_empty() {
        return "<p>No findings.</p>".to_owned();
    }
    let mut body = String::new();
    let owned = |(value, words): (&str, &str)| (value.to_owned(), words.to_owned());
    let shown_by = findings.iter().map(|finding| {
        let shown = shown_by(finding.heading().evidence);
        (shown.to_owned(), shown.to_owned())
    });
    let attackers = findings.iter().map(|finding| {
        let attacker = finding.heading().vector.attacker();
        (attacker.clone(), attacker)
    });
    let conditions = findings.iter().map(|f| owned(condition(f.heading())));
    let picks = [
        Pick::severity(findings.iter().map(|finding| finding.heading().severity)),
        Pick::new("evidence", "Any evidence", shown_by),
        Pick::new("attacker", "Any attacker", attackers),
        Pick::new("condition", "Any condition", conditions),
    ];
    body.push_str(&filters("findings-table", "findings", &picks));
    body.push_str(
        "<table id=\"findings-table\">\n<thead><tr><th data-sort=\"up\">Finding</th>\
         <th data-sort=\"up\">Evidence</th><th data-sort=\"up\">Attacker</th>\
         <th data-sort=\"up\">Conditions</th><th data-sort=\"down\" class=\"end\">Score</th></tr></thead>\n\
         <tbody>\n",
    );
    let mut before = 0;
    for (group, listed) in groups(findings) {
        let _ = writeln!(
            body,
            "<tr class=\"group\"><th colspan=\"5\"><strong>{}</strong></th></tr>",
            listed_as(group)
        );
        for finding in listed {
            body.push_str(&row(&path(before), finding));
            before += 1;
        }
    }
    body.push_str("</tbody>\n</table>");
    if !document.shared.is_empty() {
        body.push_str("\n<h3 id=\"shared\">Shared defects</h3>\n<ul class=\"plainlist\">");
        for shared in &document.shared {
            let _ = write!(
                body,
                "<li>{} <code>{}</code>{}</li>",
                esc(&shared.flaw.title),
                esc(&shared.flaw.location.to_string()),
                titled(document, &shared.findings)
            );
        }
        body.push_str("</ul>");
    }
    body
}

fn row(page: &str, finding: &Finding) -> String {
    let heading = finding.heading();
    let higher = finding.higher().map_or_else(String::new, |higher| {
        format!(
            "<span class=\"under\">Higher-scoring scenario: {} ({})</span>",
            super::score(higher),
            evidence(higher).to_lowercase()
        )
    });
    format!(
        "<tr data-severity=\"{}\" data-evidence=\"{}\" data-attacker=\"{attacker}\" \
         data-condition=\"{}\"><td><a class=\"title\" href=\"{}\">{}</a><span class=\"under\">\
         <code>{}</code></span></td><td>{}</td><td>{attacker}</td><td>{}</td>\
         <td class=\"end\" data-key=\"{:.1}\">{}{higher}</td></tr>\n",
        heading.severity,
        shown_by(heading.evidence),
        condition(heading).0,
        page,
        esc(&finding.title),
        esc(&finding.location.to_string()),
        evidence_tag(heading),
        needed(heading),
        heading.score,
        score(heading),
        attacker = heading.vector.attacker(),
    )
}

/// `title`, opening on what is `told` of it: how a list is scanned.
fn opening(title: &str, told: &str) -> String {
    format!("<details><summary>{}</summary>{told}</details>", esc(title))
}

/// Recorded text under `heading`; nothing where none was recorded.
fn under(heading: &str, text: Option<&str>) -> String {
    text.map_or_else(String::new, |text| {
        format!(
            "<h3>{heading}</h3><div class=\"prose\">{}</div>",
            prose(text)
        )
    })
}

/// What became of `holding`, leading to where the report says more of it.
fn held(holding: &Holding) -> String {
    let became = became(holding.status);
    match holding.status {
        Status::Disproved | Status::Excluded | Status::Unproven => format!(
            "<a href=\"{SCENARIOS_PAGE}#scenario-{}\">{became}</a>",
            holding.id
        ),
        _ => became.to_owned(),
    }
}

/// A severity as a cell shows it, `none` where none was given.
fn rated(of: Option<Severity>) -> String {
    of.map_or_else(String::new, |of| {
        format!("<span class=\"score {}\">{}</span>", tone(of), severity(of))
    })
}

/// Why `defect` is not a finding, a line for each scenario holding it.
fn unreported(defect: &OtherDefect) -> String {
    let mut lines: Vec<_> = (defect.scenarios.iter())
        .map(|holding| {
            format!(
                "{}: {} {}",
                esc(&holding.title),
                rated(holding.severity),
                held(holding)
            )
        })
        .collect();
    let searched = match (defect.scenarios.is_empty(), defect.chain_owed) {
        (true, false) => Some("No attack found"),
        (true, true) => Some("No attack found yet"),
        (false, true) => Some("The search for other attacks is incomplete."),
        (false, false) => None,
    };
    lines.extend(searched.map(str::to_owned));
    let lines: String = (lines.iter())
        .map(|line| format!("<li>{line}</li>"))
        .collect();
    format!("<h3>Scenarios</h3><ul class=\"plainlist\">{lines}</ul>")
}

/// The page at `here` of a list: its `title`, then its `rows`, `what` they are, in columns under
/// `heads` and picked by `picks`.
fn list_page(
    document: &Document,
    (here, title): (&str, &str),
    (what, picks): (&str, &[Pick]),
    (heads, rows): (&str, &str),
) -> String {
    let filters = filters(&format!("{what}-table"), what, picks);
    let body = format!(
        "<h1>{title}</h1>\n<section>\n{filters}<table id=\"{what}-table\">\n<thead><tr>{heads}\
         </tr></thead>\n<tbody>\n{rows}</tbody>\n</table>\n</section>\n"
    );
    page(
        document,
        (&format!("{title}: {}", esc(&document.target)), here),
        (body, Vec::new(), String::new()),
    )
}

/// What a list's rows are picked by under `name`, each a word of its own.
fn status_pick<'a>(
    name: &'static str,
    any: &'static str,
    of: impl Iterator<Item = &'a str>,
) -> Pick {
    Pick::new(name, any, of.map(|of| (of.to_owned(), of.to_owned())))
}

fn defects(document: &Document) -> String {
    let defects = &document.other_defects;
    let severest = |defect: &OtherDefect| defect.scenarios.first().and_then(|of| of.severity);
    let picks = [
        Pick::severity(defects.iter().filter_map(severest)),
        status_pick("status", "Any status", defects.iter().map(fate)),
    ];
    let mut rows = String::new();
    for defect in defects {
        let explained = format!(
            "<div class=\"prose\" id=\"defect-{}\">{}</div>{}{}",
            defect.flaw.id,
            prose(&defect.body),
            under("Confirmation", defect.confirmation.as_deref()),
            unreported(defect)
        );
        let status = (defect.scenarios.first()).map_or_else(|| fate(defect).to_owned(), held);
        let cwe = (defect.flaw.cwe).map_or_else(String::new, |cwe| format!("CWE-{cwe}"));
        let severity = severest(defect);
        let _ = writeln!(
            rows,
            "<tr data-severity=\"{}\" data-status=\"{}\"><td>{}</td><td><code>{}</code></td>\
             <td class=\"whole\">{cwe}</td><td data-key=\"{}\">{}</td>\
             <td class=\"whole\">{status}</td></tr>",
            severity.map_or("", |of| of.as_str()),
            fate(defect),
            opening(&defect.flaw.title, &explained),
            esc(&defect.flaw.location.to_string()),
            severity.map_or(0, |of| of as u8 + 1),
            rated(severity),
        );
    }
    let heads = "<th data-sort=\"up\" class=\"told\">Defect</th><th data-sort=\"up\">Location</th>\
                 <th data-sort=\"up\">CWE</th><th data-sort=\"down\">Severity</th>\
                 <th data-sort=\"up\">Status</th>";
    list_page(
        document,
        (DEFECTS_PAGE, DEFECTS),
        ("defects", &picks),
        (heads, &rows),
    )
}

fn other_scenarios(document: &Document) -> String {
    let others = others(document);
    let picks = [
        Pick::severity(others.iter().filter_map(|scenario| scenario.severity)),
        status_pick(
            "status",
            "Any status",
            others.iter().map(|scenario| became(scenario.status)),
        ),
    ];
    let mut rows = String::new();
    for scenario in &others {
        // A link to what it opens on opens it.
        let explained = format!(
            "<div class=\"prose\" id=\"scenario-{}\">{}</div>{}",
            scenario.id,
            prose(scenario.body),
            under("Review", scenario.review)
        );
        let premises: String = (scenario.premises.iter())
            .map(|of| format!("<li>{}</li>", esc(&of.title)))
            .collect();
        let _ = writeln!(
            rows,
            "<tr data-severity=\"{}\" data-status=\"{status}\"><td>{}</td>\
             <td><ul class=\"needs\">{premises}</ul></td><td data-key=\"{}\">{}</td>\
             <td class=\"whole\">{status}</td></tr>",
            scenario.severity.map_or("", |of| of.as_str()),
            opening(scenario.title, &explained),
            scenario.severity.map_or(0, |of| of as u8 + 1),
            rated(scenario.severity),
            status = became(scenario.status),
        );
    }
    let heads = "<th data-sort=\"up\" class=\"told\">Scenario</th>\
                 <th data-sort=\"up\">Depends on</th><th data-sort=\"down\">Severity</th>\
                 <th data-sort=\"up\">Status</th>";
    list_page(
        document,
        (SCENARIOS_PAGE, SCENARIOS),
        ("scenarios", &picks),
        (heads, &rows),
    )
}

fn assumptions(document: &Document) -> String {
    let assumptions = &document.assumptions;
    let picks = [status_pick(
        "status",
        "Any status",
        (assumptions.iter()).map(|assumption| taken_as(assumption.premise.status)),
    )];
    let mut rows = String::new();
    for (assumption, findings) in assumed(document) {
        let premise = &assumption.premise;
        let explained = format!(
            "<div class=\"prose\" id=\"assumption-{}\">{}</div>{}",
            premise.id,
            prose(&assumption.body),
            under("Reason", assumption.reason.as_deref())
        );
        let _ = writeln!(
            rows,
            "<tr data-status=\"{status}\"><td>{}</td><td>{}</td><td>{status}</td></tr>",
            opening(&premise.title, &explained),
            titled(document, &findings),
            status = taken_as(premise.status),
        );
    }
    let heads = "<th data-sort=\"up\" class=\"told\">Assumption</th>\
                 <th data-sort=\"up\">Findings</th><th data-sort=\"up\">Status</th>";
    list_page(
        document,
        (ASSUMPTIONS_PAGE, ASSUMPTIONS),
        ("assumptions", &picks),
        (heads, &rows),
    )
}

fn paths(document: &Document) -> String {
    let mut components: Vec<_> = (document.paths.iter())
        .map(|path| path.component.as_str())
        .collect();
    components.sort_unstable();
    let picks = [
        status_pick("component", "Any component", components.into_iter()),
        status_pick(
            "status",
            "Any status",
            document.paths.iter().map(|path| read(path.read)),
        ),
    ];
    let mut rows = String::new();
    for path in &document.paths {
        let _ = writeln!(
            rows,
            "<tr data-component=\"{component}\" data-status=\"{status}\"><td>{}</td>\
             <td>{component}</td><td class=\"whole\">{status}</td></tr>",
            opening(
                &path.title,
                &format!(
                    "<div class=\"prose\" id=\"path-{}\">{}</div>",
                    path.id,
                    prose(&path.body)
                )
            ),
            component = esc(&path.component),
            status = read(path.read),
        );
    }
    let heads = "<th data-sort=\"up\" class=\"told\">Path</th>\
                 <th data-sort=\"up\">Component</th><th data-sort=\"up\">Status</th>";
    list_page(
        document,
        (PATHS_PAGE, PATHS),
        ("paths", &picks),
        (heads, &rows),
    )
}

fn unresolved_page(document: &Document) -> String {
    let unresolved = unresolved(document);
    let picks = [
        status_pick("kind", "Any type", unresolved.iter().map(|of| of.kind)),
        status_pick(
            "status",
            "Any status",
            unresolved.iter().map(|of| of.status),
        ),
    ];
    let mut rows = String::new();
    for of in &unresolved {
        let _ = writeln!(
            rows,
            "<tr data-kind=\"{kind}\" data-status=\"{status}\"><td>{}</td><td>{kind}</td>\
             <td class=\"whole\">{status}</td></tr>",
            esc(of.title),
            kind = of.kind,
            status = of.status,
        );
    }
    let heads = "<th data-sort=\"up\" class=\"told\">Item</th><th data-sort=\"up\">Type</th>\
                 <th data-sort=\"up\">Status</th>";
    list_page(
        document,
        (UNRESOLVED_PAGE, UNRESOLVED),
        ("items", &picks),
        (heads, &rows),
    )
}

/// The page of the finding `listed` after `before` others, between those beside it.
fn finding_page(document: &Document, listed: &[&Finding], before: usize) -> String {
    let finding = listed[before];
    let heading = finding.heading();
    let step = |at: Option<usize>, lead: &str| {
        let beside = at.and_then(|at| Some((at, listed.get(at)?)));
        beside.map_or_else(String::new, |(at, finding)| {
            format!(
                "<a href=\"../{}\">{lead}{}</a>",
                path(at),
                esc(&finding.title)
            )
        })
    };
    let steps = format!(
        "<a href=\"../{INDEX}#findings\">All findings</a>{}{}",
        step(before.checked_sub(1), "← "),
        step(Some(before + 1), "→ ")
    );
    let cwe = finding.cwe.map_or_else(String::new, |cwe| {
        format!("<span class=\"tag neutral\">CWE-{cwe}</span>")
    });
    let mut head = format!(
        "<p class=\"steps\">{steps}</p>\n<h1>{}</h1>\n<p class=\"tags\">{}{}{cwe}</p>\n\
         <dl class=\"facts\">\n<dt>Location</dt><dd><code>{}</code></dd>\n<dt>Attacker</dt><dd>{}</dd>\n\
         <dt>CVSS</dt><dd><code>{}</code></dd>\n",
        esc(&finding.title),
        score(heading),
        evidence_tag(heading),
        esc(&finding.location.to_string()),
        heading.vector.attacker(),
        heading.vector,
    );
    for shared in (document.shared.iter()).filter(|shared| shared.findings.contains(&finding.id)) {
        let others: Vec<_> = (document.findings.iter().enumerate())
            .filter(|(_, other)| other.id != finding.id && shared.findings.contains(&other.id))
            .map(|(at, other)| format!("<a href=\"../{}\">{}</a>", path(at), esc(&other.title)))
            .collect();
        let _ = writeln!(
            head,
            "<dt>Shared defect</dt><dd>{}, also in {}</dd>",
            esc(&shared.flaw.title),
            others.join(", ")
        );
    }
    head.push_str("</dl>\n");
    if heading.evidence == Evidence::NotEstablished {
        let words =
            "<strong>Unconfirmed.</strong> The score assumes the scenario works as described.";
        let _ = writeln!(head, "<section>{}</section>", notice(words));
    }
    let conditions = condition_table(document, finding);
    let conditions = conditions.map(|body| ("conditions", "Conditions", body));
    let mut sections = Vec::new();
    match &finding.write_up {
        Some(write_up) => {
            let mut summary = outrun(finding, write_up).map_or_else(String::new, notice);
            let told = |text: &str| format!("<div class=\"prose\">{}</div>", prose(text));
            summary.push_str(&told(&write_up.summary));
            sections.push(("summary", "Summary", summary));
            // An earlier format's had no parts.
            let part = |id, title, text: &str| (!text.is_empty()).then(|| (id, title, told(text)));
            sections.extend(part("affected", "Affected", &write_up.affected));
            sections.extend(conditions);
            sections.extend(part("cause", "Cause", &write_up.cause));
            sections.extend(part("reproduction", "Reproduction", &write_up.reproduction));
            sections.extend(part("fix", "Fix", &write_up.fix));
            sections.extend(part("not-proven", "Not proven", &write_up.not_shown));
        }
        None => {
            let body = format!(
                "{}<div class=\"prose\">{}</div>{}",
                notice(UNWRITTEN),
                prose(&heading.body),
                under("Review", heading.review.as_deref())
            );
            sections.push(("notes", "Notes", body));
            sections.extend(conditions);
        }
    }
    sections.push(("scenarios", "Scenarios", scenarios(finding)));
    let title = format!("{}: {}", esc(&finding.title), esc(&document.target));
    let foot = format!("<footer class=\"steps\">{steps}</footer>\n");
    page(document, (&title, &path(before)), (head, sections, foot))
}

/// What must be true for `finding` to hold, each condition with what it means; `None` where it
/// has none.
fn condition_table(document: &Document, finding: &Finding) -> Option<String> {
    let mut rows: String = conditions(document, finding)
        .into_iter()
        .map(|condition| {
            format!(
                "<tr><td><strong>{}</strong><div class=\"prose\">{}</div></td>\
                 <td class=\"whole\">{}</td></tr>\n",
                esc(&condition.premise.title),
                prose(&condition.body),
                taken_as(condition.premise.status)
            )
        })
        .collect();
    if (finding.scenarios.iter()).any(|scenario| scenario.unrecorded_condition) {
        let _ = writeln!(rows, "<tr><td>{UNRECORDED}</td><td>Unknown</td></tr>");
    }
    (!rows.is_empty()).then(|| {
        format!(
            "<table>\n<thead><tr><th>Condition</th><th>Status</th></tr></thead>\n<tbody>\n{rows}\
             </tbody>\n</table>"
        )
    })
}

fn scenarios(finding: &Finding) -> String {
    // Of one scenario, they are the finding's own.
    let several = finding.scenarios.len() > 1;
    let conditions = if several { "<th>Conditions</th>" } else { "" };
    let mut body = format!(
        "<table>\n<thead><tr><th>Scenario</th><th>Evidence</th>{conditions}<th>Attack path</th>\
         <th class=\"end\">Score</th></tr></thead>\n<tbody>\n",
    );
    for scenario in &finding.scenarios {
        let paths: Vec<_> = scenario.paths.iter().map(|path| esc(&path.title)).collect();
        let conditions = match several {
            true => format!("<td>{}</td>", needed(scenario)),
            false => String::new(),
        };
        let _ = writeln!(
            body,
            "<tr><td>{}<span class=\"under\"><code>{}</code></span></td><td>{}</td>\
             {conditions}<td>{}</td><td class=\"end\">{}</td></tr>",
            esc(&scenario.title),
            scenario.vector,
            evidence_tag(scenario),
            paths.join(" → "),
            score(scenario)
        );
    }
    body.push_str("</tbody>\n</table>");
    body
}
