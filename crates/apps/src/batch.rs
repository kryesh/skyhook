//! A single root operation with journaled diagnostics and deterministic cleanup.
use crate::OperationError;
use crate::args::{ProductArgs, SourceArgs};
use crate::tether::{Mode, OpenError, Opened};
use skyhook::display::{Observation, Viewer};
use skyhook::launch::{
    LaunchError,
    request::{ExecutionRequest, InitialInput},
};
use skyhook::product::Product;
use skyhook_display::config::delegation::ModelChoice;
use skyhook_display::config::mode::ModeName;
use skyhook_display::identity::HostName;
use skyhook_display::job::JobEnd;
use skyhook_display::product::form::ScopeForm;
use skyhook_display::session::SessionPhase;
use skyhook_display::session::{AgentActivity, TurnFailure};
use skyhook_display::tool::policy::ModeCapabilities;
use skyhook_display::{
    Attendance, Begin, FirstMessage, Missed, Note, Noted, Opening, Outcome, Picked, Prompt,
    Refusal, Scripted, StartScript, Update,
};
use skyhook_link::stop::{Asked, StopRequests};
use std::io::Write;

/// A batch job: its configuration, its session, its root's mode, the capabilities it
/// blocks, its input and the product's options as the command line gave them.
pub struct BatchRequest<A> {
    pub(crate) config: SourceArgs,
    pub(crate) execution: ExecutionRequest,
    /// What a new session starts on, and a resumed one is switched to.
    pub(crate) choice: Option<ModelChoice>,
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
    /// The job itself failed: its session journals why, where its input opened one.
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

/// Run the batch job as `product`'s, by itself, tethered or attached as `mode` says,
/// announcing its session id on `announce` once the session is
/// open: after a new session's prompt and its images opened it, before a script is read.
/// What startup warns about the configuration, and where an attached job runs, goes
/// to `warn`, before any refusal. The session it launched is shut down once it is done.
pub async fn run<P: Product<Launch: Default + Sync> + Clone>(
    product: &P,
    request: BatchRequest<impl ProductArgs<P::Launch>>,
    mode: &Mode,
    announce: &mut impl Write,
    warn: &mut impl Write,
) -> Result<(), BatchError> {
    let BatchRequest {
        config,
        execution: request,
        choice: explicit,
        mode: named,
        blocked,
        input,
        options,
    } = request;
    let opened = mode.open(product, options, (&config, &request));
    let opened = opened.await?;
    let profile = product.profile();
    if let Some(attached) = opened.rooting.attached(&profile) {
        let _ = writeln!(warn, "{attached}");
    }
    let product = &profile.host;
    for warning in &opened.warnings {
        let warning = skyhook_base::label::escape_controls(warning);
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
/// mode named, if one is, blocking `blocked`; a new session opens with the job's prompt,
/// its images read first. A job that loses its server ends with the server's reason
/// alone.
async fn job(
    opened: Opened,
    (request, explicit): (ExecutionRequest, Option<ModelChoice>),
    mode: Option<ModeName>,
    blocked: ModeCapabilities,
    input: InitialInput,
    product: &HostName,
    announce: &mut impl Write,
) -> Result<(), BatchError> {
    let Opened {
        sessions,
        workspace,
        rooting,
        mut lost,
        unopened,
        ..
    } = opened;
    let sessions = sessions?;
    let mut signals = StopRequests::watch(Asked::TERMINAL).map_err(BatchError::Signals)?;
    let attendance = Attendance::Batch;
    let opened = async {
        let (opening, choice, input) = match request.resume {
            Some(session) => (Opening::resume(session, attendance), explicit, Some(input)),
            None => {
                let drafted = (product, rooting.draft(&workspace));
                let catalog = crate::catalog(&sessions, drafted, attendance, &blocked).await;
                let catalog = catalog.map_err(|refusal| unopened(product, refusal))?;
                let offered = &catalog.catalog;
                let named = crate::tui::StartOn::offered(offered, explicit.clone(), mode.as_ref());
                named.map_err(LaunchError::from)?;
                let picked = Picked {
                    choice: explicit.unwrap_or_else(|| catalog.choice.clone()),
                    mode: mode.clone().unwrap_or_else(|| catalog.default_mode.clone()),
                    approvals: None,
                    mcp: offered.default_mcp(),
                    scope: catalog.form.as_ref().map(ScopeForm::reply),
                };
                let place = rooting.place(&workspace);
                let (message, input) = match input {
                    InitialInput::Prompt { text, images } => {
                        let attachments = skyhook::attachment::read_images(&workspace, &images);
                        let attachments = attachments.await.map_err(OperationError::from);
                        let attachments = attachments.map_err(Failure::from)?;
                        let message = FirstMessage { text, attachments };
                        (Some(message), None)
                    }
                    input => (None, Some(input)),
                };
                let opening = catalog.opening(attendance, place, blocked, picked, message);
                (opening, None, input)
            }
        };
        Ok::<_, BatchError>((sessions.open(opening).await?, choice, input))
    };
    let opened = tokio::select! {
        opened = signals.unless(opened) => opened,
        said = &mut lost => return Err(BatchError::Lost(said)),
    };
    let (viewer, choice, pending) = match opened {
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

    // The first action after open, before a workflow is read or anything waits on the
    // session. Flush explicitly so pipe consumers can follow events.
    let announced = writeln!(announce, "{}", facts.id).and_then(|()| announce.flush());
    let outcome = if let Err(error) = announced {
        Err(OperationError::from(error).into())
    } else {
        let operation = async {
            // A first prompt already began the session. Read any remaining input
            // before Begin can switch a resumed session to another model.
            let pending = match pending {
                Some(InitialInput::Script(path)) => {
                    let source = tokio::fs::read_to_string(path).await?;
                    Some(Pending::Script(StartScript { source }))
                }
                Some(InitialInput::Prompt { text, images }) => {
                    let attachments = skyhook::attachment::read_images(&workspace, &images).await?;
                    Some(Pending::Prompt(Prompt {
                        text,
                        attachments,
                        choice: None,
                        mode,
                    }))
                }
                None => None,
            };
            if pending.is_some() {
                viewer.call(Begin { choice }).await?;
            }
            let observed = viewer.observe().await?;
            for warning in &observed.snapshot.warnings {
                note(format!("Startup warning: {warning}")).await?;
            }
            let Some(input) = pending else {
                return turn_ended(&viewer, observed).await;
            };
            drop(observed);
            input.run(&viewer).await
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
    let left = crate::stop_launched(&viewer).await;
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

/// An operation ready to submit once the session has begun.
enum Pending {
    Script(StartScript),
    Prompt(Prompt),
}

impl Pending {
    async fn run(self, viewer: &Viewer) -> Result<(), OperationError> {
        match self {
            Self::Script(script) => {
                let Scripted { job } = viewer.call(script).await?;
                let ended = viewer.call(Outcome { job }).await?;
                if ended.end != JobEnd::Completed {
                    return Err(OperationError::Script(Box::new(ended)));
                }
            }
            Self::Prompt(prompt) => {
                viewer.call(prompt).await?;
            }
        }
        Ok(())
    }
}

/// Wait for the root's turn to end, as the session's observation tells any viewer: none
/// where it answered, else how it stopped.
async fn turn_ended(viewer: &Viewer, observation: Observation) -> Result<(), OperationError> {
    let root = viewer.facts().root.clone();
    let Observation {
        mut snapshot,
        mut updates,
    } = observation;
    loop {
        match snapshot.activity.get(&root).map(|activity| &activity.state) {
            Some(state) if state.is_busy() => {}
            Some(AgentActivity::Stopped(failure)) => return Err(failure.clone().into()),
            Some(_) => return Ok(()),
            None => return Err(TurnFailure::Interrupted.into()),
        }
        match updates.recv().await {
            Ok(Update::Event(event)) => drop(snapshot.apply(event)),
            Ok(Update::Response(_)) => {}
            Err(Missed::Lagged) => {
                Observation { snapshot, updates } = viewer.observe().await?;
            }
            Err(Missed::Closed(closure)) => return Err(Refusal::Closed(closure).into()),
            Err(Missed::Disconnected) => return Err(Refusal::Disconnected.into()),
        }
    }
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

        fn remember(&self, choice: ModelChoice) -> String {
            let saved = state::SavedState {
                choice: Some(choice),
                ..Default::default()
            };
            let saved = serde_json::to_string(&saved).unwrap();
            self.write(".skyhook/state.json", &saved);
            saved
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
            let result = run(product, request, local, &mut announced, &mut warned);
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

    /// A job journals its own selection, its tools' work, which nobody is asked to approve
    /// whatever the configuration's approval mode, and its status. A resume appends to the
    /// same session. Neither explicit choices nor defaults share the terminal's selection.
    #[tokio::test]
    async fn a_batch_job_journals_its_run_and_a_resume_appends() {
        let delegations = "delegations:\n  deep:\n    model: test/second\n    children: \
                           {test/first: Quick}\n";
        let config = format!(
            "default_approvals: ask\n{delegations}{}",
            models(&["second"])
        );
        let workspace = Workspace::new(&config);
        let state = workspace.path(".skyhook/state.json");
        let saved = workspace.remember(ModelChoice::Delegation("deep".parse().unwrap()));
        let script = workspace.write(
            "run.js",
            "return (await tool.exec({command:['sh','-c','echo approved-output']})).unwrap();",
        );
        let (result, id) = workspace.batch(&["-s", &script]).await;
        result.unwrap();
        let id = id.unwrap();
        let journal = workspace.journal(id).await;
        for expected in [
            r#""profile":{"name":"test/first""#,
            "approved-output",
            "Completed",
        ] {
            assert!(journal.contains(expected), "{expected}: {journal}");
        }
        assert_eq!(std::fs::read_to_string(&state).unwrap(), saved);

        let resumed = workspace.write("resumed.js", "return 'resumed-result';");
        let (result, again) = workspace
            .batch(&["--resume", &id.to_string(), "-s", &resumed])
            .await;
        result.unwrap();
        assert_eq!(again, Some(id));
        let appended = workspace.journal(id).await;
        let before = journal.strip_suffix(']').unwrap();
        assert!(appended.starts_with(before) && appended.contains("resumed-result"));

        let (result, explicit) = workspace
            .batch(&["-m", "test/second", "-s", &resumed])
            .await;
        result.unwrap();
        let journal = workspace.journal(explicit.unwrap()).await;
        assert!(
            journal.contains(r#""profile":{"name":"test/second""#),
            "{journal}"
        );
        assert_eq!(std::fs::read_to_string(&state).unwrap(), saved);

        let saved = workspace.remember(ModelChoice::Model("test/first".parse().unwrap()));
        let (result, delegated) = workspace
            .batch(&["--delegation", "deep", "-s", &resumed])
            .await;
        result.unwrap();
        let journal = workspace.journal(delegated.unwrap()).await;
        let started = r#""delegation":{"name":"deep","definition":{"test/first":"Quick"}}"#;
        assert!(journal.contains(started), "{journal}");
        assert_eq!(std::fs::read_to_string(&state).unwrap(), saved);

        workspace.configure(&format!("default_delegation: deep\n{config}"));
        let (result, defaulted) = workspace.batch(&["-s", &resumed]).await;
        result.unwrap();
        let journal = workspace.journal(defaulted.unwrap()).await;
        assert!(journal.contains(started), "{journal}");
        assert_eq!(std::fs::read_to_string(&state).unwrap(), saved);
    }

    /// A failed opening, including an unreadable image on a new prompt, announces
    /// nothing. A script that runs and fails journals why without changing the
    /// terminal's remembered model. Unreadable input on resume
    /// announces the session but journals nothing, not even a requested model switch.
    /// A resumed session whose model the configuration dropped points to `--model`.
    #[tokio::test]
    async fn failures_are_journaled_once_a_job_runs() {
        let workspace = Workspace::new(&models(&["second"]));
        let saved = workspace.remember(ModelChoice::Model("test/first".parse().unwrap()));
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
        assert_eq!(
            std::fs::read_to_string(workspace.path(".skyhook/state.json")).unwrap(),
            saved
        );
        let kept = || {
            std::fs::read_dir(workspace.path(".skyhook/sessions"))
                .unwrap()
                .count()
        };
        let before = kept();
        let resume = id.to_string();
        let switch = ["--resume", &resume, "-m", "test/first"];
        let prompt = ["-p", "x", "--image", "missing.png"];
        for (args, announced) in [(&[][..], None), (&switch[..], Some(id))] {
            let (result, image) = workspace.batch(&[args, &prompt].concat()).await;
            assert_matches!(
                result,
                Err(BatchError::Failed(Failure::Operation(
                    OperationError::Attachment(_)
                )))
            );
            assert_eq!((image, kept()), (announced, before));
        }

        let absent = workspace.path("absent.js");
        let script = ["-s", absent.to_str().unwrap()];
        let (result, again) = workspace.batch(&[&switch[..], &script].concat()).await;
        assert_eq!(again, Some(id));
        assert_matches!(
            result,
            Err(BatchError::Failed(Failure::Operation(OperationError::Io(error))))
                if error.kind() == std::io::ErrorKind::NotFound
        );
        assert_eq!(workspace.journal(id).await, journal);

        workspace.configure(CONFIG);
        let (result, _) = workspace.batch(&["--resume", &resume, "-s", &thrown]).await;
        assert_matches!(result, Err(BatchError::Failed(Failure::ModelGone(_))));
        // Naming a replacement switches the resumed session before the script runs.
        let script = workspace.write("retry.js", "return 1;");
        let (result, again) = workspace
            .batch(&[&switch[..], &["-s", &script]].concat())
            .await;
        result.unwrap();
        assert_eq!(again, Some(id));
    }

    /// A new job's session opens with its prompt, committed once and before the startup
    /// warnings, and the job ends as the turn that prompt began does: here with the
    /// model's refusal, journaled as the job's failure.
    #[tokio::test]
    async fn a_prompt_opens_its_session_and_its_turn_ends_the_job() {
        use skyhook_display::session::TurnFailure;
        let config = CONFIG.replace("http://127.0.0.1:1", &refusing_model().await);
        let workspace = Workspace::new(&format!("{config}default_delegation: missing\n"));
        let (result, id) = workspace.batch(&["-p", "find the walrus"]).await;
        assert_matches!(
            result,
            Err(BatchError::Failed(Failure::Operation(
                OperationError::Turn(TurnFailure::Failed(_))
            )))
        );
        let journal = workspace.journal(id.unwrap()).await;
        let said = journal.find("find the walrus").unwrap();
        assert_eq!(journal.matches("find the walrus").count(), 1);
        let warned = journal.find("Startup warning:").unwrap();
        let failed = journal.find("Failed:").unwrap();
        assert!(said < warned && warned < failed, "{journal}");
    }

    /// The security product's own settings for a launch: none.
    #[derive(clap::Args)]
    struct Research {}
    impl ProductArgs<skyhook_security::RunRequest> for Research {
        fn launch(self) -> skyhook_security::RunRequest {
            skyhook_security::RunRequest::default()
        }
    }

    /// The address of a model server that refuses each request once it has read it, which
    /// fails the turn that sent it without a retry.
    async fn refusing_model() -> String {
        use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut socket = tokio::io::BufReader::new(socket);
                    let (mut line, mut length) = (String::new(), 0);
                    while socket.read_line(&mut line).await.unwrap_or(0) > 2 {
                        let header = line.to_ascii_lowercase();
                        if let Some(value) = header.strip_prefix("content-length:") {
                            length = value.trim().parse().unwrap();
                        }
                        line.clear();
                    }
                    let mut body = vec![0; length];
                    socket.read_exact(&mut body).await.unwrap();
                    let refusal = "HTTP/1.1 400 Bad Request\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";
                    let _ = socket.write_all(refusal.as_bytes()).await;
                });
            }
        });
        format!("http://{address}")
    }

    /// Blocking reaches the modes a product defines for itself: the security root, in its
    /// fixed mode, and a child it starts in another of its modes hold what those modes
    /// grant less what is blocked.
    #[tokio::test]
    async fn blocked_capabilities_leave_a_products_own_modes() {
        use skyhook::product::Product as _;
        use skyhook_display::session::SessionEvent;
        use skyhook_display::tool::policy::Capability::{self, *};
        // A foreground child ends once its first request is refused, so the job's end,
        // which cancels unfinished work, finds it started.
        let workspace =
            Workspace::new(&CONFIG.replace("http://127.0.0.1:1", &refusing_model().await));
        let source = "return await tool.agent({prompt: 'map', mode: 'entries'});";
        let script = workspace.write("run.js", source);
        let request = BatchRequest {
            config: SourceArgs {
                workspace: workspace.path(""),
                config: Some(workspace.path("config.yaml")),
            },
            execution: ExecutionRequest { resume: None },
            choice: None,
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
        let (host, schema) = (security.profile().host, skyhook::product::schema(&security));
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
        use skyhook_display::{Attendance::Attended, Closure, List, Shutdown};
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
            choice,
            mode,
            blocked,
            input,
            options,
        } = request;
        let start = (&config, &execution);
        let product = skyhook::product::Skyhook;
        let opened = Mode::Local.open(&product, options, start);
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
            (execution, choice),
            mode,
            blocked,
            input,
            &host,
            &mut announced,
        );
        let losing = async {
            let session = loop {
                if let Some(row) = here.call(List::newest()).await.unwrap().rows.first() {
                    break row.id;
                }
            };
            let opening = Opening::resume(session, Attended);
            let held = here.open(opening.clone()).await.unwrap();
            let across = sessions.open(opening).await.unwrap();
            let Observation {
                mut snapshot,
                mut updates,
            } = across.observe().await.unwrap();
            // Depart only once the script is running; the stream ends when the
            // connection goes, before the job is told why.
            while snapshot.jobs.is_empty() {
                if let Update::Event(event) = updates.recv().await.unwrap() {
                    drop(snapshot.apply(event));
                }
            }
            depart.send(Refusal::Closed(Closure::Stopping)).unwrap();
            while updates.recv().await.is_ok() {}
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
