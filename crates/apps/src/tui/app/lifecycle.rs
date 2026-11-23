use super::events::Work;
use super::line::{Ask, Offer, TakenBack};
use super::observation::PreparedObservation;
use super::queue::{Paused, QueuedInput};
use super::{App, Phase, Stage};
use crate::OperationError;
use crate::tui::composer::Submission;
use crate::tui::{model, shell};
use skyhook::display::Viewer;
use skyhook_display::config::mode::ModeName;
use skyhook_display::job::{Ended, JobEnd};
use skyhook_display::provider::model::ModelRef;
use skyhook_display::{Entry, Opening, Outcome, Place, Refusal, Scripted, Shutdown};
use skyhook_worker::job::JobId;
use std::path::{Path, PathBuf};
use tokio::sync::mpsc;

/// What a new session is created for, and the model and mode it starts with.
pub(super) enum PendingStart {
    Input(Box<QueuedInput>),
    Script {
        path: PathBuf,
        model: ModelRef,
        mode: ModeName,
    },
}
impl PendingStart {
    fn selection(&self) -> (&ModelRef, &ModeName) {
        match self {
            Self::Input(input) => (&input.model, &input.mode),
            Self::Script { model, mode, .. } => (model, mode),
        }
    }
}

/// A draft's session as it is created, one at a time.
pub(super) enum Creation {
    Idle,
    /// For the action that starts once it exists.
    For(PendingStart),
    /// For what the queue holds once it exists, an interrupt having taken its action
    /// back.
    Queue,
}
impl Creation {
    /// The action the session was created for, if it stands, the creation over.
    fn end(&mut self) -> Option<PendingStart> {
        match std::mem::replace(self, Self::Idle) {
            Self::For(action) => Some(action),
            Self::Idle | Self::Queue => None,
        }
    }
}

/// What of this app's own has its session's root.
pub(super) enum Claim {
    Free,
    /// A script offered to the session at its place in the line: this app's to take
    /// back until the line reads and starts it.
    Offered(Offer),
    /// A script the session has, as `job`, until the session answers how it ended.
    Running {
        job: JobId,
    },
    /// A continuation the session was asked for.
    Asked,
}
impl Claim {
    /// Take back the script the session has nothing of yet, if there is one.
    fn withdraw(&mut self) -> Option<PathBuf> {
        let Self::Offered(script) = self else {
            return None;
        };
        let path = script.take()?;
        *self = Self::Free;
        Some(path)
    }
}

impl App {
    /// Create the session `action` waits for, from a draft with nothing starting.
    pub(super) fn begin_session(&mut self, action: PendingStart) {
        let (model, mode) = action.selection();
        if !self.catalog().models.contains_key(model) {
            self.notice(crate::tui::format::unknown_model(model));
            self.pause(Paused::Stopped);
            return self.park_action(action);
        }
        let (model, mode) = (model.clone(), mode.clone());
        let scope = match self.scope.as_mut().map(super::scope::ScopePanel::freeze) {
            None => None,
            Some(Ok(reply)) => Some(reply),
            Some(Err(invalid)) => {
                // Delivery waits for an explicit retry once the field is corrected,
                // never the first value that happens to parse mid-edit.
                self.scope_invalid(invalid);
                self.pause(Paused::Stopped);
                return self.park_action(action);
            }
        };
        let Phase::Draft {
            creation: creation @ Creation::Idle,
            ..
        } = &mut self.phase
        else {
            return self.park_action(action);
        };
        *creation = Creation::For(action);
        let (tx, sessions) = (self.tx.clone(), self.sessions.clone());
        let catalog = self.drafts.catalog().catalog.clone();
        let opening = Opening::New {
            product: catalog.profile.host.clone(),
            place: Place::Own,
            scope,
            model,
            mode: Some(mode),
            approvals: self.approvals.get(),
            mcp: catalog.default_mcp(),
            attendance: skyhook_display::Attendance::Attended,
            blocked: self.drafts.blocked.clone(),
        };
        let (asked, drafted) = (self.drafts.asked_again(&self.sessions), tx.clone());
        let open = async move {
            let opened = PreparedObservation::open(&sessions, opening, None).await;
            // The configuration changed since the drafts' catalog was asked: they take
            // what it offers now, ahead of the refusal.
            if let Err(Refusal::UnknownModel(_) | Refusal::UnknownMode(_)) = &opened {
                drop(drafted.send(Work::Drafted(Box::new(asked.await))));
            }
            opened
        };
        shell::open_in_background(open, move |result| {
            let result = result.map(Box::new);
            match tx.send(Work::Started { result }) {
                Err(mpsc::error::SendError(Work::Started {
                    result: Ok(prepared),
                })) => Some(*prepared),
                _ => None,
            }
        });
        self.dirty = true;
    }
    pub(super) fn session_started(&mut self, prepared: PreparedObservation) {
        let draft = self.root_agent().clone();
        let pending = match &mut self.phase {
            Phase::Draft { creation, .. } => creation.end(),
            Phase::Open { .. } => None,
        };
        // A new session keeps the panel its draft was sent with.
        let PreparedObservation {
            active,
            scope: _,
            budget,
            shown:
                super::observation::Shown {
                    snapshot,
                    projection,
                    window,
                    ..
                },
        } = prepared;
        self.phase = Phase::open(active, self.tx.clone());
        self.snapshot = *snapshot;
        self.projection = *projection;
        self.window = window.map(|window| *window);
        self.budget = budget;
        self.selected = self.root_agent().clone();
        self.views.transfer(&draft, self.selected.clone());
        for status in &mut self.unsaved_status {
            if status.agent == draft {
                status.agent = self.selected.clone();
            }
        }
        self.content_cache = model::ContentCache::default();
        self.render.reset_session();
        self.refresh();
        self.sync_prompts();
        self.show_warnings(&[]);
        self.load_title();
        if self.stage == Stage::Stopping {
            self.finish_shutdown(self.viewer().cloned());
            return;
        }
        // A choice made since the opening was sent holds for the session too, ahead of
        // its first input on the line.
        if let Some(mode) = self.approvals.get()
            && self.snapshot.views.approvals != Some(mode)
        {
            self.ask(super::line::Ask::Approvals(mode));
        }
        match pending {
            Some(PendingStart::Input(input)) => {
                self.queue.push_front(*input);
                self.deliver_queue();
            }
            Some(PendingStart::Script { path, .. }) => self.start_script(path),
            None => self.deliver_queue(),
        }
    }
    /// Settle an action that does not start: input returns to the head of the
    /// queue, and a script is dropped.
    fn park_action(&mut self, action: PendingStart) {
        match action {
            PendingStart::Input(input) => self.queue.push_front(*input),
            PendingStart::Script { path, .. } => self.script_dropped(&path),
        }
    }
    fn script_dropped(&mut self, path: &Path) {
        self.notice(format!("Script {} was not run", path.display()));
    }
    /// Take back what this app waits to start, which its session has nothing of yet:
    /// what a session is being created for, or a script the line has not sent. A
    /// session being created opens to a stopped queue, the input it was created for
    /// at its head, and a script is dropped.
    pub(super) fn withdraw_start(&mut self) -> TakenBack {
        match &mut self.phase {
            Phase::Draft {
                creation: Creation::Idle,
                ..
            } => return TakenBack::Nothing,
            Phase::Draft { creation, .. } => {
                let created = std::mem::replace(creation, Creation::Queue);
                self.pause(Paused::Stopped);
                if let Creation::For(action) = created {
                    self.park_action(action);
                }
            }
            Phase::Open { claim, .. } => {
                let Some(path) = claim.withdraw() else {
                    return TakenBack::Nothing;
                };
                self.script_dropped(&path);
            }
        }
        TakenBack::Start
    }
    /// The drafts' catalog asked again of this app's sessions, as they are configured now.
    pub fn ask_drafts(
        &self,
    ) -> impl Future<Output = Result<skyhook_display::DraftCatalog, Refusal>> + Send + 'static {
        self.drafts.asked_again(&self.sessions)
    }

    /// The drafts' catalog `asked` again, which this draft reads.
    pub fn drafted(&mut self, asked: Result<skyhook_display::DraftCatalog, Refusal>) {
        match asked {
            Ok(catalog) => *self.drafts.catalog.borrow_mut() = std::sync::Arc::new(catalog),
            Err(refusal) => return self.notice(crate::tui::format::refusal(&refusal)),
        }
        self.redrafted();
    }

    /// The drafts' catalog was asked again: a draft whose model or mode it no longer
    /// offers, and what the draft queued on them, take its defaults.
    pub fn redrafted(&mut self) {
        let drafted = self.drafts.catalog();
        let catalog = &drafted.catalog;
        if let Phase::Draft { .. } = self.phase {
            self.model = drafted.model_of(Some(&self.model)).clone();
            if !catalog.modes.contains_key(&self.mode) {
                self.mode = drafted.default_mode.clone();
            }
            for row in &mut self.queue {
                if !catalog.models.contains_key(&row.model) {
                    row.model.clone_from(&self.model);
                }
                if !catalog.modes.contains_key(&row.mode) {
                    row.mode.clone_from(&self.mode);
                }
            }
        }
        self.dirty = true;
    }

    pub(super) fn start_failed(&mut self, error: Refusal) {
        self.pause(Paused::Stopped);
        // The drafts' catalog was asked again ahead of a refusal of what it no longer has.
        let gone = matches!(error, Refusal::UnknownModel(_) | Refusal::UnknownMode(_));
        let notice = match &error {
            Refusal::UnknownModel(model) if *model != self.model => {
                format!(
                    "model `{model}` is not configured; the draft takes `{}`",
                    self.model
                )
            }
            Refusal::UnknownMode(mode) if *mode != self.mode => {
                format!(
                    "mode `{mode}` is not configured; the draft takes `{}`",
                    self.mode
                )
            }
            _ => crate::tui::format::refusal(&error),
        };
        self.notice(notice);
        if let Some(panel) = self.scope.as_mut() {
            panel.reopen();
            self.scope_changed();
        }
        if let Phase::Draft { creation, .. } = &mut self.phase
            && let Some(action) = creation.end()
        {
            self.park_action(action);
            if gone {
                self.redrafted();
            }
        }
        if self.stage == Stage::Stopping {
            self.finish_shutdown(None);
        }
    }
    /// Submit the command-line prompt. When an image cannot be read, keep the
    /// prompt as an editable draft so the user can fix it and resend.
    pub async fn start_prompt(&mut self, text: String, images: Vec<PathBuf>) {
        match skyhook::attachment::read_images(&self.workspace, &images).await {
            Ok(attachments) => self.submit(Submission { text, attachments }),
            Err(error) => {
                self.notice(error.to_string());
                self.replace_draft(Submission {
                    text,
                    attachments: Vec::new(),
                });
                self.dirty = true;
            }
        }
    }
    pub fn start_script(&mut self, path: PathBuf) {
        if self.busy() {
            self.toast("Wait for the current operation before starting a script");
            return;
        }
        let title = path.display().to_string();
        let Phase::Open { line, claim, .. } = &mut self.phase else {
            let (model, mode) = (self.model.clone(), self.mode.clone());
            return self.begin_session(PendingStart::Script { path, model, mode });
        };
        let script = Offer::new(path);
        let _ = line.send(Ask::Script(script.clone()));
        *claim = Claim::Offered(script);
        self.set_title(&title);
    }
    /// The session took on the script this app offered it, as `job`: how that ends
    /// is asked of the session, whatever this app observes of it meanwhile.
    pub(super) fn script_started(&mut self, Scripted { job }: Scripted) {
        if let Phase::Open { claim, .. } = &mut self.phase
            && let Claim::Offered(_) = claim
        {
            *claim = Claim::Running { job };
            // An answer ends the hold; a connection that went, which alone leaves the
            // call unanswered, does not: the script runs on where its session does.
            self.call(Outcome { job }, move |ended| {
                let ended = ended.ok()?;
                Some(Work::ScriptEnded { job, ended })
            });
        }
    }
    /// This app's script `job` ended, as the session says: the root is released, and a
    /// script that failed ends the operation as a failed one, saying why.
    pub(super) fn script_ended(&mut self, job: JobId, ended: Ended) {
        if let Phase::Open {
            claim: Claim::Running { job: running },
            ..
        } = &self.phase
            && *running == job
        {
            let result = match ended.end {
                JobEnd::Failed => Err(OperationError::Script(Box::new(ended))),
                JobEnd::Completed | JobEnd::Cancelled | JobEnd::Interrupted => Ok(()),
            };
            self.root_operation_ended(result);
        }
    }
    pub fn shutdown(&mut self) {
        let viewer = self.viewer().cloned();
        self.stop(viewer);
    }
    /// Leave the session as the terminal quits: one this app's opening launched is
    /// rooted here and stops; one it joined runs on where it is rooted.
    pub fn quit(&mut self) {
        let launched = self
            .viewer()
            .filter(|viewer| viewer.entry() == Entry::Launched);
        self.stop(launched.cloned());
    }
    fn stop(&mut self, stopped: Option<Viewer>) {
        if self.stage != Stage::Running {
            return;
        }
        self.pause(Paused::Stopped);
        self.stage = Stage::Stopping;
        // A creation task owns a handle which must arrive before teardown.
        if !self.creating() {
            self.finish_shutdown(stopped);
        }
        self.dirty = true;
    }
    /// A session is being created for a draft, whether for its first action still or
    /// for its queue.
    pub(super) fn creating(&self) -> bool {
        matches!(
            self.phase,
            Phase::Draft {
                creation: Creation::For(_) | Creation::Queue,
                ..
            }
        )
    }
    /// Whether a script or continuation this app ran owns the root.
    pub(super) fn owns_root(&self) -> bool {
        matches!(
            self.phase,
            Phase::Open {
                claim: Claim::Offered(_) | Claim::Running { .. } | Claim::Asked,
                ..
            }
        )
    }
    /// Hold the root as `claim` says, or release it.
    pub(super) fn claim_root(&mut self, held: Claim) {
        if let Phase::Open { claim, .. } = &mut self.phase {
            *claim = held;
        }
    }
    /// The slot shut its session down, or is doing so.
    pub fn stopping(&self) -> bool {
        self.stage != Stage::Running
    }
    pub(super) fn finish_shutdown(&mut self, viewer: Option<Viewer>) {
        let (tx, agent) = (self.tx.clone(), self.root_agent().clone());
        let flushed = self.flushed();
        tokio::spawn(async move {
            flushed.await;
            // Stopped, and so closed, before the host lets go of the slot, so it reopens
            // at once; what stopping it met is shown, as its journal is closed by then,
            // and a failed journal shows itself.
            if let Some(viewer) = &viewer
                && let Err(e) = viewer.call(Shutdown).await
                && !matches!(e, Refusal::JournalFailed(_))
            {
                let session = viewer.facts().id;
                let message = e.to_string();
                let _ = tx.send(Work::Unsaved {
                    session,
                    agent,
                    message,
                });
            }
            let _ = tx.send(Work::Stopped);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::super::played::observe_record;
    use super::super::tests::*;
    use super::*;
    use crate::tui::commands::Command;
    use crate::tui::editor::TextField;
    use crate::tui::format;
    use crossterm::event::{KeyCode, KeyModifiers as M};
    use skyhook_display::session::SessionEvent;
    use skyhook_media::Attachment;
    use std::assert_matches;
    use tokio::sync::mpsc;

    /// What the terminal blocks reaches each session it creates: its draft is offered no
    /// mode listing it, and the root holds none of it.
    #[tokio::test]
    async fn the_terminals_block_reaches_a_session_it_creates() {
        use skyhook_display::Grants;
        use skyhook_display::tool::policy::Capability::{Exec, Network, Read};
        use skyhook_display::tool::policy::CapabilitySet;
        let (_root, local) = draft_fixture().await;
        let blocked = CapabilitySet::from_iter([Exec, Network])
            .try_into()
            .unwrap();
        let drafts = super::tests::drafts_blocking(&local.sessions, blocked).await;
        let (sessions, workspace, prefs, tx) = (
            local.sessions.clone(),
            local.workspace.clone(),
            local.prefs.clone(),
            local.tx.clone(),
        );
        let mut app = App::new(None, sessions, workspace, (None, None), prefs, drafts, tx);
        let catalog = app.catalog();
        let mut modes = catalog.modes.values();
        assert!(!modes.any(|mode| mode.capabilities.contains(&Exec)));
        let mut work = capture_work(&mut app);
        app.submit("first".into());
        let Work::Started { result } = next_lifecycle(&mut work).await else {
            panic!("the session is created");
        };
        app.session_started(*result.unwrap());
        let viewer = app.viewer().unwrap().clone();
        let agent = viewer.facts().root.clone();
        let grants = bounded(viewer.call(Grants { agent })).await.unwrap();
        let running = grants.running.unwrap();
        assert!(running.contains(&Read), "{running:?}");
        assert!(
            !running.contains(&Exec) && !running.contains(&Network),
            "{running:?}"
        );
        shut_down(&app).await;
    }

    /// A draft refused for a model the configuration no longer has, as once it changed
    /// since the drafts' catalog was asked, asks the catalog again ahead of the refusal,
    /// is told it takes a model the catalog offers, and opens on it as it is retried.
    #[tokio::test]
    async fn a_draft_refused_a_gone_model_asks_its_catalog_again() {
        let (_root, mut app) = draft_fixture().await;
        let changed = crate::tests::CONFIG.replace("first:", "other:");
        let skyhook = skyhook::product::Skyhook;
        app.sessions = super::tests::sessions_of(&skyhook, &app.workspace, &changed).await;
        let mut rx = capture_work(&mut app);
        app.submit("first".into());
        let mut drafted = Vec::new();
        let refused = bounded(async {
            loop {
                match rx.recv().await.unwrap() {
                    work @ Work::Started { .. } => return work,
                    work @ Work::Drafted(_) => drafted.push(work),
                    _ => {}
                }
            }
        });
        let refused = refused.await;
        assert_eq!(drafted.len(), 1);
        drafted.into_iter().for_each(|work| app.work(work));
        assert!(matches!(refused, Work::Started { result: Err(_), .. }));
        app.work(refused);
        let other: skyhook_display::provider::model::ModelRef = "test/other".parse().unwrap();
        assert!(app.catalog().models.keys().eq([&other]));
        assert_eq!(app.model, other);
        let shown = "model `test/first` is not configured; the draft takes `test/other`";
        let notices = app.unsaved_status.iter().map(|status| &status.message);
        assert!(
            notices.clone().any(|notice| notice == shown),
            "{:?}",
            Vec::from_iter(notices)
        );
        app.command(crate::tui::commands::Command::Retry);
        let opened = started(&mut rx).await;
        app.session_started(opened);
        shut_down(&app).await;
    }

    #[tokio::test]
    async fn unreadable_start_image_keeps_the_prompt_as_a_draft() {
        let (_root, mut app) = draft_fixture().await;
        app.start_prompt("long prompt".into(), vec!["typo.png".into()])
            .await;
        assert_eq!(app.editor.expanded_text(), "long prompt");
        assert!(app.editor.attachments().is_empty());
        assert!(app.history.is_empty() && app.queue.is_empty());
        assert!(!app.creating() && app.viewer().is_none());
    }

    async fn started(rx: &mut mpsc::UnboundedReceiver<Work>) -> PreparedObservation {
        let Work::Started {
            result: Ok(prepared),
        } = next_lifecycle(rx).await
        else {
            panic!("session creation should succeed");
        };
        *prepared
    }

    async fn fail_creation(app: &mut App, rx: &mut mpsc::UnboundedReceiver<Work>) {
        let work = next_lifecycle(rx).await;
        assert!(matches!(work, Work::Started { result: Err(_), .. }));
        app.work(work);
    }

    /// Model proofs cannot be invalidated after selection, so fail creation at
    /// the real filesystem boundary instead.
    fn block_sessions(app: &App) {
        let sessions = sessions_directory(app);
        std::fs::create_dir_all(sessions.parent().unwrap()).unwrap();
        std::fs::write(sessions, "not a directory").unwrap();
    }

    fn queued(app: &App) -> Vec<(&str, String, &[Attachment])> {
        let rows = app.queue.iter();
        rows.map(|row| {
            (
                &*row.submission.text,
                row.model.to_string(),
                &row.submission.attachments[..],
            )
        })
        .collect()
    }

    #[tokio::test]
    async fn first_submit_creates_once_and_preserves_queue_models_and_draft() {
        let (_root, mut app) = draft_fixture().await;
        let mut rx = capture_work(&mut app);
        app.submit("first input".into());
        assert!(app.creating() && app.viewer().is_none());
        app.model = "test/second".parse().unwrap();
        let attachments = vec![png_attachment("queued.png").await];
        app.submit(Submission {
            text: "second input".into(),
            attachments,
        });
        app.editor.set("still composing".into());
        app.editor.insert_paste("unsent attachment".into());
        let prepared = started(&mut rx).await;
        assert_eq!(
            std::fs::read_dir(sessions_directory(&app)).unwrap().count(),
            1
        );
        app.session_started(prepared);
        // The session cannot take the second row's model, so it refuses the batch,
        // which stays queued whole.
        bounded(async {
            while app.paused.is_none() {
                let work = recv(&mut rx).await;
                app.work(work);
            }
        })
        .await;
        assert!(!app.creating());
        let image = [png_attachment("queued.png").await];
        assert_eq!(
            queued(&app),
            [
                ("first input", "test/first".to_owned(), &[][..]),
                ("second input", "test/second".to_owned(), &image[..])
            ]
        );
        app.remove_queued(crate::tui::app::QueuedInputId::Unsent(app.queue[1].id));
        app.command(Command::Resume);
        app.tick();
        assert!(app.busy());
        bounded(async {
            while app.history.is_empty() {
                let work = recv(&mut rx).await;
                app.work(work);
            }
        })
        .await;
        assert_eq!(app.history, ["first input"]);
        assert_eq!(app.model, "test/second".parse().unwrap());
        assert_eq!(
            app.editor.expanded_text(),
            "still composingunsent attachment"
        );
        let pastes: Vec<_> = app.editor.pastes().map(|(_, text)| text).collect();
        assert_eq!(pastes, ["unsent attachment"]);
        shut_down(&app).await;
    }

    #[tokio::test]
    async fn failed_creation_retains_inputs_and_can_resume_without_duplicate_creation() {
        let (_root, mut app) = draft_fixture().await;
        let mut rx = capture_work(&mut app);
        block_sessions(&app);
        let attachments = vec![png_attachment("first.png").await];
        app.submit(Submission {
            text: "first".into(),
            attachments,
        });
        app.model = "test/second".parse().unwrap();
        app.submit("second".into());
        app.editor.set("new draft".into());
        fail_creation(&mut app, &mut rx).await;
        assert!(!app.busy() && app.paused.is_some() && app.viewer().is_none());
        let image = [png_attachment("first.png").await];
        assert_eq!(
            queued(&app),
            [
                ("first", "test/first".to_owned(), &image[..]),
                ("second", "test/second".to_owned(), &[])
            ]
        );
        assert_eq!(app.editor.text(), "new draft");
        std::fs::remove_file(sessions_directory(&app)).unwrap();
        app.command(Command::Resume);
        app.tick();
        assert!(app.creating());
        app.tick();
        assert_eq!(app.queue.len(), 1);
        let prepared = started(&mut rx).await;
        app.shutdown();
        app.session_started(prepared);
        app.work(next_lifecycle(&mut rx).await);
        assert_eq!(app.stage, Stage::Stopped);
        assert!(!app.sending(), "shutdown must suppress the pending prompt");
    }

    /// An interrupt while the first session is created takes its prompt back: the
    /// session opens with the prompt at the head of a stopped queue, which a resume
    /// sends.
    #[tokio::test]
    async fn an_interrupt_during_creation_holds_the_first_prompt() {
        let (_root, mut app) = draft_fixture().await;
        let mut rx = capture_work(&mut app);
        app.submit("first input".into());
        key(&mut app, KeyCode::Esc, M::NONE);
        assert!(app.creating());
        let prepared = started(&mut rx).await;
        app.session_started(prepared);
        app.tick();
        assert!(!app.busy() && app.paused == Some(Paused::Stopped));
        let held = [("first input", "test/first".to_owned(), &[][..])];
        assert_eq!(queued(&app), held);
        key(&mut app, KeyCode::Enter, M::NONE);
        bounded(async {
            while app.history.is_empty() {
                let work = recv(&mut rx).await;
                app.work(work);
            }
        })
        .await;
        assert_eq!(app.history, ["first input"]);
        shut_down(&app).await;
    }

    /// Once a Ctrl+C has taken back what a draft's session is being created for, the
    /// next asks to exit.
    #[tokio::test]
    async fn a_second_ctrl_c_during_creation_exits() {
        let (_root, mut app) = draft_fixture().await;
        let _rx = capture_work(&mut app);
        app.submit("first input".into());
        key(&mut app, KeyCode::Char('c'), M::CONTROL);
        assert_eq!(app.paused, Some(Paused::Stopped));
        key(&mut app, KeyCode::Char('c'), M::CONTROL);
        assert!(app.menu.is_some() || app.host.is_some());
    }

    fn script(root: &tempfile::TempDir) -> PathBuf {
        let path = root.path().join("script.js");
        std::fs::write(&path, "return 1;").unwrap();
        path
    }

    /// An interrupt while a session is created for a script drops the script: the
    /// session opens with nothing starting.
    #[tokio::test]
    async fn an_interrupt_during_creation_drops_the_initial_script() {
        let (root, mut app) = draft_fixture().await;
        let mut rx = capture_work(&mut app);
        let path = script(&root);
        app.start_script(path.clone());
        key(&mut app, KeyCode::Char('c'), M::CONTROL);
        assert!(app.creating() && app.stage == Stage::Running);
        let dropped = format!("Script {} was not run", path.display());
        assert_eq!(unsaved(&app, app.root_agent()), [dropped]);
        let prepared = started(&mut rx).await;
        app.session_started(prepared);
        assert!(!app.busy());
        shut_down(&app).await;
    }

    /// The job of the script `app`'s session took on next, what `app` was sent before
    /// that applied.
    async fn started_script(app: &mut App, rx: &mut mpsc::UnboundedReceiver<Work>) -> JobId {
        loop {
            match recv(rx).await {
                Work::Scripted(scripted) => {
                    app.work(Work::Scripted(scripted));
                    break scripted.job;
                }
                work => app.work(work),
            }
        }
    }

    /// How `job` of `app`'s session ended, as its journal says.
    async fn ended(app: &App, job: JobId) -> JobEnd {
        let records = journal(app.viewer().unwrap()).await;
        let ended = records.iter().find_map(|record| match &record.event {
            SessionEvent::JobFinished {
                job: ended, state, ..
            } if *ended == job => Some(*state),
            _ => None,
        });
        ended.expect("the job ended")
    }

    /// A script offered to the session is this app's until the line starts it: an
    /// interrupt before then takes it back and drops it. One asked once the line has
    /// started it, even before this app hears so, stops it in the session, which says
    /// so, and its end releases the root.
    #[tokio::test]
    async fn an_interrupt_takes_back_a_script_or_stops_it_once_started() {
        let (root, mut app) = fixture().await;
        let mut rx = capture_work(&mut app);
        let path = script(&root);
        let release = hold_line(&mut app);
        app.start_script(path.clone());
        key(&mut app, KeyCode::Esc, M::NONE);
        assert!(!app.busy());
        release.send(()).unwrap();
        let dropped = format!("Script {} was not run", path.display());
        let noted = |event: &SessionEvent| matches!(event, SessionEvent::Status { message } if *message == dropped);
        observe_record(&mut app, noted).await;
        let sleeping = root.path().join("sleeping.js");
        std::fs::write(&sleeping, "await sleep(60000);").unwrap();
        app.start_script(sleeping);
        app.flushed().await;
        key(&mut app, KeyCode::Esc, M::NONE);
        assert!(app.owns_root());
        let job = started_script(&mut app, &mut rx).await;
        let stopped = loop {
            match recv(&mut rx).await {
                Work::Interrupted { count } => break count,
                work => app.work(work),
            }
        };
        assert_eq!(stopped, 1);
        app.work(Work::Interrupted { count: stopped });
        worked(&mut app, &mut rx, |app| !app.owns_root()).await;
        assert_eq!(ended(&app, job).await, JobEnd::Cancelled);
        assert_eq!(app.paused, None);
        let noted = |event: &SessionEvent| matches!(event, SessionEvent::Status { message } if message == "Interrupted");
        observe_record(&mut app, noted).await;
        shut_down(&app).await;
    }

    /// A script that fails on its own releases the root, pauses the queue, and says
    /// why under its card.
    #[tokio::test]
    async fn a_script_that_fails_pauses_the_queue_and_says_why() {
        let (root, mut app) = fixture().await;
        let mut rx = capture_work(&mut app);
        let failing = root.path().join("failing.js");
        std::fs::write(&failing, "throw new Error('failed');").unwrap();
        app.start_script(failing);
        let job = started_script(&mut app, &mut rx).await;
        worked(&mut app, &mut rx, |app| !app.owns_root()).await;
        assert_eq!(ended(&app, job).await, JobEnd::Failed);
        assert_eq!(app.paused, Some(Paused::Stopped));
        let outcome = app.viewer().unwrap().call(Outcome { job }).await.unwrap();
        let why = OperationError::Script(Box::new(outcome)).to_string();
        assert!(why.contains("failed at line 1"), "{why}");
        let said = |event: &SessionEvent| matches!(event, SessionEvent::Status { message } if *message == why);
        observe_record(&mut app, said).await;
        shut_down(&app).await;
    }

    /// A session whose journal fails under this app's script says how the script ended,
    /// as its reopen reads it: the root is released, and Ctrl+C asks to exit.
    #[tokio::test]
    async fn a_failed_journal_under_a_script_releases_the_root() {
        use super::super::played::{fail_journal, played_fixture};
        let (root, mut app, _model, session) = played_fixture().await;
        let mut rx = capture_work(&mut app);
        let sleeping = root.path().join("sleeping.js");
        std::fs::write(&sleeping, "await sleep(60000);").unwrap();
        app.start_script(sleeping);
        started_script(&mut app, &mut rx).await;
        fail_journal(&app, &session).await;
        worked(&mut app, &mut rx, |app| !app.owns_root()).await;
        key(&mut app, KeyCode::Char('c'), M::CONTROL);
        assert!(app.menu.is_some() || app.host.is_some());
    }

    /// An `Outcome` the session does not answer, as when the connection went, leaves
    /// the root held.
    #[tokio::test]
    async fn a_refused_outcome_leaves_the_root_held() {
        use skyhook_display::Scripted;
        let (_root, mut app) = fixture().await;
        let mut rx = capture_work(&mut app);
        let job = JobId::new(999_999).unwrap();
        let viewer = app.viewer().unwrap().clone();
        if let Phase::Open { claim, .. } = &mut app.phase {
            *claim = Claim::Offered(Offer::new("x.js".into()));
        }
        app.script_started(Scripted { job });
        assert!(viewer.call(Outcome { job }).await.is_err());
        for _ in 0..50 {
            tokio::task::yield_now().await;
        }
        while let Ok(work) = rx.try_recv() {
            app.work(work);
        }
        assert!(app.owns_root() && app.busy());
        shut_down(&app).await;
    }

    /// Apply the work `app` is sent until `done`.
    async fn worked(
        app: &mut App,
        rx: &mut mpsc::UnboundedReceiver<Work>,
        done: impl Fn(&App) -> bool,
    ) {
        while !done(app) {
            let work = recv(rx).await;
            app.work(work);
        }
    }

    /// An interrupt while a session is created stops what waits here from being
    /// sent once it opens, whatever an earlier interrupt took back and a resume let
    /// go again since.
    #[tokio::test]
    async fn an_interrupt_during_creation_holds_what_was_resumed_since_the_last() {
        let (_root, mut app) = draft_fixture().await;
        let mut rx = capture_work(&mut app);
        app.submit("first".into());
        key(&mut app, KeyCode::Esc, M::NONE);
        app.editor.set("second".into());
        key(&mut app, KeyCode::Enter, M::NONE);
        assert_eq!(app.paused, None);
        key(&mut app, KeyCode::Esc, M::NONE);
        let prepared = started(&mut rx).await;
        app.session_started(prepared);
        app.tick();
        assert!(!app.busy() && app.paused == Some(Paused::Stopped));
        let held = ["first", "second"].map(|text| (text, "test/first".to_owned(), &[][..]));
        assert_eq!(queued(&app), held);
        shut_down(&app).await;
    }

    #[tokio::test]
    async fn an_unconfigured_model_keeps_the_input_queued_and_pauses() {
        let (_root, mut app) = draft_fixture().await;
        app.model = "test/removed".parse().unwrap();
        app.submit("input".into());
        assert_eq!(
            unsaved(&app, app.root_agent()),
            ["model `test/removed` is not configured; choose another with /model"]
        );
        assert!(app.paused.is_some() && !app.creating());
        assert_eq!(app.queue.len(), 1);
    }

    #[tokio::test]
    async fn shutdown_waits_for_failed_creation() {
        let (_root, mut app) = draft_fixture().await;
        let mut rx = capture_work(&mut app);
        block_sessions(&app);
        app.submit("unsent".into());
        app.shutdown();
        assert_ne!(app.stage, Stage::Stopped);
        fail_creation(&mut app, &mut rx).await;
        app.work(next_lifecycle(&mut rx).await);
        assert!(app.stage == Stage::Stopped && sessions_directory(&app).is_file());
    }

    /// A failed journal stops the session as a crash would: its queued rows go,
    /// its conversation shows why once, and it stays open until it is closed.
    #[tokio::test]
    async fn a_failed_journal_stops_the_session_and_shows_why_in_its_conversation() {
        use super::super::played::{fail_journal, observe_until, played_fixture};
        let (_root, mut app, mut model, session) = played_fixture().await;
        let mut rx = capture_work(&mut app);
        app.submit("first".into());
        let _turn = model.turn().await;
        app.submit("queued".into());
        let queued = |app: &App| app.root_rows().iter().any(|row| row.text == "queued");
        observe_until(&mut app, queued).await;
        fail_journal(&app, &session).await;
        observe_until(&mut app, |app| app.snapshot.phase.failure().is_some()).await;
        app.flushed().await;
        while let Ok(work) = rx.try_recv() {
            app.work(work);
        }
        assert!(app.stage != Stage::Stopped, "stopped");
        assert!(app.root_rows().is_empty() && app.queue.is_empty());
        app.rebuild_content();
        let shown = (app.entries().iter())
            .filter(|entry| entry.text().contains("could not write the session journal"));
        assert_eq!(shown.count(), 1);
        app.command(Command::Close);
        app.work(next_lifecycle(&mut rx).await);
        assert_eq!(app.stage, Stage::Stopped);
    }

    /// What a failed journal cut short reads as stopped: a job's card on the Jobs tab
    /// where it is already shown, as its own update would show it, a request's row on
    /// the Requests tab, and a child its background work kept alive after it answered
    /// as interrupted, out of the live tree.
    #[tokio::test]
    async fn a_failed_journal_stops_the_calls_it_cut_short() {
        use super::super::played::{
            answered, ask, call, children, count, fail_journal, observe_until, played_fixture,
        };
        use crate::tui::model::AgentDisplayState;
        use serde_json::json;
        use skyhook_display::job::JobState;
        use skyhook_display::provider::protocol::ContextId;
        let (_root, mut app, mut played, session) = played_fixture().await;
        app.tab = model::Tab::Jobs;
        super::super::tests::settled(&mut app).await;
        let root = app.root_agent().clone();
        let _asked = ask(app.viewer().unwrap(), "delegate");
        let task = json!({"prompt": "work", "bg": true});
        played
            .turn()
            .await
            .end(vec![call("agent", "agent", task, 0)]);
        // The root's next request stays open while its child answers.
        let mut turns = [played.turn().await, played.turn().await];
        if turns[0].context == ContextId::from(&root) {
            turns.swap(0, 1);
        }
        let [child_turn, _turn] = turns;
        let work = json!({"source": "await sleep(60000);", "bg": true});
        child_turn.end(vec![call("work", "script", work, 0)]);
        played.turn().await.answer("done");
        let shown = |app: &App| {
            let mut entries = app.entries().iter().rev();
            entries.find_map(|entry| {
                let call = matches!(entry.key(), model::EntryKey::Request(_));
                (call || entry.job_id().is_some()).then_some(entry.timing)
            })
        };
        // Folded as the host folds, so only what the update changed rebuilds.
        observe_until(&mut app, |app| {
            matches!(shown(app), Some(format::Timing::Since(_)))
                && count(&app.journal, answered) == 1
        })
        .await;
        assert!(app.projection.has_active_children());
        fail_journal(&app, &session).await;
        observe_until(&mut app, |app| app.snapshot.phase.failure().is_some()).await;
        assert_matches!(shown(&app), Some(format::Timing::Took { .. }));
        app.set_tab(model::Tab::Requests);
        super::super::tests::settled(&mut app).await;
        assert_matches!(shown(&app), Some(format::Timing::Took { .. }));
        let child = children(&app.journal).remove(0);
        let mut agents = app.projection.agents.iter();
        let child = agents.find(|info| info.id == child).unwrap();
        let interrupted = AgentDisplayState::Job(JobState::Interrupted);
        assert_eq!(app.projection.status(child, &app.snapshot), interrupted);
        assert!(!app.projection.has_active_children());
    }
}
