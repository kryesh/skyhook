//! The run's `reports/` as a projection of the store: [`generate`] renders a folder per
//! root flaw whose finding reports its scenarios as they stand, holding its report and a
//! folder per test it states with that test's artifacts, a hardening list of the confirmed
//! flaws no validated candidate holds, and an index of them, in place of whatever
//! `reports/` held. It is written on the session's root: each file a write there, each
//! artifact a copy there.

mod document;
mod prose;
mod render;

use self::document::*;

use std::collections::BTreeSet;

use serde::Serialize;
use skyhook::tool::{RootFiles, ToolError};
use skyhook_display::identity::SessionId;
use skyhook_media::BlobDigest;
use skyhook_worker::{
    diagnostic::{Failure, Fault},
    op::{IoKind, PathKind},
};

use crate::{
    cvss::{Cvss40, Severity},
    files,
    store::{
        self, ArtifactReference, ArtifactRole, CandidateId, ConfidenceTier, CurrentReport,
        FindingId, FlawId, Hardening, RecordedArtifact, ReportedScenario, ReportedTest, Reporting,
        Status, Store,
    },
};

#[derive(Debug, thiserror::Error)]
pub(crate) enum Error {
    #[error(transparent)]
    Store(#[from] store::Error),
    #[error("report serialization: {0}")]
    Json(#[from] serde_json::Error),
    /// The run's root could not be reached, or its answer come back.
    #[error(transparent)]
    Root(#[from] ToolError),
    /// The run's root refused a file.
    #[error("{}", ToolError::from(.0.clone()))]
    File(Failure),
}

impl From<Failure> for Error {
    fn from(failure: Failure) -> Self {
        Self::File(failure)
    }
}

impl From<Error> for ToolError {
    fn from(error: Error) -> Self {
        match error {
            Error::Root(error) => error,
            Error::File(failure) => failure.into(),
            error @ (Error::Store(_) | Error::Json(_)) => Self::failed(error),
        }
    }
}

type Result<T> = std::result::Result<T, Error>;

/// A root whose current report could not be written; its folder is left out.
#[derive(Debug, Serialize, schemars::JsonSchema)]
pub(crate) struct Unwritten {
    pub(crate) root: FlawId,
    pub(crate) error: String,
}

/// What `reports/` holds after [`generate`].
#[derive(Debug, Default, Serialize, schemars::JsonSchema)]
pub(crate) struct Generated {
    /// Every root whose current report is on disk.
    pub(crate) reports: Vec<FlawId>,
    pub(crate) unwritten: Vec<Unwritten>,
}

const INDEX_MD: &str = "index.md";
const INDEX_JSON: &str = "index.json";
const HARDENING_MD: &str = "hardening.md";

/// A run's generations of `reports/`, one at a time: a second would remove what the
/// first is writing.
#[derive(Clone, Default)]
pub(crate) struct Generations(std::sync::Arc<tokio::sync::Mutex<()>>);

impl Generations {
    /// [`generate`] in the next turn. A caller that stops waiting once the turn is taken
    /// leaves the generation to run to its end in that turn, which its own task holds:
    /// what it asked of the root, a removal of `reports/` among it, goes on there whatever
    /// becomes of the caller, so it has ended before the next generation starts.
    pub(crate) async fn generate(&self, store: &Store, root: &RootFiles) -> Result<Generated> {
        let turn = self.0.clone().lock_owned().await;
        let (store, root) = (store.clone(), root.clone());
        let generation = tokio::spawn(async move {
            let generated = generate(&store, &root).await;
            drop(turn);
            generated
        });
        generation.await.map_err(ToolError::from)?
    }
}

/// Renders `reports/` on the run's `root` from the findings the store holds: whatever
/// it held goes, a link removed and never followed, then a folder is written per
/// current finding, with `index.md` and `index.json` listing them and, while any
/// confirmed flaw is reported by no finding, `hardening.md` listing those. A root whose
/// folder the run's root refuses, such as one whose artifact is gone, is left out and
/// reported. A run with nothing to report and no `reports/` is left without one.
async fn generate(store: &Store, root: &RootFiles) -> Result<Generated> {
    let reader = store.clone();
    let Reporting {
        reports: current,
        hardening,
    } = store.reading(move || reader.reporting()).await?;
    let run = store.id();
    let held = clear(root, files::reports(run)).await?;
    if current.is_empty() && hardening.is_empty() && !held {
        return Ok(Generated::default());
    }
    let mut generated = Generated::default();
    let mut entries = Vec::new();
    for report in &current {
        let (id, document) = (report.root, document(run, report));
        let folder = (layout(&document)?.into_iter())
            .map(|(path, content)| (format!("{id}/{path}"), content))
            .collect();
        match write(root, run, folder).await {
            Ok(()) => {
                generated.reports.push(id);
                entries.push(IndexEntry {
                    root: id,
                    finding: report.finding,
                    title: &report.title,
                    severity: document.severity,
                    headline: document.headline,
                    report: format!("{id}/README.md"),
                });
            }
            Err(error @ Error::File(_)) => {
                clear(root, format!("{}/{id}", files::reports(run))).await?;
                generated.unwritten.push(Unwritten {
                    root: id,
                    error: error.to_string(),
                });
            }
            Err(error) => return Err(error),
        }
    }
    let mut json = serde_json::to_vec_pretty(&Index {
        format_version: 6,
        reports: &entries,
        hardening: &hardening,
    })?;
    json.push(b'\n');
    let index = render::index(&entries, hardening.len());
    let mut pages = vec![
        (INDEX_JSON.to_owned(), Content::Text(json)),
        (INDEX_MD.to_owned(), Content::Text(index.into_bytes())),
    ];
    if !hardening.is_empty() {
        let page = render::hardening(&hardening).into_bytes();
        pages.push((HARDENING_MD.to_owned(), Content::Text(page)));
    }
    write(root, run, pages).await?;
    Ok(generated)
}

/// Remove what the run's root holds at `path` in its workspace, with everything below
/// it: whether anything was there. A link is removed itself, never what it leads to.
async fn clear(root: &RootFiles, path: String) -> Result<bool> {
    let [held] = root
        .resolve_each([(path.into(), PathKind::Removable)])
        .await?;
    match held.found {
        Ok(held) => {
            root.remove(held.path, true).await??;
            Ok(true)
        }
        Err(Failure {
            fault: Fault::Os(error),
            ..
        }) if error.kind == IoKind::NotFound => Ok(false),
        Err(failure) => Err(failure.into()),
    }
}

/// Write `files` on the run's root, each at its path below the run's reports: text as it
/// renders, an artifact as a copy of the file the run's artifacts hold, which stays where
/// it is.
async fn write(root: &RootFiles, run: SessionId, files: Vec<(String, Content<'_>)>) -> Result<()> {
    let (reports, artifacts) = (files::reports(run), files::artifacts(run));
    let written =
        (files.iter()).map(|(path, _)| (format!("{reports}/{path}").into(), PathKind::Writable));
    let copied = files.iter().filter_map(|(_, content)| match content {
        Content::Artifact(artifact) => {
            let source = format!("{artifacts}/{}", artifact.reference);
            Some((source.into(), PathKind::Existing))
        }
        Content::Text(_) => None,
    });
    let resolved = root.resolve(written.chain(copied).collect()).await?;
    let mut resolved = resolved.into_iter().map(|sought| sought.found);
    let destinations: Vec<_> = resolved.by_ref().take(files.len()).collect();
    for ((_, content), destination) in files.into_iter().zip(destinations) {
        let destination = destination?.path;
        match content {
            Content::Text(bytes) => root.write(destination, bytes).await??,
            Content::Artifact(_) => {
                let source = resolved.next().expect("a resolution for each artifact")?;
                root.copy(source.path, destination).await??
            }
        };
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{fs, os::unix::fs::symlink, path::PathBuf};

    use skyhook_display::identity::AgentId;

    use super::*;
    /// Assessed below the fixture run's threshold.
    const MEDIUM: &str = "CVSS:4.0/AV:L/AC:L/AT:N/PR:N/UI:A/VC:L/VI:N/VA:N/SC:N/SI:N/SA:N";

    use crate::{
        store::{
            Begin, Edge, FlawStatus, Listed, NewTest, PremiseScope, PremiseStatus, StatusChange,
            TestArtifact, TestResult, Verdict,
            tests::{
                self, HIGH, Scenario, assess, candidate, flaw, revalidate, text, validated, verdict,
            },
        },
        tools::tests::{Fixture as Session, Tap, bounded, capabilities},
    };

    /// A session with a validated scenario whose root flaw is reported.
    struct Fixture {
        session: Session,
        /// The workspace of the session's root, and its files.
        workspace: PathBuf,
        root: RootFiles,
        store: Store,
        actor: AgentId,
        scenario: Scenario,
        /// What a served root is asked for.
        tap: std::sync::Arc<Tap>,
    }

    impl Fixture {
        /// On a root in the session's own process.
        async fn new() -> Self {
            Self::rooted(None).await
        }

        /// On a root `served` from another directory through a connector, or on one in
        /// the session's own process.
        async fn rooted(served: Option<&std::path::Path>) -> Self {
            let tap = std::sync::Arc::<Tap>::default();
            let session = match served {
                Some(served) => Session::served(capabilities([]), served, tap.clone()).await,
                None => Session::new(capabilities([])).await,
            };
            let root = session.files().await;
            let workspace = served.unwrap_or(session.root.path()).to_owned();
            let store = Store::of_session(session.session.store().extension()).unwrap();
            let actor = session.session.root_agent().clone();
            let scenario = validated(&store, &actor, "parser");
            let fixture = Self {
                session,
                workspace,
                root,
                store,
                actor,
                scenario,
                tap,
            };
            fixture.report("Unchecked size in the parser");
            fixture
        }

        fn report(&self, title: &str) {
            let body = text("## Summary\n\nAn untrusted length reaches an unchecked copy.");
            (self.store)
                .report(&self.actor, self.scenario.flaw, &text(title), &body)
                .unwrap();
        }

        async fn generate(&self) -> Generated {
            generate(&self.store, &self.root).await.unwrap()
        }

        /// The run's reports on its root.
        fn reports(&self) -> PathBuf {
            self.workspace.join(files::reports(self.store.id()))
        }

        /// The root flaw's folder in the run's reports.
        fn folder(&self) -> PathBuf {
            self.reports().join(self.scenario.flaw.to_string())
        }

        fn listing(&self) -> Vec<String> {
            let mut names: Vec<_> = (fs::read_dir(self.reports()).unwrap())
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .collect();
            names.sort();
            names
        }
    }

    /// `reports/` holds only current reports: a root's folder is written again as its report
    /// stands, one replaced by a link is replaced without being followed, anything else
    /// placed there goes, and a root whose report went stale leaves until its report is
    /// written again. The index sets each report's title as a link's text whatever it holds,
    /// and a `reports/` that is itself a link is replaced, never written through.
    #[tokio::test]
    async fn generation_keeps_reports_to_the_current_findings() {
        let fixture = Fixture::new().await;
        let flaw = fixture.scenario.flaw;
        assert_eq!(fixture.generate().await.reports, [flaw]);
        let readme = fixture.folder().join("README.md");
        let root = flaw.to_string();
        fs::write(fixture.folder().join("stray"), "foreign").unwrap();
        fixture.report("Unchecked size in the parser, revised");
        fixture.generate().await;
        assert!(fs::read_to_string(&readme).unwrap().contains("revised"));
        assert!(!fixture.folder().join("stray").exists());
        assert_eq!(fixture.listing(), [root.as_str(), "index.json", "index.md"]);

        let elsewhere = fixture.workspace.join("elsewhere");
        fs::create_dir(&elsewhere).unwrap();
        fs::remove_dir_all(fixture.folder()).unwrap();
        symlink(&elsewhere, fixture.folder()).unwrap();
        fs::write(fixture.reports().join("notes.txt"), "foreign").unwrap();
        fixture.generate().await;
        assert_eq!(fs::read_dir(&elsewhere).unwrap().count(), 0);
        assert!(fixture.folder().join("finding.json").is_file());
        assert_eq!(fixture.listing(), [root.as_str(), "index.json", "index.md"]);

        let candidate = fixture.scenario.candidate;
        revalidate(&fixture.store, candidate);
        fixture.generate().await;
        assert_eq!(fixture.listing(), ["index.json", "index.md"]);
        fixture.report("Copy [past](http://x) | the end");
        assert_eq!(fixture.generate().await.reports, [flaw]);
        let index = fs::read_to_string(fixture.reports().join(INDEX_MD)).unwrap();
        assert!(
            index.contains(&format!(
                "Copy \\[past\\](http://x) \\| the end]({root}/README.md)"
            )),
            "{index}"
        );

        fs::remove_dir_all(fixture.reports()).unwrap();
        symlink(&elsewhere, fixture.reports()).unwrap();
        fixture.generate().await;
        assert_eq!(fs::read_dir(&elsewhere).unwrap().count(), 0);
        assert!(readme.is_file() && !fixture.reports().is_symlink());
    }

    /// On a root its host's connector serves from another directory, a test's artifacts
    /// are hashed and copied where that root keeps them: the run's reports appear in the
    /// served workspace, each artifact by role beside the checksum its test recorded,
    /// which is the file's, and a confirmation shows the artifacts it lacks. A root whose
    /// artifact is gone by then is left out and reported.
    #[tokio::test]
    async fn a_tests_artifacts_are_hashed_and_copied_on_the_runs_root() {
        let served = tempfile::tempdir().unwrap();
        let fixture = Fixture::rooted(Some(served.path())).await;
        let run = fixture.store.id();
        let payload = (served.path().join(files::artifacts(run))).join("poc/payload.bin");
        fs::create_dir_all(payload.parent().unwrap()).unwrap();
        fs::write(&payload, "payload").unwrap();
        let test = NewTest {
            candidate: fixture.scenario.candidate,
            result: TestResult::Confirmed,
            note: text("ran the payload twice"),
            environment: None,
            artifacts: vec![TestArtifact {
                reference: "poc/payload.bin".parse().unwrap(),
                role: ArtifactRole::Attack,
            }],
        };
        let digests = files::digests(&fixture.root, run, &test.artifacts);
        let digests = digests.await.unwrap();
        let test = (fixture.store.record_test(&fixture.actor, &test, &digests)).unwrap();
        fixture.report("Unchecked size in the parser");
        let flaw = fixture.scenario.flaw;
        assert_eq!(fixture.generate().await.reports, [flaw]);
        assert!(!fixture.session.root.path().join(".skyhook").exists());
        let folder = fixture.folder().join(format!("test-{test}"));
        assert_eq!(
            fs::read(folder.join("attack/payload.bin")).unwrap(),
            b"payload"
        );
        assert_eq!(
            fs::read_to_string(folder.join("SHA256SUMS")).unwrap(),
            format!("{}  attack/payload.bin\n", BlobDigest::of(b"payload"))
        );
        let page = fs::read_to_string(folder.join("test.md")).unwrap();
        assert!(page.contains("confirmed, no control artifact"), "{page}");

        fs::remove_file(&payload).unwrap();
        let generated = fixture.generate().await;
        let unwritten: Vec<_> = (generated.unwritten.iter().map(|left| left.root)).collect();
        assert_eq!((generated.reports, unwritten), (vec![], vec![flaw]));
        assert!(!fixture.folder().exists());
    }

    /// A confirmed flaw no finding reports is listed in `hardening.md`, which the index links:
    /// with why no chain was found while no validated candidate holds it, then with the
    /// candidate and its severity once one validated below the threshold does; the list goes
    /// once a reported scenario holds it.
    #[tokio::test]
    async fn unreported_confirmed_flaws_are_listed_as_hardening() {
        let fixture = Fixture::new().await;
        let (store, actor, scenario) = (&fixture.store, &fixture.actor, &fixture.scenario);
        let apart = flaw(store, actor, scenario.component);
        tests::within(store, &Begin::Chain(Listed::of([apart])), |agent| {
            let confirmed = StatusChange::Flaw {
                id: apart,
                status: FlawStatus::Confirmed,
            };
            store
                .set_status(agent, confirmed, &text("no leak path"))
                .unwrap();
        });
        fixture.generate().await;
        let read = |name| fs::read_to_string(fixture.reports().join(name)).unwrap();
        assert!(read(INDEX_MD).contains("[Hardening](hardening.md)"));
        let page = read(HARDENING_MD);
        assert!(
            page.contains(&format!("| {apart} | unbounded copy |")),
            "{page}"
        );
        assert!(page.contains("no leak path"), "{page}");

        let holder = candidate(store, actor, scenario.path, &[apart]);
        for (vector, below) in [(MEDIUM, true), (HIGH, false)] {
            assess(store, holder, vector);
            verdict(store, holder, Verdict::Validated);
            fixture.generate().await;
            if below {
                let page = read(HARDENING_MD);
                let row =
                    format!("| {apart} | unbounded copy | `lib.c:7-7` |  | {holder} | medium |");
                assert!(page.contains(&row), "{page}");
            }
        }
        assert!(!fixture.reports().join(HARDENING_MD).exists());
        assert!(!read(INDEX_MD).contains(HARDENING_MD));
    }

    /// A conditional scenario's row names the premises the user left open that it rests on, as
    /// its record does.
    #[tokio::test]
    async fn a_conditional_scenario_names_the_premises_it_rests_on() {
        let fixture = Fixture::new().await;
        let (store, actor, scenario) = (&fixture.store, &fixture.actor, &fixture.scenario);
        let other = tests::path(store, actor, "other", &[scenario.component]);
        let conditional = candidate(store, actor, other, &[scenario.flaw]);
        tests::sweep(store, other);
        let open = tests::premise(store, actor, PremiseScope::Deployment);
        let rests = Edge::PathPremise {
            path: other,
            premise: open,
        };
        store.relink(actor, &[rests], &[]).unwrap();
        let left = StatusChange::Premise {
            id: open,
            status: PremiseStatus::Undecided,
        };
        store.set_status(actor, left, &text("left open")).unwrap();
        assess(store, conditional, HIGH);
        verdict(store, conditional, Verdict::Unproven);
        let artifacts = fixture.workspace.join(files::artifacts(store.id()));
        fs::create_dir_all(&artifacts).unwrap();
        for name in ["attack.txt", "control.txt"] {
            fs::write(artifacts.join(name), name).unwrap();
        }
        tests::test(store, actor, conditional, TestResult::Confirmed);
        fixture.report("Unchecked size in the parser");
        fixture.generate().await;
        let readme = fs::read_to_string(fixture.folder().join("README.md")).unwrap();
        let cell = format!("| conditional on {open} the length is checked |");
        assert!(readme.contains(&cell), "{readme}");
        let finding = fs::read(fixture.folder().join("finding.json")).unwrap();
        let finding: serde_json::Value = serde_json::from_slice(&finding).unwrap();
        let conditions: Vec<_> = (finding["scenarios"].as_array().unwrap().iter())
            .map(|scenario| scenario["conditions"].as_array().unwrap().len())
            .collect();
        assert_eq!(conditions, [0, 1]);
    }

    /// A generation whose caller stops waiting while the root has yet to remove the old
    /// `reports/` keeps its turn until it has removed and rewritten them: a retry asking
    /// meanwhile removes only after that rewrite, and keeps the reports it writes.
    #[tokio::test]
    async fn a_retry_after_a_cancelled_generation_keeps_its_reports() {
        let served = tempfile::tempdir().unwrap();
        let fixture = Fixture::rooted(Some(served.path())).await;
        let flaw = fixture.scenario.flaw;
        assert_eq!(fixture.generate().await.reports, [flaw]);
        let generations = Generations::default();
        let generation = || {
            let (generations, store) = (generations.clone(), fixture.store.clone());
            let root = fixture.root.clone();
            async move { generations.generate(&store, &root).await.unwrap().reports }
        };
        fixture.tap.asked();
        let release = fixture.tap.hold_removal();
        let cancelled = tokio::spawn(generation());
        fixture.tap.removal_held().await;
        cancelled.abort();
        assert!(bounded(cancelled).await.unwrap_err().is_cancelled());
        let mut retry = std::pin::pin!(generation());
        assert!(futures_util::poll!(&mut retry).is_pending());
        release.send(()).unwrap();
        assert_eq!(bounded(retry).await, [flaw]);
        assert!(fixture.folder().join("README.md").is_file());
        let asked = fixture.tap.asked();
        let removals = asked.iter().enumerate().filter(|(_, op)| *op == "Remove");
        let [first, second] = removals.map(|(at, _)| at).collect::<Vec<_>>()[..] else {
            panic!("two removals: {asked:?}");
        };
        assert!(
            asked[first..second].contains(&"Write".to_owned()),
            "{asked:?}"
        );
    }
}
