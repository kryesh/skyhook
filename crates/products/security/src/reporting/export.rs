//! The report as a directory to browse, archive and share: its pages, and the same report in
//! Markdown and JSON.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use super::Report;
use super::html;

/// The web client's tokens, fonts and base, so its look is the report's.
const TOKENS: &str = include_str!("../../../../web/style/tokens.css");
const FACES: &str = include_str!("../../../../web/style/fonts.css");
const BASE: &str = include_str!("../../../../web/style/base.css");

/// The files every report holds alike, by their path under `viewer/`. The faces name the fonts
/// from beside `style/`, where the web client keeps them.
const VIEWER: [(&str, &[u8]); 7] = [
    ("report.js", include_bytes!("report.js")),
    (
        "fonts/inter/InterVariable.woff2",
        include_bytes!("../../../../web/fonts/inter/InterVariable.woff2"),
    ),
    (
        "fonts/inter/OFL.txt",
        include_bytes!("../../../../web/fonts/inter/OFL.txt"),
    ),
    (
        "fonts/jetbrains-mono/JetBrainsMonoVariable.woff2",
        include_bytes!("../../../../web/fonts/jetbrains-mono/JetBrainsMonoVariable.woff2"),
    ),
    (
        "fonts/jetbrains-mono/OFL.txt",
        include_bytes!("../../../../web/fonts/jetbrains-mono/OFL.txt"),
    ),
    (
        "fonts/space-grotesk/SpaceGroteskVariable.woff2",
        include_bytes!("../../../../web/fonts/space-grotesk/SpaceGroteskVariable.woff2"),
    ),
    (
        "fonts/space-grotesk/OFL.txt",
        include_bytes!("../../../../web/fonts/space-grotesk/OFL.txt"),
    ),
];

/// The report's one stylesheet. The web client names its document's theme from the system's
/// preference; a page here has no script to rely on, so the light theme's tokens stand under that
/// preference, and in print, instead.
fn stylesheet() -> String {
    let light = "[data-theme=\"light\"] {";
    let (dark, rest) = TOKENS
        .split_once(light)
        .expect("the tokens hold a light theme");
    let (light, rest) = rest.split_once("\n}\n").expect("the light theme ends");
    let light = format!("@media (prefers-color-scheme: light), print {{ :root {{{light}\n}} }}\n");
    [dark, &light, rest, FACES, BASE, include_str!("report.css")].concat()
}

#[derive(Debug, thiserror::Error)]
pub enum ExportError {
    #[error("{} is not empty; choose a new or empty directory", .0.display())]
    Occupied(PathBuf),
    #[error("{}: {error}", path.display())]
    Io { path: PathBuf, error: io::Error },
}

fn at(path: &Path) -> impl FnOnce(io::Error) -> ExportError {
    let path = path.to_owned();
    move |error| ExportError::Io { path, error }
}

impl Report {
    /// Write the report as the new directory `to`, answering the page to open. The directory
    /// appears whole or not at all, and nothing in one that exists is touched.
    pub fn export(&self, to: &Path) -> Result<PathBuf, ExportError> {
        let occupied = match fs::read_dir(to) {
            Ok(mut entries) => entries.next().is_some(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => false,
            Err(error) => return Err(at(to)(error)),
        };
        if occupied {
            return Err(ExportError::Occupied(to.to_owned()));
        }
        // An empty one may be named by a link or, from within, as `.`.
        let to = &match to.is_dir() {
            true => fs::canonicalize(to).map_err(at(to))?,
            false => to.to_owned(),
        };
        let parent = to.parent().unwrap_or(to);
        // Its staging directory is this export's alone, and goes with whatever is left in it.
        let staging = fs::create_dir_all(parent).and_then(|()| {
            tempfile::Builder::new()
                .prefix(".skyhook-report-")
                .tempdir_in(parent)
        });
        let staging = staging.map_err(at(parent))?;
        let whole = staging.path().join("report");
        self.write(&whole)?;
        // An empty directory gives way to the report; one filled meanwhile refuses.
        if to.exists() {
            fs::remove_dir(to).map_err(at(to))?;
        }
        fs::rename(&whole, to).map_err(at(to))?;
        Ok(to.join(html::INDEX))
    }

    /// Fill the new directory `into`.
    fn write(&self, into: &Path) -> Result<(), ExportError> {
        let put = |path: &str, bytes: &[u8]| {
            let path = into.join(path);
            let folder = path.parent().expect("a file is in a directory");
            (fs::create_dir_all(folder).and_then(|()| fs::write(&path, bytes))).map_err(at(&path))
        };
        for (path, bytes) in VIEWER {
            put(&format!("viewer/{path}"), bytes)?;
        }
        put("viewer/style/report.css", stylesheet().as_bytes())?;
        put("report.json", self.json().as_bytes())?;
        put("report.md", self.markdown().as_bytes())?;
        for (path, page) in html::pages(&self.0) {
            put(&path, page.as_bytes())?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::store::{
        Begin, FlawStatus, Listed, NewFinding, PremiseScope, PremiseStatus, StatusChange, Store,
        Verdict,
        tests::{HIGH, edit, fixture, premise, review_at, scenario, text, within},
    };

    /// A title, prose, page or artifact out to run, load or lead somewhere.
    const HOSTILE: &str = "<script>x()</script> ![i](http://t/i) [a](javascript:x()) \
                           \"onload=\"x() <javascript:x()>";

    fn export(store: &Store, to: &Path) -> Result<PathBuf, ExportError> {
        Report(store.document().unwrap()).export(to)
    }

    /// Every file below `directory`, by its path from there.
    fn files(directory: &Path) -> Vec<PathBuf> {
        let mut found = Vec::new();
        let mut directories = vec![directory.to_owned()];
        while let Some(next) = directories.pop() {
            for entry in fs::read_dir(next).unwrap() {
                let path = entry.unwrap().path();
                match path.is_dir() {
                    true => directories.push(path),
                    false => found.push(path.strip_prefix(directory).unwrap().to_owned()),
                }
            }
        }
        found
    }

    /// Whatever a run recorded, a page holds it as text: it runs only the report's own script and
    /// leads only to files of the folder, by relative paths that are there.
    #[test]
    fn an_exported_folder_runs_and_leads_to_nothing_recorded() {
        let (session, store, actor) = fixture();
        let found = scenario(&store, &actor, "parser");
        edit(&store, &actor, found.candidate, json!({"title": HOSTILE})).unwrap();
        review_at(&store, found.candidate, HIGH, Verdict::Validated);
        let new = NewFinding {
            root: found.flaw,
            title: text(HOSTILE),
            summary: text(HOSTILE),
            affected: text(HOSTILE),
            cause: text(HOSTILE),
            reproduction: text(HOSTILE),
            fix: text(HOSTILE),
            not_shown: text(HOSTILE),
        };
        store.report(&actor, &new).unwrap();
        store.answer(&actor, &text(HOSTILE)).unwrap();
        store.examined(&actor, &text(HOSTILE)).unwrap();
        let hostile = || json!({"title": HOSTILE, "body": HOSTILE});
        let judged = |name, status| {
            let found = scenario(&store, &actor, name);
            edit(&store, &actor, found.flaw, hostile()).unwrap();
            edit(&store, &actor, found.candidate, hostile()).unwrap();
            within(&store, &Begin::Chain(Listed::of([found.flaw])), |agent| {
                let id = found.flaw;
                let judged = StatusChange::Flaw { id, status };
                store.set_status(agent, judged, &text(HOSTILE)).unwrap();
            });
            found.candidate
        };
        judged("defect", FlawStatus::Confirmed);
        let rejected = judged("rejected", FlawStatus::Refuted);
        within(&store, &Begin::Review(Listed::of([rejected])), |agent| {
            let (vector, why) = (HIGH.parse().unwrap(), text(HOSTILE));
            store.assess(agent, rejected, vector, &why).unwrap();
            (store.verdict(agent, rejected, Verdict::Disproved, &why)).unwrap();
        });
        let assumed = premise(&store, &actor, PremiseScope::Deployment);
        edit(&store, &actor, assumed, hostile()).unwrap();
        let holds = StatusChange::Premise {
            id: assumed,
            status: PremiseStatus::Holds,
        };
        store.set_status(&actor, holds, &text(HOSTILE)).unwrap();
        let to = session.sessions().join("shared/report");
        assert!(export(&store, &to).unwrap().is_file());
        let files = files(&to);
        let mut pages = 0;
        for name in &files {
            if name.extension().is_none_or(|extension| extension != "html") {
                continue;
            }
            pages += 1;
            let page = fs::read_to_string(to.join(name)).unwrap();
            let tags = page
                .split('<')
                .skip(1)
                .filter_map(|tag| tag.split('>').next());
            let (mut scripts, mut images) = (Vec::new(), 0);
            for tag in tags {
                assert!(!tag.contains("\"onload"), "{tag}");
                scripts.extend(tag.strip_prefix("script "));
                images += usize::from(tag.starts_with("img"));
            }
            assert!(scripts.len() == 1 && scripts[0].contains("viewer/report.js\" defer"));
            assert_eq!(images, 0);
            for attribute in ["href=\"", "src=\""] {
                for link in page.split(attribute).skip(1) {
                    let link = link.split('"').next().unwrap();
                    let path = link.split('#').next().unwrap();
                    assert!(!path.contains(':') && !path.starts_with('/'), "{link}");
                    let from = to.join(name.parent().unwrap());
                    assert!(path.is_empty() || from.join(path).is_file(), "{link}");
                }
            }
        }
        // The overview, the finding's and four lists.
        assert_eq!(pages, 6);
    }

    /// A report takes a directory that is empty or not there. One holding anything is refused and
    /// left as it was, with nothing beside it.
    #[test]
    fn an_export_never_writes_over_what_is_there() {
        let (session, store, _) = fixture();
        let parent = session.sessions().join("reports");
        let to = parent.join("report");
        fs::create_dir_all(&to).unwrap();
        let link = session.sessions().join("link");
        std::os::unix::fs::symlink(&to, &link).unwrap();
        assert_eq!(export(&store, &link).unwrap(), to.join(html::INDEX));
        fs::write(to.join("notes.txt"), "mine").unwrap();
        let before = files(&parent);
        let refused = export(&store, &to).unwrap_err();
        assert!(matches!(refused, ExportError::Occupied(at) if at == to));
        assert_eq!(files(&parent), before);
    }
}
