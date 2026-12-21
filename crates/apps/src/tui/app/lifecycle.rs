use super::events::Work;
use super::line::{Ask, Offer, TakenBack};
use super::observation::ActiveObservation;
use super::queue::QueuedInput;
use super::{App, Phase, Stage, Stop};
use crate::OperationError;
use crate::tui::composer::Submission;
use crate::tui::{model, shell};
use skyhook::display::Viewer;
use skyhook_base::job::JobId;
use skyhook_display::config::delegation::ModelChoice;
use skyhook_display::config::mode::ModeName;
use skyhook_display::job::{Ended, JobEnd};
use skyhook_display::{Begin, FirstMessage, Outcome, Picked, Refusal, Scripted, Shutdown};
use std::path::{Path, PathBuf};
use tokio::sync::mpsc;

/// What a new session is created for, and what it starts on and in.
pub(super) enum PendingStart {
    Input(Box<QueuedInput>),
    Script {
        path: PathBuf,
        choice: ModelChoice,
        mode: ModeName,
    },
}
impl PendingStart {
    fn selection(&self) -> (&ModelChoice, &ModeName) {
        match self {
            Self::Input(input) => (&input.choice, &input.mode),
            Self::Script { choice, mode, .. } => (choice, mode),
        }
    }
}

/// A draft's session as it is created, one at a time.
pub(super) enum Creation {
    Idle,
    /// For the action that starts once it exists.
    For(PendingStart),
    /// For an action an interrupt stopped meanwhile: the first input its opening carries,
    /// whose turn is stopped once the session exists, or none, its script dropped.
    Interrupted(Option<Box<QueuedInput>>),
}
impl Creation {
    /// Take the input the opening carried, interrupted or not, or the script not yet run.
    fn end(&mut self) -> Option<PendingStart> {
        match std::mem::replace(self, Self::Idle) {
            Self::For(action) => Some(action),
            Self::Interrupted(input) => input.map(PendingStart::Input),
            Self::Idle => None,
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
    /// The opening began a turn; until observed, it is still work to interrupt.
    First,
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
    /// Create the session `action` waits for, from a draft with nothing starting: one
    /// opened with an input as its first message, whose first turn runs as it opens.
    pub(super) fn begin_session(&mut self, action: PendingStart) {
        let (choice, mode) = action.selection();
        let catalog = self.catalog();
        let unavailable = if !catalog.offers(choice) {
            Some(crate::tui::format::unknown(choice))
        } else if !catalog.modes.contains_key(mode) {
            Some(crate::tui::format::refusal(&Refusal::UnknownMode(
                mode.clone(),
            )))
        } else {
            None
        };
        if let Some(reason) = unavailable {
            self.notice(reason);
            self.queue_stopped = true;
            return self.park_action(action);
        }
        let (choice, mode) = (choice.clone(), mode.clone());
        let scope = match self.scope.as_mut().map(super::scope::ScopePanel::freeze) {
            None => None,
            Some(Ok(reply)) => Some(reply),
            Some(Err(invalid)) => {
                // Delivery waits for an explicit retry once the field is corrected,
                // never the first value that happens to parse mid-edit.
                self.scope_invalid(invalid);
                self.queue_stopped = true;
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
        let message = match &action {
            PendingStart::Input(input) => Some(FirstMessage {
                text: input.submission.text.clone(),
                attachments: input.submission.attachments.clone(),
            }),
            PendingStart::Script { .. } => None,
        };
        // Submission commits to the settings shown, even if the opening is refused.
        self.choice_picked = true;
        self.mode_picked = true;
        *creation = Creation::For(action);
        let (tx, sessions) = (self.tx.clone(), self.sessions.clone());
        let drafted = self.drafts.catalog();
        let picked = Picked {
            choice,
            mode,
            approvals: self.approvals(),
            mcp: drafted.catalog.default_mcp(),
            scope,
        };
        let place = self.drafts.rooting.place(&self.workspace);
        let blocked = self.drafts.blocked.clone();
        let attended = skyhook_display::Attendance::Attended;
        let script = message.is_none();
        let opening = drafted.opening(attended, place, blocked, picked, message);
        let (asked, drafted) = (self.drafts.asked_again(&self.sessions), tx.clone());
        let open = async move {
            let opened = sessions.open(opening).await;
            // Refresh the pickers ahead of the refusal, without changing the draft.
            if let Err(
                Refusal::UnknownModel(_) | Refusal::UnknownDelegation(_) | Refusal::UnknownMode(_),
            ) = &opened
            {
                drop(drafted.send(Work::Drafted(Box::new(asked.await))));
            }
            let viewer = opened?;
            // A first message begins the session as it opens. Only a script still
            // needs the product set up; the draft already holds its scope.
            if script {
                viewer.call(Begin { choice: None }).await?;
            }
            Ok(viewer)
        };
        let rooting = self.drafts.rooting.clone();
        shell::open_in_background(open, rooting, move |result| {
            let result = result.map(Box::new);
            match tx.send(Work::Started { result }) {
                Err(mpsc::error::SendError(Work::Started { result: Ok(viewer) })) => Some(*viewer),
                _ => None,
            }
        });
        self.dirty = true;
    }
    /// The session owns its first input now. Attach its viewer before any read,
    /// so a failed read cannot return the input to the draft.
    pub(super) fn session_started(&mut self, viewer: Viewer) {
        self.selected = viewer.facts().root.clone();
        // Until observed, show the approval mode the session opened in.
        self.snapshot.views.approvals = viewer.facts().catalog.approvals;
        let opened = Phase::open(ActiveObservation::new(viewer), self.tx.clone());
        let Phase::Draft {
            root: draft,
            approvals,
            creation,
        } = std::mem::replace(&mut self.phase, opened)
        else {
            unreachable!("only a draft creates a session");
        };
        self.views.transfer(&draft, self.selected.clone());
        for status in &mut self.unsaved_status {
            if status.agent == draft {
                status.agent = self.selected.clone();
            }
        }
        self.content_cache = model::ContentCache::default();
        self.render.reset_session();
        if let Stage::Stopping(stop) = self.stage {
            return self.finish_shutdown(stop);
        }
        // Keep showing the draft's empty history until the first observation brings
        // the root's page with it, rather than asking for the same page on redraw.
        let id = super::pages::window_id();
        self.window = Some(model::Window::empty(
            self.selected.clone(),
            self.tab,
            id,
            self.budget,
        ));
        self.content_dirty = true;
        self.resubscribe();
        // A choice made since the opening was sent holds for the session too, from here:
        // after the first turn its first input began.
        if let Some(mode) = approvals
            && self.snapshot.views.approvals != Some(mode)
        {
            self.ask(super::line::Ask::Approvals(mode));
        }
        let interrupted = matches!(creation, Creation::Interrupted(_));
        match creation {
            Creation::For(PendingStart::Input(input)) | Creation::Interrupted(Some(input)) => {
                self.claim_root(Claim::First);
                self.history.push(input.submission.text);
                self.history_browse = None;
                if interrupted {
                    return self.ask(Ask::Interrupt(TakenBack::Start));
                }
            }
            Creation::For(PendingStart::Script { path, .. }) => return self.start_script(path),
            Creation::Interrupted(None) | Creation::Idle => {}
        }
        self.deliver_queue();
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
    /// a script a session is being created for, or one the line has not sent. A session
    /// being created opens to a stopped queue, its first input's turn stopped as soon as
    /// it exists, and a script is dropped.
    pub(super) fn withdraw_start(&mut self) -> TakenBack {
        match &mut self.phase {
            Phase::Draft {
                creation: Creation::Idle,
                ..
            } => return TakenBack::Nothing,
            Phase::Draft { creation, .. } => {
                let (input, dropped) = match creation.end() {
                    Some(PendingStart::Input(input)) => (Some(input), None),
                    Some(PendingStart::Script { path, .. }) => (None, Some(path)),
                    None => (None, None),
                };
                *creation = Creation::Interrupted(input);
                self.queue_stopped = true;
                if let Some(path) = dropped {
                    self.script_dropped(&path);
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
    /// The drafts' catalog as it is now, or why a draft is refused, which this draft
    /// reads.
    pub fn drafted(&mut self, asked: Result<skyhook_display::DraftCatalog, Refusal>) {
        match asked {
            Ok(catalog) => *self.drafts.catalog.borrow_mut() = std::sync::Arc::new(catalog),
            Err(refusal) => return self.notice(crate::tui::format::refusal(&refusal)),
        }
        self.dirty = true;
    }

    pub(super) fn start_failed(&mut self, error: Refusal) {
        self.queue_stopped = true;
        self.notice(crate::tui::format::refusal(&error));
        if let Some(panel) = self.scope.as_mut() {
            panel.reopen();
            self.scope_changed();
        }
        if let Phase::Draft { creation, .. } = &mut self.phase
            && let Some(action) = creation.end()
        {
            self.park_action(action);
        }
        if let Stage::Stopping(stop) = self.stage {
            self.finish_shutdown(stop);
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
            let Some(choice) = self.choice.clone() else {
                return self.toast("No model or delegation is available");
            };
            let mode = self.mode.clone();
            return self.begin_session(PendingStart::Script { path, choice, mode });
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
        self.stop(Stop::Shutdown);
    }
    pub fn quit(&mut self) {
        self.stop(Stop::Quit);
    }
    fn stop(&mut self, stop: Stop) {
        if self.stopping() {
            return;
        }
        self.queue_stopped = true;
        self.stage = Stage::Stopping(stop);
        // A creation task owns a viewer which must arrive before teardown.
        if !self.creating() {
            self.finish_shutdown(stop);
        }
        self.dirty = true;
    }
    /// A session is being created for a draft, whether for its first action still or
    /// for its queue.
    pub(super) fn creating(&self) -> bool {
        matches!(
            self.phase,
            Phase::Draft {
                creation: Creation::For(_) | Creation::Interrupted(_),
                ..
            }
        )
    }
    /// Whether this app has work on the root not accounted for by its observation.
    pub(super) fn owns_root(&self) -> bool {
        matches!(&self.phase, Phase::Open { claim, .. } if !matches!(claim, Claim::Free))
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
    fn finish_shutdown(&mut self, stop: Stop) {
        let viewer = self
            .viewer()
            .filter(|viewer| stop == Stop::Shutdown || crate::stops(viewer, &self.drafts.rooting))
            .cloned();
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
    use super::super::tests::*;
    use super::*;
    use crate::tui::commands::Command;
    use crate::tui::editor::TextField;
    use crate::tui::format;
    use crossterm::event::{KeyCode, KeyModifiers as M};
    use skyhook_display::session::{AgentActivity, SessionEvent, TurnFailure};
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
        let mut app = App::new(None, sessions, workspace, prefs, drafts, tx);
        let catalog = app.catalog();
        let mut modes = catalog.modes.values();
        assert!(!modes.any(|mode| mode.capabilities.contains(&Exec)));
        let mut work = capture_work(&mut app);
        app.submit("first".into());
        app.work(next_lifecycle(&mut work).await);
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
    /// keeping the draft and its queued input on that model until another is chosen.
    #[tokio::test]
    async fn a_draft_refused_a_gone_model_asks_its_catalog_again() {
        let (_root, mut app) = draft_fixture().await;
        let changed = crate::tests::CONFIG.replace("first:", "other:");
        let skyhook = skyhook::product::Skyhook;
        app.sessions = super::tests::sessions_of(&skyhook, &app.workspace, &changed).await;
        let mut rx = capture_work(&mut app);
        app.submit("first".into());
        worked(&mut app, &mut rx, |app| !app.creating()).await;
        assert!(app.viewer().is_none());
        let other: skyhook_display::provider::model::ModelRef = "test/other".parse().unwrap();
        assert!(app.catalog().offered_models().eq([&other]));
        assert_eq!(app.choice.as_ref().unwrap().to_string(), "test/first");
        assert_eq!(Some(&app.queue[0].choice), app.choice.as_ref());
        app.choose_model(other.into());
        app.command(crate::tui::commands::Command::Retry);
        app.work(next_lifecycle(&mut rx).await);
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
                row.choice.to_string(),
                &row.submission.attachments[..],
            )
        })
        .collect()
    }

    /// The first input opens the session as its first message, once, and what is queued
    /// behind it is sent once the session exists, on its own model: a row the session
    /// cannot take waits here, and the draft being written stays.
    #[tokio::test]
    async fn first_submit_creates_once_and_preserves_queue_models_and_draft() {
        let (_root, mut app) = draft_fixture().await;
        let mut rx = capture_work(&mut app);
        app.submit("first input".into());
        assert!(app.creating() && app.viewer().is_none());
        app.choice = Some(
            "test/second"
                .parse::<skyhook_display::provider::model::ModelRef>()
                .unwrap()
                .into(),
        );
        let attachments = vec![png_attachment("queued.png").await];
        app.submit(Submission {
            text: "second input".into(),
            attachments,
        });
        app.editor.set("still composing".into());
        app.editor.insert_paste("unsent attachment".into());
        app.work(next_lifecycle(&mut rx).await);
        assert_eq!(
            std::fs::read_dir(sessions_directory(&app)).unwrap().count(),
            1
        );
        assert_eq!(app.history, ["first input"]);
        let records = journal(app.viewer().unwrap()).await;
        assert_eq!(count(&records, committed(user)), 1);
        // The session has no model `test/second`: the row waits here.
        worked(&mut app, &mut rx, |app| app.queue_stopped).await;
        assert!(!app.creating());
        let image = [png_attachment("queued.png").await];
        let waiting = [("second input", "test/second".to_owned(), &image[..])];
        assert_eq!(queued(&app), waiting);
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
        app.submit("first".into());
        app.choice = Some(
            "test/second"
                .parse::<skyhook_display::provider::model::ModelRef>()
                .unwrap()
                .into(),
        );
        let attachments = vec![png_attachment("second.png").await];
        app.submit(Submission {
            text: "second".into(),
            attachments,
        });
        app.editor.set("new draft".into());
        app.work(next_lifecycle(&mut rx).await);
        assert!(!app.busy() && app.queue_stopped && app.viewer().is_none());
        let image = [png_attachment("second.png").await];
        assert_eq!(
            queued(&app),
            [
                ("first", "test/first".to_owned(), &[][..]),
                ("second", "test/second".to_owned(), &image[..])
            ]
        );
        assert_eq!(app.editor.text(), "new draft");
        std::fs::remove_file(sessions_directory(&app)).unwrap();
        app.command(Command::Resume);
        app.tick();
        assert!(app.creating());
        app.tick();
        assert_eq!(app.queue.len(), 1);
        app.shutdown();
        worked(&mut app, &mut rx, |app| app.stage == Stage::Stopped).await;
        assert!(app.viewer().is_some());
        assert!(!app.sending(), "shutdown must suppress the pending prompt");
    }

    /// Every interrupt holds the queue, even one resumed since the last. Only the
    /// first input opens the session and is stopped there, not returned to the draft.
    #[tokio::test]
    async fn an_interrupt_during_creation_stops_the_first_turn() {
        for resumed in [false, true] {
            let (_root, mut app, _model, _kept) =
                played_draft(crate::tests::CONFIG, None, std::sync::Arc::new(())).await;
            let mut rx = capture_work(&mut app);
            app.submit("first input".into());
            key(&mut app, KeyCode::Esc, M::NONE);
            if resumed {
                app.editor.set("second".into());
                key(&mut app, KeyCode::Enter, M::NONE);
                assert!(!app.queue_stopped);
                key(&mut app, KeyCode::Esc, M::NONE);
            }
            assert!(app.creating());
            app.work(next_lifecycle(&mut rx).await);
            reobserved(&mut app, &mut rx).await;
            observe_until(&mut app, |app| {
                let activity = app.snapshot.activity.get(app.root_agent());
                activity.is_some_and(|activity| {
                    activity.state == AgentActivity::Stopped(TurnFailure::Interrupted)
                })
            })
            .await;
            app.tick();
            assert!(app.queue_stopped);
            let waiting = app.queue.iter().map(|row| row.submission.text.as_str());
            assert!(waiting.eq(resumed.then_some("second")));
            assert_eq!(app.history, ["first input"]);
            shut_down(&app).await;
        }
    }

    /// An opening its first input's message is refused for leaves no session, and the
    /// input waits here, its attachment with it, for `/retry`, with why.
    #[tokio::test]
    async fn a_refused_opening_leaves_no_session_and_keeps_the_input() {
        let (_root, mut app) = draft_fixture().await;
        let mut rx = capture_work(&mut app);
        let attachments = vec![png_attachment("look.png").await];
        app.submit(Submission {
            text: "look".into(),
            attachments,
        });
        // Even a stop in the meantime waits for the opening's verdict.
        app.shutdown();
        worked(&mut app, &mut rx, |app| app.stage == Stage::Stopped).await;
        assert!(!app.creating() && app.viewer().is_none());
        assert!(app.queue_stopped);
        let image = [png_attachment("look.png").await];
        assert_eq!(
            queued(&app),
            [("look", "test/first".to_owned(), &image[..])]
        );
        let sessions = sessions_directory(&app);
        let kept = std::fs::read_dir(&sessions).map_or(0, |kept| kept.count());
        assert_eq!(kept, 0);
        let notices = unsaved(&app, app.root_agent());
        assert!(
            notices
                .iter()
                .any(|notice| notice.ends_with("does not support image inputs")),
            "{notices:?}"
        );
    }

    /// Once a Ctrl+C has taken back what a draft's session is being created for, the
    /// next asks to exit.
    #[tokio::test]
    async fn a_second_ctrl_c_during_creation_exits() {
        let (_root, mut app) = draft_fixture().await;
        let _rx = capture_work(&mut app);
        app.submit("first input".into());
        key(&mut app, KeyCode::Char('c'), M::CONTROL);
        assert!(app.queue_stopped);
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
        app.work(next_lifecycle(&mut rx).await);
        assert!(app.viewer().is_some() && !app.busy());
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
        assert!(!app.queue_stopped);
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
        assert!(app.queue_stopped);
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
        use super::super::tests::{fail_journal, played_fixture};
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
        if let Phase::Open { claim, .. } = &mut app.phase {
            *claim = Claim::Offered(Offer::new("x.js".into()));
        }
        app.script_started(Scripted { job });
        // Redirect new work: once the pending call returns, its sender goes too.
        let _new = capture_work(&mut app);
        bounded(async {
            while let Some(work) = rx.recv().await {
                app.work(work);
            }
        })
        .await;
        assert!(app.owns_root() && app.busy());
        shut_down(&app).await;
    }

    #[tokio::test]
    async fn an_unconfigured_model_keeps_the_input_queued_and_pauses() {
        let (_root, mut app) = draft_fixture().await;
        app.choice = Some(
            "test/removed"
                .parse::<skyhook_display::provider::model::ModelRef>()
                .unwrap()
                .into(),
        );
        app.submit("input".into());
        assert_eq!(
            unsaved(&app, app.root_agent()),
            ["model `test/removed` is not configured; choose another with /model"]
        );
        assert!(app.queue_stopped && !app.creating());
        assert_eq!(app.queue.len(), 1);
    }

    /// The stop requested before the viewer arrives still decides its fate. Quitting
    /// leaves a session on a machine running; an explicit close always stops it.
    #[tokio::test]
    async fn stopping_during_creation_honours_quit_and_shutdown() {
        use crate::tether::Rooting;
        use skyhook_display::{Closure, MachineId, Title};
        for stop in [Stop::Quit, Stop::Shutdown] {
            for attached in [false, true] {
                let (_root, mut app) = draft_fixture().await;
                app.persist_preferences();
                let mut rx = capture_work(&mut app);
                app.submit("first".into());
                // A local viewer stands in for one launched on the machine.
                if attached {
                    std::rc::Rc::get_mut(&mut app.drafts).unwrap().rooting = Rooting::Machine {
                        machine: MachineId(1),
                        name: "bench".parse().unwrap(),
                    };
                }
                match stop {
                    Stop::Quit => app.quit(),
                    Stop::Shutdown => app.shutdown(),
                }
                worked(&mut app, &mut rx, |app| app.stage == Stage::Stopped).await;
                let local = local_preferences(&app.workspace, &app.drafts.product);
                let last = local.load().unwrap().last.unwrap();
                assert_eq!(
                    (&last.choice, &last.mode),
                    (app.choice.as_ref().unwrap(), &app.mode)
                );
                let viewer = app.viewer().unwrap();
                let title = bounded(viewer.call(Title)).await;
                if attached && stop == Stop::Quit {
                    title.unwrap();
                    shut_down(&app).await;
                } else {
                    assert_eq!(title.err(), Some(Refusal::Closed(Closure::Stopped)));
                }
            }
        }
    }

    /// A failed journal stops the session as a crash would: its queued rows go,
    /// its conversation shows why once, and it stays open until it is closed.
    #[tokio::test]
    async fn a_failed_journal_stops_the_session_and_shows_why_in_its_conversation() {
        use super::super::tests::{fail_journal, observe_to_end, observe_until, played_fixture};
        let (_root, mut app, mut model, session) = played_fixture().await;
        let mut rx = capture_work(&mut app);
        app.submit("first".into());
        let _turn = model.turn().await;
        app.submit("queued".into());
        let queued = |app: &App| app.root_rows().iter().any(|row| row.text == "queued");
        observe_until(&mut app, queued).await;
        app.queue_stopped = true;
        app.submit("unsent".into());
        fail_journal(&app, &session).await;
        observe_to_end(&mut app, &mut rx).await;
        assert!(app.snapshot.phase.failure().is_some());
        app.flushed().await;
        while let Ok(work) = rx.try_recv() {
            app.work(work);
        }
        assert!(app.stage != Stage::Stopped, "stopped");
        assert!(app.root_rows().is_empty());
        assert_eq!(app.queue[0].submission.text, "unsent");
        app.rebuild_content();
        let shown = (app.entries().iter())
            .filter(|entry| entry.text().contains("could not write the session journal"));
        assert_eq!(shown.count(), 1);
        app.command(Command::Close);
        worked(&mut app, &mut rx, |app| app.stage == Stage::Stopped).await;
    }

    /// What a failed journal cut short reads as stopped: a job's card on the Jobs tab
    /// where it is already shown, as its own update would show it, a request's row on
    /// the Requests tab, and a child its background work kept alive after it answered
    /// as interrupted, out of the live tree.
    #[tokio::test]
    async fn a_failed_journal_stops_the_calls_it_cut_short() {
        use super::super::tests::{
            answered, ask, call, children, count, fail_journal, observe_to_end, played_fixture,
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
        observe_seen_until(&mut app, |app, seen| {
            matches!(shown(app), Some(format::Timing::Since(_))) && count(seen, answered) == 1
        })
        .await;
        assert!(app.projection.has_active_children());
        let child = children(&seen(&app).await).remove(0);
        let mut rx = capture_work(&mut app);
        fail_journal(&app, &session).await;
        observe_to_end(&mut app, &mut rx).await;
        assert!(app.snapshot.phase.failure().is_some());
        super::super::tests::settled(&mut app).await;
        assert_matches!(shown(&app), Some(format::Timing::Took { .. }));
        app.set_tab(model::Tab::Requests);
        super::super::tests::settled(&mut app).await;
        assert_matches!(shown(&app), Some(format::Timing::Took { .. }));
        let mut agents = app.projection.agents.iter();
        let child = agents.find(|info| info.id == child).unwrap();
        let interrupted = AgentDisplayState::Job(JobState::Interrupted);
        assert_eq!(app.agent_status(child), interrupted);
        assert!(!app.projection.has_active_children());
    }
}
