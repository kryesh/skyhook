//! What a viewer asks a session to do.
use crate::display::local::{Open, Setup, Viewer};
use crate::product;
use skyhook_display::Attendance;
use skyhook_display::job::JobState;
use skyhook_display::session::SessionPhase;
use skyhook_display::{
    Activate, Begin, CancelJob, Continue, Continued, Interrupt, Note, Noted, Prompt, Rename,
    Scripted, SetTitle, Shutdown, StartScript,
};
use skyhook_display::{Perform, Refusal};

/// Begin the session, switch the root to the model named if any, and read the scope the
/// session runs under.
impl Perform<Viewer> for Begin {
    async fn perform(self, on: &Viewer) -> Result<Self::Reply, Refusal> {
        let open = on.open();
        open.begin().await?;
        if let Some(choice) = &self.choice {
            open.session.activate_on(choice).await?;
        }
        Ok(open.extension.scope(&open.session).await?)
    }
}

impl Open {
    /// Run what the product does before a new session's first input, once however many
    /// begin it, its opening or its viewers. A reopened session is set up as it next
    /// runs.
    pub(in crate::display) async fn begin(&self) -> Result<(), Refusal> {
        let Setup::New { scope, begun } = &self.setup else {
            return Ok(());
        };
        let opened = async {
            let context = product::SessionContext {
                sessions: &self.sessions,
                opening: product::Opening::New(scope.as_ref()),
            };
            self.extension.opened(&self.session, context).await
        };
        begun.get_or_try_init(|| opened).await?;
        Ok(())
    }
}

impl Perform<Viewer> for Note {
    async fn perform(self, on: &Viewer) -> Result<Noted, Refusal> {
        let session = on.session();
        // Whoever attends a session only viewed is shown the note, which leaves it
        // viewed. With nobody to show it to, journaling it runs the session, as any
        // call that changes one does.
        let journals = match session.phase() {
            SessionPhase::Viewing => on.attendance() == Attendance::Batch,
            phase => phase.runs(),
        };
        if !journals {
            return Ok(Noted::Shown);
        }
        session.record_status(self.agent, self.message).await?;
        Ok(Noted::Journaled)
    }
}

impl Perform<Viewer> for SetTitle {
    async fn perform(self, on: &Viewer) -> Result<(), Refusal> {
        Ok(on.session().set_title(self.title).await?)
    }
}

impl Perform<Viewer> for Rename {
    async fn perform(self, on: &Viewer) -> Result<(), Refusal> {
        Ok(on.session().rename(self.title).await?)
    }
}

impl Perform<Viewer> for CancelJob {
    async fn perform(self, on: &Viewer) -> Result<JobState, Refusal> {
        Ok(on.session().cancel_job(self.job).await?.state)
    }
}

impl Perform<Viewer> for Interrupt {
    async fn perform(self, on: &Viewer) -> Result<usize, Refusal> {
        Ok(on.session().interrupt().await)
    }
}

impl Perform<Viewer> for StartScript {
    /// The script is the session's once asked for, as a prompt is once taken: one task
    /// of the owner's makes its job and runs it to its end, whatever becomes of the
    /// caller. Until its job is made, the caller's seat keeps the session open for it.
    async fn perform(self, on: &Viewer) -> Result<Scripted, Refusal> {
        let seat = on.clone();
        let (started, job) = tokio::sync::oneshot::channel();
        let run = async move {
            let starting = seat.session().start_script(self.source).await;
            drop(seat);
            match starting {
                Ok(script) => {
                    let _ = started.send(Ok(Scripted { job: script.job() }));
                    drop(script.end().await);
                }
                Err(refused) => drop(started.send(Err(refused.into()))),
            }
        };
        drop(on.owner().own(run)?);
        job.await.expect("the task answers before it ends")
    }
}

impl Perform<Viewer> for Prompt {
    async fn perform(self, on: &Viewer) -> Result<String, Refusal> {
        let session = on.session();
        let selection = session.selection(self.choice.as_ref(), self.mode.as_ref())?;
        let prompt = session.prompt_with_options(self.text, self.attachments, selection);
        Ok(prompt.await?)
    }
}

impl Perform<Viewer> for Continue {
    async fn perform(self, on: &Viewer) -> Result<Continued, Refusal> {
        let session = on.session();
        let selection = session.continuing(&self.choice, &self.mode)?;
        let named = selection.model.is_some() || selection.mode.is_some();
        let accepted = on.accepting(skyhook_display::Selection {
            choice: self.choice,
            mode: self.mode,
        });
        let taken = session.continuation(selection, accepted).await?;
        if taken.is_empty() {
            return Ok(Continued::Nothing);
        }
        let revision = session.store().revision();
        Ok(match taken.answer {
            None if taken.children_resumed > 0 => Continued::Children {
                resumed: taken.children_resumed,
                unapplied: named && !taken.applied,
                revision,
            },
            _ => Continued::Root { revision },
        })
    }
}

impl Perform<Viewer> for Activate {
    async fn perform(self, on: &Viewer) -> Result<(), Refusal> {
        Ok(on.session().activate_on(&self.choice).await?)
    }
}

/// Answers once the session is closed, with how shutting its work down went.
impl Perform<Viewer> for Shutdown {
    async fn perform(self, on: &Viewer) -> Result<(), Refusal> {
        on.owner().stop_one(on.open()).await
    }
}

#[cfg(test)]
pub(in crate::display) mod tests {
    use super::*;
    use crate::display::local::Sessions;
    use crate::display::local::tests::{close, new, root_runs, sessions};
    use crate::launch::tests::{hosting, producing, skyhook, startup, test_config};
    use crate::product::{HookFuture, SessionContext, SessionFactory};
    use crate::provider::{Provider, ProviderContext, ResponseStream};
    use crate::tests::bounded;
    use skyhook_display::Opening;
    use skyhook_display::provider::ProviderError;
    use skyhook_display::provider::model::ModelProfile;
    use skyhook_display::provider::protocol::{ContextId, ModelRequest};
    use std::sync::Arc;
    use tokio::sync::mpsc;

    /// A provider that tells of each request it is sent and answers none: a turn runs
    /// until something stops it.
    #[derive(Clone)]
    struct Unanswered(mpsc::UnboundedSender<()>);

    impl Provider for Unanswered {
        fn open_context(&self, _: ContextId) -> Result<Box<dyn ProviderContext>, ProviderError> {
            Ok(Box::new(self.clone()))
        }
    }

    impl ProviderContext for Unanswered {
        fn invoke(&mut self, _: ModelRequest) -> ResponseStream {
            let _ = self.0.send(());
            Box::pin(futures_util::stream::pending())
        }
    }

    /// Sessions whose model `test/first` is `profile`, served by [`Unanswered`].
    struct Unanswering(Unanswered, ModelProfile);

    impl SessionFactory for Unanswering {
        fn prepare<'a>(
            &'a self,
            config: &'a mut crate::agent::HarnessConfig,
            _: SessionContext<'a>,
        ) -> HookFuture<'a, ()> {
            let (profile, provider) = (self.1.clone(), Arc::new(self.0.clone()));
            let entry = crate::provider::ModelEntry { profile, provider };
            config.models.insert("test/first".parse().unwrap(), entry);
            Box::pin(async { Ok(()) })
        }
    }

    /// Sessions kept in `root` whose model answers nothing, and what tells of each
    /// request it is sent.
    pub(in crate::display) fn unanswering(
        root: &std::path::Path,
    ) -> (Sessions, mpsc::UnboundedReceiver<()>) {
        let config = test_config().into_runtime().unwrap();
        let first = config.select(
            &"test/first"
                .parse::<skyhook_display::provider::model::ModelRef>()
                .unwrap()
                .into(),
        );
        let (asked, requests) = mpsc::unbounded_channel();
        let factory = Arc::new(Unanswering(
            Unanswered(asked),
            first.unwrap().model().profile().clone(),
        ));
        let startup = producing(startup(root, &config), factory);
        (Sessions::own(skyhook(), startup, hosting(root)), requests)
    }

    /// `viewer`'s prompt `text`, as it comes to its answer.
    pub(in crate::display) fn prompted(
        viewer: &Viewer,
        text: &str,
    ) -> tokio::task::JoinHandle<Result<String, Refusal>> {
        let prompt = Prompt {
            text: text.to_owned(),
            attachments: Vec::new(),
            choice: None,
            mode: None,
        };
        let viewer = viewer.clone();
        tokio::spawn(async move { viewer.call(prompt).await })
    }

    /// A continue answers once its turn is taken, before the turn ends, so an interrupt
    /// its viewer asks after that answer stops the continued turn.
    #[tokio::test]
    async fn an_interrupt_asked_after_a_continue_stops_the_continued_turn() {
        let root = tempfile::tempdir().unwrap();
        let (sessions, mut requests) = unanswering(root.path());
        let viewer = new(&sessions).await;
        let prompted = prompted(&viewer, "first");
        bounded(requests.recv()).await.unwrap();
        assert_eq!(bounded(viewer.call(Interrupt)).await.unwrap(), 1);
        bounded(prompted).await.unwrap().unwrap_err();
        let (choice, mode) = root_runs(&viewer).await;
        let continued = bounded(viewer.call(Continue { choice, mode })).await;
        assert!(matches!(continued.unwrap(), Continued::Root { .. }));
        assert_eq!(bounded(viewer.call(Interrupt)).await.unwrap(), 1);
        viewer.session().shutdown().await.unwrap();
    }

    /// A script's start answers once the session has its job, in this process or across
    /// a connection: an interrupt asked after that answer stops the script, which ends
    /// cancelled.
    #[tokio::test]
    async fn an_interrupt_asked_after_a_script_started_stops_it() {
        use crate::display::ops::queue::tests::recorded;
        use crate::display::serve::tests::{joined, wired};
        use skyhook_display::job::JobEnd;
        use skyhook_display::session::SessionEvent;
        let root = tempfile::tempdir().unwrap();
        let sessions = sessions(root.path());
        let local = new(&sessions).await;
        let wired = wired(&sessions).await;
        let across = joined(&wired.client, &local).await;
        for viewer in [crate::display::Viewer::Local(local.clone()), across] {
            let mut updates = bounded(viewer.observe()).await.unwrap().updates;
            let source = "await sleep(60000);".to_owned();
            let started = bounded(viewer.call(StartScript { source })).await;
            let Scripted { job } = started.unwrap();
            assert_eq!(bounded(viewer.call(Interrupt)).await.unwrap(), 1);
            let finished = |event: &SessionEvent| match event {
                SessionEvent::JobFinished {
                    job: ended, state, ..
                } if *ended == job => Some(*state),
                _ => None,
            };
            assert_eq!(recorded(&mut updates, finished).await, JobEnd::Cancelled);
        }
        local.session().shutdown().await.unwrap();
    }

    /// A script a front end starts is the session's once asked for: a call given up on
    /// before it answers leaves the script to run to its end.
    #[tokio::test]
    async fn a_script_whose_call_is_given_up_on_runs_to_its_end() {
        use crate::display::ops::queue::tests::recorded;
        use skyhook_display::session::SessionEvent;
        let root = tempfile::tempdir().unwrap();
        let sessions = sessions(root.path());
        let viewer = new(&sessions).await;
        // Read from the journal's records: the session lets go of a job once claimed.
        let mut updates = viewer.observe().await.unwrap().updates;
        let source = "return 1;".to_owned();
        let mut starting = Box::pin(viewer.call(StartScript { source }));
        assert!(futures_util::poll!(&mut starting).is_pending());
        drop(starting);
        let created = |event: &SessionEvent| match event {
            SessionEvent::JobCreated { job, .. } => Some(*job),
            _ => None,
        };
        let job = recorded(&mut updates, created).await;
        let finished = |event: &SessionEvent| match event {
            SessionEvent::JobFinished {
                job: ended, state, ..
            } if *ended == job => Some(*state),
            _ => None,
        };
        let ended = recorded(&mut updates, finished).await;
        assert_eq!(ended, skyhook_display::job::JobEnd::Completed);
        viewer.session().shutdown().await.unwrap();
    }

    /// A script a front end starts is the session's though its last viewer leaves while
    /// the root is prepared for it: the script runs, and the session closes after it.
    #[tokio::test]
    async fn a_script_outlives_its_last_viewer_leaving_as_its_root_is_prepared() {
        use crate::display::local::tests::{remote, unlocked};
        use std::sync::atomic::Ordering::SeqCst;
        let root = tempfile::tempdir().unwrap();
        let (sessions, connector, kept) = remote(root.path(), "");
        let id = close(&new(&sessions).await).await;
        unlocked(&kept, id).await;
        connector.connections.holding.store(true, SeqCst);
        let viewer = sessions.open(Opening::resume(id, skyhook_display::Attendance::Attended));
        let viewer = bounded(viewer).await.unwrap();
        let starting = tokio::spawn(async move {
            let source = "return 1;".to_owned();
            viewer.call(StartScript { source }).await
        });
        bounded(connector.connections.entered.notified()).await;
        starting.abort();
        let _ = starting.await;
        connector.connections.permits.add_permits(1);
        unlocked(&kept, id).await;
        let journal = kept.join(id.to_string()).join("session.db");
        let jobs = skyhook_base::blocking(move || {
            let db = crate::db::Db::connect(&journal, crate::db::OpenMode::ReadOnly)?;
            db.query("SELECT count(*) FROM job", Vec::new(), |row| {
                Ok(row.get::<i64>(0)?)
            })
        });
        assert_eq!(jobs.await.unwrap(), [1]);
    }

    /// Whoever attends a session only viewed is shown a note, which leaves the session
    /// viewed; where its opening says nobody attends it, the note is journaled, which runs
    /// it.
    #[tokio::test]
    async fn a_note_runs_a_viewed_session_only_where_nobody_attends_it() {
        use skyhook_display::Attendance;
        let root = tempfile::tempdir().unwrap();
        let sessions = sessions(root.path());
        let session = close(&new(&sessions).await).await;
        let noted = async |attendance| {
            let viewer = sessions.open(Opening::resume(session, attendance));
            let viewer = bounded(viewer).await.unwrap();
            let note = Note {
                agent: viewer.facts().root.clone(),
                message: "noted".to_owned(),
            };
            let noted = bounded(viewer.call(note)).await.unwrap();
            let phase = viewer.session().phase();
            close(&viewer).await;
            (noted, phase)
        };
        let shown = (Noted::Shown, SessionPhase::Viewing);
        assert_eq!(noted(Attendance::Attended).await, shown);
        let journaled = (Noted::Journaled, SessionPhase::Running);
        assert_eq!(noted(Attendance::Batch).await, journaled);
    }
}
