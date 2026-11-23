//! A single root operation with journaled diagnostics and deterministic cleanup.
use crate::OperationError;
use crate::args::{ProductArgs, SourceArgs};
use crate::tether::{Mode, OpenError, Opened};
use skyhook::display::Viewer;
use skyhook::launch::{
    LaunchError,
    request::{ExecutionRequest, InitialInput},
};
use skyhook::product::Product;
use skyhook_display::config::mode::ModeName;
use skyhook_display::identity::HostName;
use skyhook_display::job::JobEnd;
use skyhook_display::product::form::ScopeForm;
use skyhook_display::provider::model::ModelRef;
use skyhook_display::session::SessionPhase;
use skyhook_display::tool::policy::ModeCapabilities;
use skyhook_display::{
    Attendance, Begin, Note, Noted, Opening, Outcome, Place, Prompt, Refusal, Scripted, StartScript,
};
use skyhook_link::stop::{Asked, StopRequests};
use std::io::Write;

/// A batch job: its configuration, its session, its root's mode, the capabilities it
/// blocks, its input and the product's options as the command line gave them.
pub struct BatchRequest<A> {
    pub(crate) config: SourceArgs,
    pub(crate) execution: ExecutionRequest,
    /// The model a new session starts on, and a resumed one is switched to.
    pub(crate) model: Option<ModelRef>,
    pub(crate) mode: Option<ModeName>,
    /// Removed from every mode of the configuration, for the root and every child.
    pub(crate) blocked: ModeCapabilities,
    pub(crate) input: InitialInput,
    pub(crate) options: A,
}

/// Why a batch job failed.
#[derive(Debug, thiserror::Error)]
pub enum BatchError {
    #[error(transparent)]
    Start(#[from] OpenError),
    #[error(transparent)]
    Launch(#[from] LaunchError),
    #[error(transparent)]
    Open(#[from] Refusal),
    /// A tethered job lost its server, with what to tell the user.
    #[error("{0}")]
    Lost(String),
    #[error("could not watch for termination signals: {0}")]
    Signals(#[source] std::io::Error),
    /// The job itself failed; its session journals why.
    #[error(transparent)]
    Failed(#[from] Failure),
    #[error("could not record the final status: {0}")]
    Status(Refusal),
    /// The job failed, and recording why failed too.
    #[error("{0}; could not record the final status: {1}")]
    Unrecorded(Box<Failure>, Refusal),
}

#[derive(Debug, thiserror::Error)]
pub enum Failure {
    #[error(transparent)]
    Operation(#[from] OperationError),
    /// The resumed root's model, which the configuration no longer has.
    #[error("unknown model `{0}`; resume with --model to run on another")]
    ModelGone(skyhook_display::provider::model::ModelRef),
    #[error("Interrupted by {0}")]
    Signal(&'static str),
    #[error("{0}; shutdown failed: {1}")]
    Shutdown(Box<Self>, Refusal),
}

/// Run the batch job as `product`'s, by itself or tethered as `mode` says, its UI state in
/// `state_file`, announcing its session id on `announce` before any input is read. What
/// startup warns about the configuration goes to `warn`, before any refusal.
pub async fn run<P: Product<Launch: Default + Sync> + Clone>(
    product: &P,
    request: BatchRequest<impl ProductArgs<P::Launch>>,
    state_file: &str,
    mode: &Mode,
    announce: &mut impl Write,
    warn: &mut impl Write,
) -> Result<(), BatchError> {
    let BatchRequest {
        config,
        execution: request,
        model: explicit,
        mode: named,
        blocked,
        input,
        options,
    } = request;
    let opened = mode.open(product, options, (&config, &request), state_file);
    let opened = opened.await?;
    let product = &product.profile().host;
    for warning in &opened.warnings {
        let warning = skyhook_tools::diagnostic::escape_controls(warning);
        let _ = writeln!(warn, "{product} config: {warning}");
    }
    job(
        opened,
        (request, explicit),
        named,
        blocked,
        input,
        product,
        announce,
    )
    .await
}

/// Open the session of `product`'s job from what `opened` holds, nobody attending it,
/// and run the job's input in it: a new session, unless the request resumes one, in the
/// mode named, if one is, blocking `blocked`. A job that loses its server ends with the
/// server's reason alone.
async fn job(
    opened: Opened,
    (request, explicit): (ExecutionRequest, Option<ModelRef>),
    mode: Option<ModeName>,
    blocked: ModeCapabilities,
    input: InitialInput,
    product: &HostName,
    announce: &mut impl Write,
) -> Result<(), BatchError> {
    let Opened {
        sessions,
        workspace,
        prefs,
        unreadable,
        mut lost,
        unopened,
        ..
    } = opened;
    let sessions = sessions?;
    let mut signals = StopRequests::watch(Asked::TERMINAL).map_err(BatchError::Signals)?;
    let saved = prefs.saved.borrow().clone();
    let attendance = Attendance::Batch;
    let opened = async {
        let (opening, model) = match request.resume {
            Some(session) => (Opening::resume(session, attendance), None),
            None => {
                let catalog = crate::catalog(&sessions, product, attendance, &blocked).await;
                let catalog = catalog.map_err(|refusal| unopened(product, refusal))?;
                let offered = &catalog.catalog;
                let named = crate::tui::StartOn::offered(offered, explicit.clone(), mode.as_ref());
                named.map_err(LaunchError::from)?;
                // A new session runs on the model the command line names, else on the one
                // remembered as a terminal starts on it.
                let remembered = || catalog.model_of(saved.model.as_ref()).clone();
                let model = explicit.clone().unwrap_or_else(remembered);
                let opening = Opening::New {
                    product: product.clone(),
                    place: Place::Own,
                    scope: catalog.form.as_ref().map(ScopeForm::reply),
                    model: model.clone(),
                    mode: mode.clone(),
                    approvals: None,
                    mcp: offered.default_mcp(),
                    attendance,
                    blocked,
                };
                (opening, Some(model))
            }
        };
        Ok::<_, BatchError>((sessions.open(opening).await?, model))
    };
    let opened = tokio::select! {
        opened = signals.unless(opened) => opened,
        said = &mut lost => return Err(BatchError::Lost(said)),
    };
    let (viewer, model) = match opened {
        Ok(opened) => opened?,
        Err(signal) => {
            signals.then_exit(format!("{product}: asked again to stop; exiting at once"));
            sessions.close().await;
            return Err(Failure::Signal(signal).into());
        }
    };
    let facts = viewer.facts();
    let note = |message: String| {
        let agent = facts.root.clone();
        viewer.call(Note { agent, message })
    };

    // This must be the first action after open, before reading a workflow/image or
    // contacting a provider. Flush explicitly so pipe consumers can follow events.
    let announced = writeln!(announce, "{}", facts.id).and_then(|()| announce.flush());
    let outcome = if let Err(error) = announced {
        Err(OperationError::from(error).into())
    } else {
        let operation = async {
            // A resumed session switches to a named model before anything else runs.
            let switched = request.resume.and(explicit.clone());
            viewer.call(Begin { model: switched }).await?;
            let state_warning = unreadable.as_ref().map(ToString::to_string);
            let warnings = viewer.observe().await?.snapshot.warnings;
            for warning in warnings.iter().chain(state_warning.iter()) {
                note(format!("Startup warning: {warning}")).await?;
            }
            if let Some(model) = model.filter(|model| saved.model.as_ref() != Some(model)) {
                prefs.saved.borrow_mut().model = Some(model);
                let (tx, written) = tokio::sync::oneshot::channel();
                prefs.save(move |saved| drop(tx.send(saved.map_err(ToString::to_string))));
                if let Ok(Err(error)) = written.await {
                    note(format!("Could not save model selection: {error}")).await?;
                }
            }
            // A named mode also applies to a resumed session, from this prompt on.
            run_input(&viewer, &workspace, input, mode).await
        };
        tokio::select! {
            // What the operation came to is told before the connection's loss, which then
            // ends the job from one place.
            biased;
            result = operation => result.map_err(|error| match error {
                OperationError::Refused(Refusal::UnknownModel(model))
                    if request.resume.is_some() =>
                {
                    Failure::ModelGone(model)
                }
                error => error.into(),
            }),
            signal = signals.next() => Err(Failure::Signal(signal)),
            said = &mut lost => return Err(BatchError::Lost(said)),
        }
    };
    // Stopping in order from here, however long it takes; asked to stop again, it ends
    // at once.
    signals.then_exit(format!("{product}: asked again to stop; exiting at once"));
    // A session only viewed, or whose journal failed, records nothing, its final
    // status included. It is noted before the session stops, which closes its journal.
    let status = match &outcome {
        Ok(()) => "Completed".to_owned(),
        Err(error) => format!("Failed: {error}"),
    };
    let viewed = viewer.observe().await;
    let viewed = viewed.is_ok_and(|viewed| viewed.snapshot.phase == SessionPhase::Viewing);
    let noted = match viewed {
        true => Ok(Noted::Shown),
        false => note(status).await,
    };
    // Root completion is not session quiescence: cancel/drain background tools
    // and child agents, including after interruption or input preparation errors. A
    // session the job joined where it was open runs on.
    let left = crate::leave(&viewer).await;
    // What the job could not do once its connection went is the connection's loss.
    if !viewer.connected() {
        return Err(BatchError::Lost(lost.await));
    }
    let outcome = match (outcome, left) {
        (result, Ok(())) => result,
        (Ok(()), Err(error)) => Err(OperationError::from(error).into()),
        // Shutdown reports again the failed journal that stopped the operation.
        (Err(Failure::Operation(error)), Err(_)) if error.journal_failed() => Err(error.into()),
        (Err(error), Err(cleanup)) => Err(Failure::Shutdown(Box::new(error), cleanup)),
    };
    if let Err(status) = noted {
        return Err(match outcome {
            Ok(()) => BatchError::Status(status),
            Err(failure) => BatchError::Unrecorded(Box::new(failure), status),
        });
    }
    Ok(outcome?)
}

async fn run_input(
    viewer: &Viewer,
    workspace: &std::path::Path,
    input: InitialInput,
    mode: Option<ModeName>,
) -> Result<(), OperationError> {
    match input {
        InitialInput::Script(path) => {
            let source = tokio::fs::read_to_string(path).await?;
            let Scripted { job } = viewer.call(StartScript { source }).await?;
            let ended = viewer.call(Outcome { job }).await?;
            if ended.end != JobEnd::Completed {
                return Err(OperationError::Script(Box::new(ended)));
            }
        }
        InitialInput::Prompt { text, images } => {
            let attachments = skyhook::attachment::read_images(workspace, &images).await?;
            let prompt = Prompt {
                text,
                attachments,
                model: None,
                mode,
            };
            viewer.call(prompt).await?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::args::{Invocation, tests::invocation};
    use crate::state;
    use crate::tests::{CONFIG, Fixture, models};
    use skyhook::session::{Schema, SessionStore};
    use skyhook_display::identity::SessionId;
    use std::assert_matches;
    use std::path::PathBuf;

    /// A workspace whose `config.yaml` its batch jobs run with.
    struct Workspace(tempfile::TempDir);

    impl Workspace {
        fn new(config: &str) -> Self {
            let workspace = Self(tempfile::tempdir().unwrap());
            workspace.configure(config);
            workspace
        }

        fn path(&self, name: &str) -> PathBuf {
            self.0.path().join(name)
        }

        fn configure(&self, config: &str) {
            self.write("config.yaml", config);
        }

        fn write(&self, name: &str, text: &str) -> String {
            let path = self.path(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, text).unwrap();
            path.to_str().unwrap().to_owned()
        }

        /// Run `batch` with `args`: its outcome and the session it announced.
        async fn batch(&self, args: &[&str]) -> (Result<(), BatchError>, Option<SessionId>) {
            let (result, id, _) = self.batch_as(&skyhook::product::Skyhook, args).await;
            (result, id)
        }

        /// Run `batch` for `product` with `args`: its outcome, the session it announced
        /// and what it warned of.
        async fn batch_as(
            &self,
            product: &(impl skyhook::product::Product<Launch = ()> + Clone),
            args: &[&str],
        ) -> (Result<(), BatchError>, Option<SessionId>, String) {
            let (root, config) = (self.path(""), self.path("config.yaml"));
            let common = ["skyhook", "batch", "--workspace", root.to_str().unwrap()];
            let config = ["--config", config.to_str().unwrap()];
            let Ok(Invocation::Batch(request)) = invocation([&common[..], &config, args].concat())
            else {
                panic!("batch invocation");
            };
            let (mut announced, mut warned) = (Vec::new(), Vec::new());
            let local = &crate::tether::Mode::Local;
            let result = run(
                product,
                request,
                "state.json",
                local,
                &mut announced,
                &mut warned,
            );
            let result = result.await;
            let announced = String::from_utf8(announced).unwrap();
            let id = (!announced.is_empty()).then(|| {
                let id = announced.strip_suffix('\n').expect("the id ends its line");
                id.parse().expect("only the session id is announced")
            });
            (result, id, String::from_utf8(warned).unwrap())
        }

        /// The session's journal, as JSON.
        async fn journal(&self, id: SessionId) -> String {
            let sessions = self.path(".skyhook/sessions");
            let host = skyhook::product::Product::profile(&skyhook::product::Skyhook).host;
            let records = SessionStore::read_records(&sessions, id, &host, Schema::JOURNAL);
            let records = records.await.unwrap();
            serde_json::to_string(&records).unwrap()
        }
    }

    /// A job journals its startup warnings, its model, its tools' work, which nobody is asked
    /// to approve whatever the configuration's approval mode, and its status; an explicit
    /// model is remembered for the workspace, and a resume appends to the same session.
    #[tokio::test]
    async fn a_batch_job_journals_its_run_and_a_resume_appends() {
        let config = format!("default_approvals: ask\n{}", models(&["second"]));
        let workspace = Workspace::new(&config);
        workspace.write(".skyhook/state.json", "invalid JSON");
        let script = workspace.write(
            "run.js",
            "return (await tool.exec({command:['sh','-c','echo approved-output']})).unwrap();",
        );
        let args = ["-m", "test/second"];
        let (result, id) = workspace
            .batch(&[&args[..], &["-s", &script]].concat())
            .await;
        result.unwrap();
        let id = id.unwrap();
        let journal = workspace.journal(id).await;
        for expected in [
            "Startup warning: Could not read UI state",
            r#""profile":{"name":"test/second""#,
            "approved-output",
            "Completed",
        ] {
            assert!(journal.contains(expected), "{expected}: {journal}");
        }
        let (saved, _) = state::load(&workspace.path(".skyhook/state.json"));
        assert_eq!(saved.model, Some("test/second".parse().unwrap()));

        let resumed = workspace.write("resumed.js", "return 'resumed-result';");
        let (result, again) = workspace
            .batch(&["--resume", &id.to_string(), "-s", &resumed])
            .await;
        result.unwrap();
        assert_eq!(again, Some(id));
        let appended = workspace.journal(id).await;
        let before = journal.strip_suffix(']').unwrap();
        assert!(appended.starts_with(before) && appended.contains("resumed-result"));
    }

    /// A job that cannot open announces nothing; one that fails, its input included, is
    /// journaled as failed, a script with why; a resumed session that never ran journals nothing; and a resumed
    /// session whose model the configuration dropped points to `--model`.
    #[tokio::test]
    async fn failures_are_journaled_once_a_job_runs() {
        let workspace = Workspace::new(&models(&["second"]));
        let missing = "00000000000000000000000000000001";
        for args in [
            &["-p", "x", "--mode", "missing"][..],
            &["-p", "x", "--resume", missing],
        ] {
            let (result, id) = workspace.batch(args).await;
            assert!(result.is_err() && id.is_none(), "{args:?}");
        }
        assert!(!workspace.path(".skyhook/sessions").exists());

        let thrown = workspace.write("throw.js", "throw new Error('deliberate-failure');");
        let (result, id) = workspace.batch(&["-m", "test/second", "-s", &thrown]).await;
        let Err(BatchError::Failed(failed)) = result else {
            panic!("a thrown script fails its job: {result:?}");
        };
        assert!(
            failed.to_string().contains("deliberate-failure"),
            "{failed}"
        );
        let id = id.unwrap();
        let journal = workspace.journal(id).await;
        assert!(journal.contains("Failed:") && journal.contains("deliberate-failure"));
        let (result, image) = workspace
            .batch(&["-p", "x", "--image", "missing.png"])
            .await;
        assert_matches!(result, Err(BatchError::Failed(_)));
        assert!(workspace.journal(image.unwrap()).await.contains("Failed:"));

        let (absent, id) = (workspace.path("absent.js"), id.to_string());
        let (result, again) = workspace
            .batch(&["--resume", &id, "-s", absent.to_str().unwrap()])
            .await;
        assert_eq!(again.map(|again| again.to_string()), Some(id.clone()));
        assert_matches!(
            result,
            Err(BatchError::Failed(Failure::Operation(OperationError::Io(error))))
                if error.kind() == std::io::ErrorKind::NotFound
        );
        assert_eq!(workspace.journal(id.parse().unwrap()).await, journal);

        workspace.configure(CONFIG);
        let (result, _) = workspace.batch(&["--resume", &id, "-s", &thrown]).await;
        assert_matches!(result, Err(BatchError::Failed(Failure::ModelGone(_))));
    }

    /// The security product's own settings for a launch: none.
    #[derive(clap::Args)]
    struct Research {}
    impl ProductArgs<skyhook_security::RunRequest> for Research {
        fn launch(self) -> skyhook_security::RunRequest {
            skyhook_security::RunRequest::default()
        }
    }

    /// Blocking reaches the modes a product defines for itself: the security root, in its
    /// fixed mode, and a child it starts in another of its modes hold what those modes
    /// grant less what is blocked.
    #[tokio::test]
    async fn blocked_capabilities_leave_a_products_own_modes() {
        use skyhook::product::Product as _;
        use skyhook_display::session::SessionEvent;
        use skyhook_display::tool::policy::Capability::{self, *};
        let workspace = Workspace::new(CONFIG);
        let source = "return await tool.agent({prompt: 'map', mode: 'entries', bg: true});";
        let script = workspace.write("run.js", source);
        let request = BatchRequest {
            config: SourceArgs {
                workspace: workspace.path(""),
                config: Some(workspace.path("config.yaml")),
            },
            execution: ExecutionRequest { resume: None },
            model: None,
            mode: None,
            blocked: skyhook_display::tool::policy::CapabilitySet::from_iter([Exec, Network])
                .try_into()
                .unwrap(),
            input: InitialInput::Script(script.into()),
            options: Research {},
        };
        let security = skyhook_security::Security;
        let (mut announced, mut warned) = (Vec::new(), Vec::new());
        let ran = run(
            &security,
            request,
            "state.json",
            &crate::tether::Mode::Local,
            &mut announced,
            &mut warned,
        );
        ran.await.unwrap();
        let id = String::from_utf8(announced)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let sessions = workspace.path(".skyhook/sessions");
        let (host, schema) = (security.profile().host, security.schema());
        let records = SessionStore::read_records(&sessions, id, &host, schema).await;
        let records = records.unwrap();
        let granted = records.iter().filter_map(|record| match &record.event {
            SessionEvent::AgentStarted { capabilities, .. } => {
                Some(Vec::from_iter(capabilities.iter().cloned()))
            }
            _ => None,
        });
        let research = |name: &str| Capability::Host(format!("security.{name}").parse().unwrap());
        let held = [
            "research",
            "verdict",
            "test",
            "scheduled",
            "coordinate",
            "live",
        ]
        .map(research);
        let root = [Read, Write, Agents, Mcp]
            .into_iter()
            .chain(held)
            .collect::<Vec<_>>();
        // A child with no depth to give holds no `agents`.
        let child = vec![Read, Mcp, research("research"), research("live")];
        let sorted = |mut capabilities: Vec<Capability>| {
            capabilities.sort();
            capabilities
        };
        let granted = Vec::from_iter(granted.map(sorted));
        assert_eq!(granted, [sorted(root), sorted(child)]);
    }

    /// A job whose connection is lost ends with what the server said of it alone,
    /// whatever its calls came to as the connection went.
    #[tokio::test]
    async fn a_job_that_loses_its_connection_ends_with_the_servers_reason() {
        use futures_util::FutureExt as _;
        use skyhook_display::{Attendance::Attended, Closure, List, Shutdown, Title};
        let workspace = Workspace::new(CONFIG);
        let script = workspace.write("run.js", "await sleep(600000);");
        let (root, config) = (workspace.path(""), workspace.path("config.yaml"));
        let (root, config) = (root.to_str().unwrap(), config.to_str().unwrap());
        let args = ["skyhook", "batch", "-w", root, "-c", config, "-s", &script];
        let Ok(Invocation::Batch(request)) = invocation(args) else {
            panic!("batch invocation");
        };
        let BatchRequest {
            config,
            execution,
            model,
            mode,
            blocked,
            input,
            options,
        } = request;
        let start = (&config, &execution);
        let product = skyhook::product::Skyhook;
        let opened = Mode::Local.open(&product, options, start, "state.json");
        let opened = opened.await.unwrap();
        let here = opened.sessions.as_ref().unwrap().clone();
        let (depart, departure) = tokio::sync::oneshot::channel::<Refusal>();
        let departure = async move { departure.await.unwrap() };
        let sessions = crate::tests::served(&here, departure).await;
        let (lose, lost) = tokio::sync::oneshot::channel::<String>();
        let opened = Opened {
            sessions: Ok(sessions.clone()),
            lost: async move { lost.await.unwrap() }.boxed(),
            ..opened
        };
        let (host, mut announced) = (product.profile().host, Vec::new());
        let ran = job(
            opened,
            (execution, model),
            mode,
            blocked,
            input,
            &host,
            &mut announced,
        );
        let losing = async {
            // The script runs where the session is hosted.
            let session = crate::tests::bounded(async {
                loop {
                    if let Some(row) = here.call(List).await.unwrap().first() {
                        break row.id;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await;
            let held = here.open(Opening::resume(session, Attended)).await.unwrap();
            crate::tests::bounded(async {
                while held.observe().await.unwrap().snapshot.jobs.is_empty() {
                    tokio::task::yield_now().await;
                }
            })
            .await;
            let across = sessions
                .open(Opening::resume(session, Attended))
                .await
                .unwrap();
            depart.send(Refusal::Closed(Closure::Stopping)).unwrap();
            // Gone once a call across it is refused for it.
            crate::tests::bounded(async {
                while across.call(Title).await.is_ok() {
                    tokio::task::yield_now().await;
                }
            })
            .await;
            lose.send("the server is stopping".to_owned()).unwrap();
            held
        };
        let (ran, held) = crate::tests::bounded(async { tokio::join!(ran, losing) }).await;
        assert!(
            matches!(&ran, Err(BatchError::Lost(said)) if said == "the server is stopping"),
            "{ran:?}"
        );
        crate::tests::bounded(held.call(Shutdown)).await.unwrap();
    }

    /// What the configuration's loader and the product warn of goes to stderr, escaped,
    /// before any refusal, a configuration that fails admission included, leaving stdout to
    /// the session id.
    #[tokio::test]
    async fn configuration_warnings_go_to_stderr_before_any_refusal() {
        let workspace = Workspace::new(CONFIG);
        let script = workspace.write("run.js", "return 1;");
        let product = Fixture {
            warnings: vec!["product.yaml: fixture warning\u{1b}[31m".into()],
            ..Fixture::default()
        };
        let (result, _, warned) = workspace.batch_as(&product, &["-s", &script]).await;
        result.unwrap();
        let expected = "skyhook config: product.yaml: fixture warning\\u{1b}[31m\n";
        assert_eq!(warned, expected);
        let refused = ["-m", "test/removed", "-s", &script];
        let (result, id, warned) = workspace.batch_as(&product, &refused).await;
        assert!(result.is_err() && id.is_none());
        assert_eq!(warned, expected);
        workspace.configure(&format!("{CONFIG}default_mode: missing\n"));
        let (result, id, warned) = workspace.batch_as(&product, &["-s", &script]).await;
        let error = result.unwrap_err().to_string();
        assert!(error.contains("default_mode") && id.is_none(), "{error}");
        assert_eq!(warned, expected);
    }
}
