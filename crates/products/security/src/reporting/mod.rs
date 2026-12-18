//! The run's `reports/` as a projection of the store: [`generate`] renders a folder per
//! root flaw whose finding reports its scenarios as they stand, holding its report and a
//! folder per test it states with that test's artifacts, a hardening list of the confirmed
//! flaws no finding covers, and an index accounting also for roots without a current
//! report. All are staged, verified and published together on the session's root.

mod document;
mod prose;
mod render;

use self::document::*;

use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;
use skyhook::tool::{RootFiles, ToolError};
use skyhook_base::failure::IoKind;
use skyhook_base::failure::{Failure, Fault};
use skyhook_display::identity::SessionId;
use skyhook_media::BlobDigest;
use skyhook_worker::op::PathKind;

use crate::{
    cvss::{Cvss40, Severity},
    files,
    store::{
        self, ArtifactReference, ArtifactRole, Asked, CandidateId, ConfidenceTier, CurrentReport,
        FindingId, FlawId, Hardening, Limits, Phase, PremiseRef, RecordedArtifact,
        ReportedScenario, ReportedTest, Reporting, Status, Store, Summary, Unpublished,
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
    #[error("artifact {0}: copy does not match the recorded SHA-256")]
    Checksum(ArtifactReference),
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
            error @ (Error::Store(_) | Error::Json(_) | Error::Checksum(_)) => Self::failed(error),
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
    /// Those of `reports` whose scenarios all stand unproven: reported, but no finding.
    pub(crate) unproven: Vec<FlawId>,
    pub(crate) unwritten: Vec<Unwritten>,
}

const INDEX_MD: &str = "index.md";
const INDEX_JSON: &str = "index.json";
const HARDENING_MD: &str = "hardening.md";

/// A run's generations take turns so an earlier snapshot cannot land after a later one.
#[derive(Clone, Default)]
pub(crate) struct Generations(std::sync::Arc<tokio::sync::Mutex<()>>);

impl Generations {
    /// [`generate`] in the next turn. A caller that stops waiting once the turn is taken
    /// leaves the generation to run to its end in that turn, which its own task holds:
    /// what it asked of the root, publication included, goes on there whatever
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

/// Render the store snapshot beside `reports/`. Nothing from it goes live until
/// every folder and the index are ready and every artifact matches its record.
async fn generate(store: &Store, root: &RootFiles) -> Result<Generated> {
    let reader = store.clone();
    let snapshot = store.reading(move || reader.reporting()).await?;
    let run = store.id();
    let [reports] = root
        .resolve_each([(files::reports(run).into(), PathKind::Removable)])
        .await?;
    let path = match reports.found {
        Ok(directory) => directory.path,
        Err(Failure {
            fault: Fault::Os(error),
            ..
        }) if error.kind == IoKind::NotFound => {
            if snapshot.is_empty() {
                return Ok(Generated::default());
            }
            reports.spelled
        }
        Err(failure) => return Err(failure.into()),
    };
    let stage = root.stage(path.clone()).await??;
    match render(root, stage.as_str(), run, snapshot).await {
        Ok(generated) if generated.unwritten.is_empty() => {
            root.publish(path, stage).await??;
            Ok(generated)
        }
        result => {
            // A failed attempt never owns anything in the published directory.
            let _ = root.remove(stage, true).await;
            result
        }
    }
}

async fn render(
    root: &RootFiles,
    stage: &str,
    run: SessionId,
    snapshot: Reporting,
) -> Result<Generated> {
    let artifacts = files::artifacts(run);
    let mut generated = Generated::default();
    let mut entries = Vec::new();
    for report in &snapshot.reports {
        let (id, document) = (report.root, document(run, report));
        let folder = format!("{stage}/{id}");
        match write(root, &folder, &artifacts, layout(&document)?).await {
            Ok(()) => {
                generated.reports.push(id);
                if document.headline.unproven() {
                    generated.unproven.push(id);
                }
                entries.push(IndexEntry {
                    root: id,
                    finding: report.finding,
                    title: &report.title,
                    severity: document.severity,
                    headline: document.headline,
                    report: format!("{id}/README.md"),
                });
            }
            Err(error @ (Error::File(_) | Error::Checksum(_))) => {
                generated.unwritten.push(Unwritten {
                    root: id,
                    error: error.to_string(),
                });
            }
            Err(error) => return Err(error),
        }
    }
    if !generated.unwritten.is_empty() {
        return Ok(Generated {
            unwritten: generated.unwritten,
            ..Generated::default()
        });
    }
    let mut json = serde_json::to_vec_pretty(&Index {
        format_version: 7,
        reports: &entries,
        pending: &snapshot.pending,
        stale: &snapshot.stale,
        hardening: &snapshot.hardening,
        limits: IndexLimits::of(&snapshot.limits),
    })?;
    json.push(b'\n');
    let index = render::index(&entries, &snapshot);
    let mut pages = vec![
        (INDEX_JSON.to_owned(), Content::Text(json)),
        (INDEX_MD.to_owned(), Content::Text(index.into_bytes())),
    ];
    if !snapshot.hardening.is_empty() {
        let page = render::hardening(&snapshot.hardening).into_bytes();
        pages.push((HARDENING_MD.to_owned(), Content::Text(page)));
    }
    write(root, stage, &artifacts, pages).await?;
    Ok(generated)
}

/// Resolve each destination and any source together in file order. Copy on the
/// root and hash the copies as one batch: a check of the sources would miss a
/// change between checking a file and copying it.
async fn write(
    root: &RootFiles,
    folder: &str,
    artifacts: &str,
    files: Vec<(String, Content<'_>)>,
) -> Result<()> {
    let mut paths = Vec::with_capacity(files.len());
    for (name, content) in &files {
        let destination = format!("{folder}/{name}");
        paths.push((destination.into(), PathKind::Writable));
        if let Content::Artifact(artifact) = content {
            let source = format!("{artifacts}/{}", artifact.reference);
            paths.push((source.into(), PathKind::Existing));
        }
    }
    let mut resolved = root.resolve(paths).await?.into_iter();
    let mut next = || resolved.next().expect("a resolution for each path").found;
    let mut copies = Vec::new();
    let mut expected = Vec::new();
    for (_, content) in files {
        let destination = next()?.path;
        match content {
            Content::Text(bytes) => {
                root.write(destination, bytes).await??;
            }
            Content::Artifact(artifact) => {
                root.copy(next()?.path, destination.clone()).await??;
                copies.push(destination);
                expected.push(artifact);
            }
        }
    }
    if !copies.is_empty() {
        let actual = root.digest(copies).await??;
        for (artifact, digest) in expected.into_iter().zip(actual) {
            if artifact.digest != digest {
                return Err(Error::Checksum(artifact.reference.clone()));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{fs, os::unix::fs::symlink, path::PathBuf};

    use skyhook_base::failure::Effects;
    use skyhook_display::identity::AgentId;

    use serde_json::json;

    use super::*;
    /// Assessed below the fixture run's threshold.
    const MEDIUM: &str = "CVSS:4.0/AV:L/AC:L/AT:N/PR:N/UI:A/VC:L/VI:N/VA:N/SC:N/SI:N/SA:N";
    /// Assessed at the fixture run's threshold, less severe than `HIGH`.
    const LOCAL: &str = "CVSS:4.0/AV:L/AC:L/AT:N/PR:N/UI:N/VC:H/VI:H/VA:H/SC:N/SI:N/SA:N";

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

        /// Both indexes and the pages the JSON index links to, as a reader finds them.
        fn published(&self) -> Vec<Vec<u8>> {
            let read = |name: &str| fs::read(self.reports().join(name)).unwrap();
            let index = read(INDEX_JSON);
            let json: serde_json::Value = serde_json::from_slice(&index).unwrap();
            let mut bytes = vec![index, read(INDEX_MD)];
            for row in json["reports"].as_array().unwrap() {
                bytes.push(read(row["report"].as_str().unwrap()));
            }
            bytes
        }
    }

    /// The entire folder is generated output, whether it predates generation,
    /// holds edits beside the current reports or holds reports now stale.
    #[tokio::test]
    async fn generation_keeps_reports_to_the_current_findings() {
        let fixture = Fixture::new().await;
        let flaw = fixture.scenario.flaw;
        fs::create_dir_all(fixture.reports()).unwrap();
        let index = fixture.reports().join(INDEX_MD);
        fs::write(&index, "my index").unwrap();
        assert_eq!(fixture.generate().await.reports, [flaw]);
        let root = flaw.to_string();
        assert!(
            fs::read_to_string(&index)
                .unwrap()
                .contains(&format!("{root}/README.md"))
        );
        let readme = fixture.folder().join("README.md");
        let notes = fixture.reports().join("notes.txt");
        let stray = fixture.folder().join("stray");
        fs::write(&notes, "top level").unwrap();
        fs::write(&stray, "unrelated").unwrap();
        fs::write(&readme, "hand edited").unwrap();
        fixture.report("Unchecked size in the parser, revised");
        fixture.generate().await;
        assert!(fs::read_to_string(&readme).unwrap().contains("revised"));
        assert!(!notes.exists() && !stray.exists());

        revalidate(&fixture.store, fixture.scenario.candidate);
        fs::write(&readme, "edited before retirement").unwrap();
        fixture.generate().await;
        assert!(!fixture.folder().exists());
        fixture.report("Copy [past](http://x) | the end");
        assert_eq!(fixture.generate().await.reports, [flaw]);
        let index = fs::read_to_string(fixture.reports().join(INDEX_MD)).unwrap();
        assert!(
            index.contains(&format!(
                "Copy \\[past\\](http://x) \\| the end]({root}/README.md)"
            )),
            "{index}"
        );

        let elsewhere = fixture.workspace.join("elsewhere");
        fs::create_dir(&elsewhere).unwrap();
        fs::remove_dir_all(fixture.folder()).unwrap();
        symlink(&elsewhere, fixture.folder()).unwrap();
        fs::write(elsewhere.join("notes"), "outside").unwrap();
        fixture.generate().await;
        assert!(readme.is_file());
        fs::remove_dir_all(fixture.reports()).unwrap();
        symlink(&elsewhere, fixture.reports()).unwrap();
        let error = generate(&fixture.store, &fixture.root).await.unwrap_err();
        let Error::File(failed) = error else {
            panic!("{error}")
        };
        assert_eq!(failed.effects, Some(Effects::Unchanged));
        assert!(matches!(failed.fault, Fault::Os(error) if error.kind == IoKind::NotADirectory));
        assert!(fixture.reports().is_symlink());
        assert_eq!(fs::read(elsewhere.join("notes")).unwrap(), b"outside");
        assert_eq!(fs::read_dir(&elsewhere).unwrap().count(), 1);
    }

    /// On a root its host's connector serves from another directory, a test's artifacts
    /// are hashed and copied where that root keeps them: the run's reports appear in the
    /// served workspace, each artifact by role beside the checksum its test recorded,
    /// which is the file's, and a confirmation shows the artifacts it lacks. A preparation
    /// failure leaves the last complete export alone.
    #[tokio::test]
    async fn a_tests_artifacts_are_hashed_and_copied_on_the_runs_root() {
        let served = tempfile::tempdir().unwrap();
        let fixture = Fixture::rooted(Some(served.path())).await;
        let run = fixture.store.id();
        let payload = (served.path().join(files::artifacts(run))).join("poc/payload.bin");
        fs::create_dir_all(payload.parent().unwrap()).unwrap();
        fs::write(&payload, "payload").unwrap();
        fs::write(payload.with_file_name("log.txt"), "log").unwrap();
        let test = NewTest {
            candidate: fixture.scenario.candidate,
            result: TestResult::Confirmed,
            note: text("ran the payload twice"),
            environment: None,
            artifacts: vec![
                TestArtifact {
                    reference: "poc/payload.bin".parse().unwrap(),
                    role: ArtifactRole::Attack,
                },
                TestArtifact {
                    reference: "poc/log.txt".parse().unwrap(),
                    role: ArtifactRole::Notes,
                },
            ],
        };
        let digests = files::digests(&fixture.root, run, &test.artifacts);
        let digests = digests.await.unwrap();
        let test = (fixture.store.record_test(&fixture.actor, &test, &digests)).unwrap();
        fixture.report("Unchecked size in the parser");
        let flaw = fixture.scenario.flaw;
        fs::write(&payload, "changed").unwrap();
        let failed = fixture.generate().await;
        assert!(failed.reports.is_empty());
        let [error] = failed.unwritten.as_slice() else {
            panic!("{failed:?}")
        };
        assert_eq!(error.root, flaw);
        assert!(error.error.contains("poc/payload.bin"), "{error:?}");
        assert!(!fixture.reports().exists());
        fs::write(&payload, "payload").unwrap();
        assert_eq!(fixture.generate().await.reports, [flaw]);
        assert!(!fixture.session.root.path().join(".skyhook").exists());
        let folder = fixture.folder().join(format!("test-{test}"));
        assert_eq!(
            fs::read(folder.join("attack/payload.bin")).unwrap(),
            b"payload"
        );
        assert_eq!(fs::read(folder.join("notes/log.txt")).unwrap(), b"log");
        assert_eq!(
            fs::read_to_string(folder.join("SHA256SUMS")).unwrap(),
            format!(
                "{}  notes/log.txt\n{}  attack/payload.bin\n",
                BlobDigest::of(b"log"),
                BlobDigest::of(b"payload")
            )
        );
        let page = fs::read_to_string(folder.join("test.md")).unwrap();
        assert!(page.contains("confirmed, no control artifact"), "{page}");

        let notes = fixture.reports().join("notes");
        fs::write(&notes, "unrelated").unwrap();
        fs::write(fixture.folder().join("README.md"), "hand edited").unwrap();
        let published = fixture.published();
        let other = validated(&fixture.store, &fixture.actor, "lexer").flaw;
        fixture
            .store
            .report(
                &fixture.actor,
                other,
                &text("Lexer"),
                &text("A separate report."),
            )
            .unwrap();
        let unchanged = || {
            assert_eq!(fixture.published(), published);
            assert_eq!(fs::read(&notes).unwrap(), b"unrelated");
            assert!(!fixture.reports().join(other.to_string()).exists());
            assert_eq!(
                fs::read(folder.join("attack/payload.bin")).unwrap(),
                b"payload"
            );
        };
        fixture.report("New title");
        fs::write(&payload, "another").unwrap();
        let changed = fixture.generate().await;
        assert!(changed.reports.is_empty());
        assert_eq!(changed.unwritten[0].root, flaw);
        unchanged();
        fs::remove_file(&payload).unwrap();
        let generated = fixture.generate().await;
        let unwritten: Vec<_> = (generated.unwritten.iter().map(|left| left.root)).collect();
        assert_eq!((generated.reports, unwritten), (vec![], vec![flaw]));
        unchanged();

        // All the new files are ready, but the root cannot remove a tree with a live database.
        fs::write(&payload, "payload").unwrap();
        let db = fixture.reports().join("notes.db");
        let live = skyhook_worker::fs::live::Held::new(&db, std::time::Duration::ZERO).unwrap();
        let error = generate(&fixture.store, &fixture.root).await.unwrap_err();
        let Error::File(failed) = error else {
            panic!("{error}")
        };
        assert_eq!(failed.fault, Fault::Live);
        assert_eq!(failed.effects, Some(Effects::Unchanged));
        unchanged();
        drop(live);
        assert_eq!(fixture.generate().await.reports, [flaw, other]);
        assert_ne!(fixture.published(), published);
        assert!(!notes.exists());
        assert!(
            fs::read_to_string(fixture.folder().join("README.md"))
                .unwrap()
                .contains("New title")
        );
    }

    /// A confirmed flaw no finding covers is listed in `hardening.md`, which the index links:
    /// with why no chain was found while no validated candidate holds it, then with the
    /// candidate and its severity once one validated below the threshold does; an unproven
    /// candidate holding it leaves it listed, and the list goes once a validated scenario does.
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

        let other = tests::path(store, actor, "other", &[scenario.component]);
        let holder = candidate(store, actor, other, &[apart]);
        let code = tests::premise(store, actor, PremiseScope::Code);
        let rests = Edge::PathPremise {
            path: other,
            premise: code,
        };
        store.relink(actor, &[rests], &[]).unwrap();
        assess(store, holder, HIGH);
        verdict(store, holder, Verdict::Unproven);
        fixture.generate().await;
        let row = format!("| {apart} | unbounded copy |");
        assert!(read(HARDENING_MD).contains(&row), "an unproven holder");
        let index: serde_json::Value = serde_json::from_str(&read(INDEX_JSON)).unwrap();
        assert_eq!(index["pending"][0]["root"], json!(apart));
        assert_eq!(index["pending"][0]["unproven"], true);
        tests::decide(store, code, PremiseStatus::Holds);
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

    /// The first export can consist entirely of index entries. Two scenarios share a
    /// pending root and another flaw, while an older report has gone stale.
    #[tokio::test]
    async fn the_index_accounts_for_each_reportable_root_without_a_current_report() {
        let fixture = Fixture::new().await;
        let (store, actor) = (&fixture.store, &fixture.actor);
        let stale = fixture.scenario.flaw;
        revalidate(store, fixture.scenario.candidate);
        let pending = tests::scenario(store, actor, "second");
        let root = pending.flaw;
        let other = flaw(store, actor, pending.component);
        tests::judge(store, other, FlawStatus::Confirmed);
        for _ in 0..2 {
            let id = candidate(store, actor, pending.path, &[root, other]);
            assess(store, id, HIGH);
            verdict(store, id, Verdict::Validated);
        }
        assert!(fixture.generate().await.reports.is_empty());
        let read = |name| fs::read_to_string(fixture.reports().join(name)).unwrap();
        let index = || serde_json::from_str::<serde_json::Value>(&read(INDEX_JSON)).unwrap();
        let first = index();
        assert_eq!(first["reports"], json!([]));
        assert_eq!(first["hardening"], json!([]));
        assert_eq!(
            first["pending"],
            json!([{
                "root": root, "title": "unbounded copy", "other_flaws": [other], "unproven": false
            }])
        );
        let markdown = read(INDEX_MD);
        let (_, pending) = markdown.split_once("## Pending").unwrap();
        let (pending, outdated) = pending.split_once("## Stale").unwrap();
        assert!(pending.contains(&format!("| {root} | unbounded copy | {other} |")));
        assert!(outdated.contains(&format!("| {stale} | unbounded copy |")));

        let report = |root| {
            store
                .report(actor, root, &text("Updated"), &text("Body"))
                .unwrap()
        };
        let finding = report(stale);
        assert_eq!(
            first["stale"],
            json!([{
                "root": stale, "title": "unbounded copy", "other_flaws": [],
                "finding": finding, "unproven": false
            }])
        );
        report(root);
        assert_eq!(fixture.generate().await.reports, [stale, root]);
        let updated = index();
        assert_eq!(updated["pending"], json!([]));
        assert_eq!(updated["stale"], json!([]));
    }

    /// A conditional scenario's row names the premises the user left open that it rests on, as
    /// its record does; an unproven one, listed after those established however severe and
    /// taking neither the headline nor the severity, names those it waits on.
    #[tokio::test]
    async fn a_scenarios_row_names_the_premises_it_rests_on() {
        let fixture = Fixture::new().await;
        let (store, actor, scenario) = (&fixture.store, &fixture.actor, &fixture.scenario);
        assess(store, scenario.candidate, LOCAL);
        verdict(store, scenario.candidate, Verdict::Validated);
        let branch = |name| {
            let path = tests::path(store, actor, name, &[scenario.component]);
            tests::sweep(store, path);
            (path, candidate(store, actor, path, &[scenario.flaw]))
        };
        let ((other, conditional), (severe, unproven)) = (branch("other"), branch("severe"));
        let code = tests::premise(store, actor, PremiseScope::Code);
        let [open, unanswered] =
            [(); 2].map(|_| tests::premise(store, actor, PremiseScope::Deployment));
        let rests = [(other, open), (severe, code), (severe, unanswered)]
            .map(|(path, premise)| Edge::PathPremise { path, premise });
        store.relink(actor, &rests, &[]).unwrap();
        let left = StatusChange::Premise {
            id: open,
            status: PremiseStatus::Undecided,
        };
        store.set_status(actor, left, &text("left open")).unwrap();
        for (id, vector) in [(conditional, LOCAL), (unproven, HIGH)] {
            assess(store, id, vector);
            verdict(store, id, Verdict::Unproven);
        }
        let artifacts = fixture.workspace.join(files::artifacts(store.id()));
        fs::create_dir_all(&artifacts).unwrap();
        for name in ["attack.txt", "control.txt"] {
            fs::write(artifacts.join(name), name).unwrap();
        }
        tests::test(store, actor, conditional, TestResult::Confirmed);
        fixture.report("Unchecked size in the parser");
        fixture.generate().await;
        let readme = fs::read_to_string(fixture.folder().join("README.md")).unwrap();
        let checked = "the length is checked";
        for cell in [
            format!("| conditional on {open} {checked} |"),
            format!("| unproven on {code} {checked}; {unanswered} {checked} (deployment) |"),
        ] {
            assert!(readme.contains(&cell), "{readme}");
        }
        let finding = fs::read(fixture.folder().join("finding.json")).unwrap();
        let finding: serde_json::Value = serde_json::from_slice(&finding).unwrap();
        let listed: Vec<_> = (finding["scenarios"].as_array().unwrap().iter())
            .map(|scenario| scenario["candidate"].clone())
            .collect();
        assert_eq!(
            listed,
            [scenario.candidate, conditional, unproven].map(|id| json!(id))
        );
        let headline = (&finding["headline"]["candidate"], &finding["severity"]);
        assert_eq!(headline, (&json!(conditional), &json!("high")));
    }

    /// A root whose scenarios all stand unproven is reported apart from the findings, in the
    /// index and in what a generation returns, and the index states what bounded the run: its
    /// work, and the phases its session cannot work.
    #[tokio::test]
    async fn an_unproven_root_is_listed_apart_beside_the_runs_limits() {
        let fixture = Fixture::new().await;
        let (store, actor, parser) = (&fixture.store, &fixture.actor, fixture.scenario.flaw);
        let lexer = tests::scenario(store, actor, "lexer");
        let code = tests::premise(store, actor, PremiseScope::Code);
        let rests = Edge::FlawPremise {
            flaw: lexer.flaw,
            premise: code,
        };
        store.relink(actor, &[rests], &[]).unwrap();
        assess(store, lexer.candidate, HIGH);
        verdict(store, lexer.candidate, Verdict::Unproven);
        let body = text("## Summary\n\nThis report establishes no vulnerability.");
        (store.report(actor, lexer.flaw, &text("Lexer overflow"), &body)).unwrap();
        let live = crate::capabilities::SecurityCapability::Live.capability();
        let blocked = skyhook_display::tool::policy::CapabilitySet::from_iter([live]);
        (store.open_run(None, &tests::workable_blocking(blocked))).unwrap();
        let generated = fixture.generate().await;
        assert_eq!(
            (generated.reports, generated.unproven),
            (vec![parser, lexer.flaw], vec![lexer.flaw])
        );
        let index = fs::read_to_string(fixture.reports().join(INDEX_MD)).unwrap();
        let (findings, unproven) = index.split_once("## Unproven").unwrap();
        let row = |root| format!("| {root} | [");
        assert!(findings.contains(&row(parser)) && !findings.contains(&row(lexer.flaw)));
        assert!(unproven.contains(&row(lexer.flaw)), "{index}");
        let plan = store.run_facts().unwrap().summary.line();
        assert!(index.contains(&format!("- Work: {plan}.")), "{index}");
        let json = fs::read(fixture.reports().join(INDEX_JSON)).unwrap();
        let json: serde_json::Value = serde_json::from_slice(&json).unwrap();
        assert_eq!(json["limits"]["unworkable"], json!(["test"]));
    }

    /// Stopping the caller before publication does not release its turn. The old
    /// export remains usable up to the first publication, then the retry replaces it.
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
        let original = fixture.published();
        fixture.report("First update");
        let release = fixture.tap.hold_publication();
        let cancelled = tokio::spawn(generation());
        fixture.tap.publication_held().await;
        cancelled.abort();
        assert!(bounded(cancelled).await.unwrap_err().is_cancelled());
        assert_eq!(fixture.published(), original);
        fixture.report("Second update");
        let mut retry = std::pin::pin!(generation());
        assert!(futures_util::poll!(&mut retry).is_pending());
        let finish = fixture.tap.hold_publication();
        release.send(()).unwrap();
        tokio::select! {
            () = fixture.tap.publication_held() => (),
            _ = &mut retry => panic!("retry finished before publication"),
        }
        let read = || fs::read_to_string(fixture.folder().join("README.md")).unwrap();
        assert!(read().contains("First update"));
        finish.send(()).unwrap();
        assert_eq!(bounded(retry).await, [flaw]);
        assert!(read().contains("Second update"));
    }
}
