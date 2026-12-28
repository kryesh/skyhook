use super::lifecycle::PendingStart;
use super::line::Ask;
use super::menus::Item;
use super::{App, TITLE_CHARS};
use crate::text::brief;
use crate::tui::commands::Command;
use crate::tui::composer::{Composer, Submission};
use crate::tui::format::choice_label;
use skyhook_display::agent::{RowId, Seen};
use skyhook_display::config::delegation::ModelChoice;
use skyhook_display::config::mode::ModeName;
use skyhook_display::session::{QueueState, QueuedRow};
use skyhook_display::{EditEnd, Enqueue, Enqueued, Queued, Refusal, Selection};

/// A row of the queue: one waiting here, one on its way to the session, each by the
/// place it was queued at here, or one the session holds or has queued.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum QueuedInputId {
    Unsent(u64),
    Sending(u64),
    Session(RowId),
}

/// One composer submission the session has not been given: delivery is paused, the
/// call carrying it failed on its way, or an edit holds it.
pub struct QueuedInput {
    /// Its place here: rows waiting here are ordered by it, as they were queued.
    pub(super) id: u64,
    pub(super) submission: Submission,
    pub(super) choice: ModelChoice,
    pub(super) mode: ModeName,
    /// What the app had seen of the session when it was written, by which the
    /// session tells a new prompt from one written behind a stop.
    pub(super) seen: Seen,
}

impl QueuedInput {
    fn selection(&self) -> Selection {
        Selection {
            choice: self.choice.clone(),
            mode: self.mode.clone(),
        }
    }

    fn prompt(&self) -> Queued {
        self.selection().prompt(
            self.submission.text.clone(),
            self.submission.attachments.clone(),
        )
    }
}

/// A batch awaiting its answer or the observation of what the answer queued.
/// Until the answer, no session row can be attributed to this send.
pub(super) struct Sending {
    rows: Vec<QueuedInput>,
    seen: Seen,
    queued: Option<Enqueued>,
}

pub(super) enum Edit {
    Idle,
    /// Waiting for the session to start or finish an edit. The draft is still
    /// in the composer, but a second edit must wait for the answer.
    Pending,
    /// Only an open edit holds delivery, independently of a stop.
    Open(Box<Editing>),
}

/// The original stays in its queue. The draft, including undo and attachment
/// reads, stays here until the composer is given back to it.
pub(super) struct Editing {
    target: Target,
    pub(super) draft: Composer,
    pub(super) reads: super::AttachmentReads,
    browsing: Option<super::HistoryBrowse>,
    choice: Option<ModelChoice>,
    mode: ModeName,
    // A viewer can queue a message without either override. Merely showing
    // the current selection in the bottom bar must not introduce one.
    explicit_choice: bool,
    pub(super) explicit_mode: bool,
}

#[derive(PartialEq, Eq)]
enum Target {
    Local(u64),
    Session(RowId),
}

impl App {
    /// Continue uses the draft's selection even when the bottom bar shows an edit.
    pub(super) fn draft_selection(&self) -> Selection {
        let (choice, mode) = match &self.edit {
            Edit::Open(edit) => (&edit.choice, &edit.mode),
            Edit::Idle | Edit::Pending => (&self.choice, &self.mode),
        };
        Selection {
            choice: choice.clone().expect("a session has a root model"),
            mode: mode.clone(),
        }
    }

    pub(super) fn follows_defaults(&self) -> bool {
        matches!(
            self.phase,
            super::Phase::Draft {
                approvals: None,
                ..
            }
        ) && !self.choice_picked
            && !self.mode_picked
            && self.reads.pending == 0
            && self.menu.is_none()
            && self.untouched()
    }

    pub fn redrafted(&mut self) {
        if !self.follows_defaults() {
            return;
        }
        let catalog = self.drafts.catalog();
        let saved = self.prefs.saved.borrow();
        (self.choice, self.mode) = catalog.defaults(saved.last.as_ref());
        self.dirty = true;
    }

    pub fn submit(&mut self, mut submission: Submission) {
        if self.choice.is_none() {
            self.toast("No model or delegation is available");
            return self.replace_draft(submission);
        }
        if !self.editing() && self.needs_mode() {
            return self.replace_draft(submission);
        }
        if !self.take_scope(&mut submission) {
            // Enter checks the scope first; a message from elsewhere waits in the
            // composer while the scope is corrected.
            return self.replace_draft(submission);
        }
        if submission.is_empty() {
            self.tell_held();
            return self.deliver_queue();
        }
        self.send_scope();
        self.follow_latest();
        if self.editing() {
            self.end_edit(EditEnd::Save(submission));
        } else {
            self.advance_draft();
            let queued = self.queued_input(submission);
            self.wait(queued);
        }
        self.deliver_queue();
        self.dirty = true;
    }

    /// An empty submission sends nothing the session holds: where nothing waits here
    /// either, say how to send what it holds.
    fn tell_held(&mut self) {
        let activity = self.snapshot.activity.get(self.root_agent());
        let held = activity.map_or(0, |activity| activity.held_rows().len());
        if held > 0 && self.waiting_here() == 0 {
            self.toast(format!(
                "Held: {held} · /retry uses the current model and mode for all"
            ));
        }
    }

    /// Have `row` wait here, where it was queued: behind every row queued before it,
    /// those a refusal returned among them, and ahead of every one queued since.
    fn wait(&mut self, row: QueuedInput) {
        let at = self.queue.partition_point(|waiting| waiting.id < row.id);
        self.queue.insert(at, row);
    }

    /// The rows the session's root holds or has queued, as its last update reads.
    pub(crate) fn root_rows(&self) -> &[QueuedRow] {
        let activity = self.snapshot.activity.get(self.root_agent());
        activity.map_or(&[], |activity| &activity.queued)
    }

    pub(crate) fn editing(&self) -> bool {
        matches!(self.edit, Edit::Open(_))
    }

    /// Bring a row into the composer once its queue holds it for us.
    pub(super) fn edit_queued(&mut self, id: QueuedInputId) {
        if !matches!(self.edit, Edit::Idle) {
            return self.toast("Finish the current edit first");
        }
        match id {
            QueuedInputId::Session(row) => {
                self.edit = Edit::Pending;
                self.ask(Ask::Edit(row));
            }
            QueuedInputId::Sending(_) => self.toast("This message is still being sent"),
            QueuedInputId::Unsent(id) => {
                if let Some(input) = self.queue.iter().find(|input| input.id == id) {
                    self.open_edit(Target::Local(id), input.prompt());
                }
            }
        }
    }

    fn open_edit(&mut self, target: Target, row: Queued) {
        self.edit = Edit::Open(Box::new(Editing {
            target,
            draft: std::mem::take(&mut self.editor),
            reads: std::mem::take(&mut self.reads),
            browsing: self.history_browse.take(),
            choice: self.choice.clone(),
            mode: self.mode.clone(),
            explicit_choice: row.choice.is_some(),
            explicit_mode: row.mode.is_some(),
        }));
        if let Some(choice) = row.choice {
            self.choice = Some(choice);
        }
        if let Some(mode) = row.mode {
            self.mode = mode;
        }
        self.editor.set_submission(Submission {
            text: row.text,
            attachments: row.attachments,
        });
    }

    pub(super) fn discard_edit(&mut self) {
        self.end_edit(EditEnd::Cancel);
    }

    pub(super) fn end_edit(&mut self, end: EditEnd<Submission>) {
        let edit = match std::mem::replace(&mut self.edit, Edit::Idle) {
            Edit::Open(edit) => edit,
            state => {
                self.edit = state;
                return;
            }
        };
        let choice = std::mem::replace(&mut self.choice, edit.choice);
        let mode = std::mem::replace(&mut self.mode, edit.mode);
        self.editor = edit.draft;
        self.reads = edit.reads;
        self.history_browse = edit.browsing;
        match edit.target {
            Target::Local(id) => match end {
                EditEnd::Save(submission) => {
                    if let Some(row) = self.queue.iter_mut().find(|row| row.id == id) {
                        row.submission = submission;
                        row.choice = choice.expect("a local row has a model");
                        row.mode = mode;
                    }
                }
                EditEnd::Cancel => {}
                EditEnd::Remove => self.remove_queued(QueuedInputId::Unsent(id)),
            },
            Target::Session(row) => {
                let end = match end {
                    EditEnd::Save(submission) => EditEnd::Save(Queued {
                        text: submission.text,
                        attachments: submission.attachments,
                        choice: choice.filter(|_| edit.explicit_choice),
                        mode: edit.explicit_mode.then_some(mode),
                    }),
                    EditEnd::Cancel => EditEnd::Cancel,
                    EditEnd::Remove => EditEnd::Remove,
                };
                self.edit = Edit::Pending;
                self.ask(Ask::FinishEdit { row, end });
            }
        }
    }

    pub(super) fn queue_edit(&mut self, row: RowId, result: Result<Queued, Refusal>) {
        self.edit = Edit::Idle;
        match result {
            Ok(input) => self.open_edit(Target::Session(row), input),
            Err(refusal) => self.toast(crate::tui::format::refusal(&refusal)),
        }
    }

    pub(super) fn edit_finished(&mut self, row: RowId, failed: Option<(Refusal, EditEnd)>) {
        self.edit = Edit::Idle;
        if let Some((refusal, end)) = failed {
            if let EditEnd::Save(message) = end {
                if self.snapshot.phase.failure().is_some()
                    || matches!(
                        refusal,
                        Refusal::Closed(_)
                            | Refusal::Disconnected
                            | Refusal::NoViewer
                            | Refusal::JournalFailed(_)
                            | Refusal::NoEdit
                    )
                {
                    // The edit can no longer be saved on this viewer. Preserve
                    // the replacement separately from the restored draft.
                    let mut input = self.queued_input(Submission {
                        text: message.text,
                        attachments: message.attachments,
                    });
                    input.choice = message.choice.unwrap_or(input.choice);
                    input.mode = message.mode.unwrap_or(input.mode);
                    self.wait(input);
                    self.queue_stopped = true;
                } else {
                    // A correctable refusal leaves the original held.
                    self.open_edit(Target::Session(row), message);
                }
            }
            self.toast(crate::tui::format::refusal(&refusal));
        }
    }

    /// Send the rows waiting here, on the bottom bar's model and mode, as `/retry`
    /// does; whether any.
    pub(super) fn resume_stopped_queue(&mut self) -> bool {
        if !self.queue_stopped || self.editing() {
            return false;
        }
        self.queue_stopped = false;
        let resumed = !self.queue.is_empty();
        for input in &mut self.queue {
            input
                .choice
                .clone_from(self.choice.as_ref().expect("a queued row has a model"));
            input.mode.clone_from(&self.mode);
        }
        self.deliver_queue();
        resumed
    }

    /// Give the session the rows waiting here, as one batch, shown on their way until
    /// they are its rows.
    pub(super) fn deliver_queue(&mut self) {
        self.retire_sent();
        // A session its failed journal stopped takes nothing more.
        if self.snapshot.phase.failure().is_some() {
            return;
        }
        if self.creating() || self.stopping() || self.queue_stopped || self.editing() {
            return;
        }
        if self.viewer().is_none() {
            // The head opens the session as its first message; the rest go once it exists.
            if let Some(input) = self.queue.pop_front() {
                self.begin_session(PendingStart::Input(Box::new(input)));
            }
            return;
        }
        // An edit always pauses delivery, so every row here is waiting.
        let rows = Vec::from(std::mem::take(&mut self.queue));
        if rows.is_empty() {
            return;
        }
        // The batch is as new as its newest row.
        let mut prompts = Vec::with_capacity(rows.len());
        let mut seen = Seen::Held;
        for input in &rows {
            seen = match (seen, input.seen) {
                (Seen::At(seen), Seen::At(row)) => Seen::At(seen.max(row)),
                (Seen::Held, other) | (other, Seen::Held) => other,
            };
            prompts.push(input.prompt());
        }
        self.sending.push_back(Sending {
            rows,
            seen,
            queued: None,
        });
        self.ask(Ask::Send(Enqueue { prompts, seen }));
    }

    /// The line answers in order: acknowledged batches precede all unanswered ones.
    fn next_answer(&self) -> usize {
        self.sending.partition_point(|batch| batch.queued.is_some())
    }

    /// Answers and observations race. The line only sends the next batch after
    /// the previous answer, so seeing a later batch covers every earlier one.
    fn retire_sent(&mut self) {
        while let Some(queued) = self.sending.front().and_then(|batch| batch.queued.as_ref()) {
            let named = |row: &QueuedRow| queued.rows.contains(&row.id);
            if self.snapshot.revision < queued.revision && !self.root_rows().iter().any(named) {
                break;
            }
            self.sending.pop_front();
        }
    }

    pub(super) fn sending(&self) -> bool {
        !self.sending.is_empty()
    }

    /// Recall a batch once the session takes it.
    pub(super) fn queue_sent(&mut self, queued: Enqueued) {
        let Some(batch) = self.sending.get_mut(self.next_answer()) else {
            return;
        };
        batch.queued = Some(queued);
        self.history
            .extend(batch.rows.iter().map(|row| row.submission.text.clone()));
        self.history_browse = None;
        self.retire_sent();
    }

    /// A refusal gives the whole batch back to the local queue, in order with
    /// any other returns, never to the draft or an edit underway.
    pub(super) fn queue_refused(&mut self, refusal: &Refusal) {
        let Some(Sending { rows, seen, .. }) = self.sending.remove(self.next_answer()) else {
            return;
        };
        let error = crate::tui::format::refusal(refusal);
        let lost = self.viewer().is_some_and(|viewer| !viewer.connected());
        let unknown = matches!(
            refusal,
            Refusal::UnknownModel(_) | Refusal::UnknownDelegation(_)
        );
        for mut row in rows {
            row.seen = seen;
            self.wait(row);
        }
        self.queue_stopped = true;
        if lost || unknown {
            self.notice(format!(
                "Queued message was not submitted: {error}. /retry sends all held messages with the current model and mode."
            ));
            if unknown {
                self.command(Command::Model);
            }
        } else {
            self.local_notice(format!("Message was not sent: {error}"));
        }
    }

    /// Send what follows on `choice`. A session whose root's model the
    /// configuration no longer has activates on it first, then sends the queue
    /// that model stopped.
    pub(super) fn choose_model(&mut self, choice: ModelChoice) {
        let catalog = self.catalog();
        let root = self.projection.outline(self.root_agent());
        let gone = root.is_some_and(|root| {
            catalog.model(&root.model).is_none() || !catalog.offers(&root.choice())
        });
        self.choice = Some(choice.clone());
        if let Edit::Open(edit) = &mut self.edit {
            edit.explicit_choice = true;
            return;
        }
        self.choice_picked = true;
        if gone || self.snapshot.requests.retrying(self.root_agent()) {
            let activating = self.tasks.clone();
            self.ask(Ask::Activate {
                choice,
                activating,
                resume_queue: gone,
            });
        }
    }
    /// The place behind every row queued so far.
    fn next_id(&mut self) -> u64 {
        self.next_queued_id += 1;
        self.next_queued_id
    }

    pub(super) fn queued_input(&mut self, submission: Submission) -> QueuedInput {
        QueuedInput {
            id: self.next_id(),
            submission,
            choice: self.choice.clone().expect("only queue with a model"),
            mode: self.mode.clone(),
            seen: Seen::At(self.snapshot.revision),
        }
    }

    /// The queue as the menu lists it: what the session has and is not taking, in
    /// its order, what is on its way to it, then what waits here.
    pub(super) fn queue_items(&self) -> Vec<Item<QueuedInputId>> {
        let catalog = self.catalog();
        let label = |choice: &ModelChoice| choice_label(&catalog, choice);
        let held = (self.root_rows().iter())
            .filter(|row| row.state != QueueState::Claimed)
            .map(|row| {
                let model = match row.state {
                    QueueState::Editing => "editing".into(),
                    _ => row.choice.as_ref().map(label).unwrap_or_default(),
                };
                let id = QueuedInputId::Session(row.id);
                Item::new(id, brief(&row.text, TITLE_CHARS), model)
            });
        let sending = self.sending.iter().flat_map(|sending| &sending.rows);
        let sending = sending.map(|queued| {
            let text = brief(&queued.submission.text, TITLE_CHARS);
            Item::new(QueuedInputId::Sending(queued.id), text, "sending")
        });
        let unsent = self.waiting_inputs().map(|queued| {
            let text = brief(&queued.submission.text, TITLE_CHARS);
            Item::new(
                QueuedInputId::Unsent(queued.id),
                text,
                label(&queued.choice),
            )
        });
        held.chain(sending).chain(unsent).collect()
    }

    /// The follow-ups the root has to take: the session's rows no boundary is
    /// taking, and those on their way to it.
    pub(crate) fn follow_ups(&self) -> usize {
        let held = self
            .root_rows()
            .iter()
            .filter(|row| row.state != QueueState::Claimed)
            .count();
        held + self
            .sending
            .iter()
            .map(|sending| sending.rows.len())
            .sum::<usize>()
    }

    /// The rows waiting here, but for one being edited.
    fn waiting_inputs(&self) -> impl Iterator<Item = &QueuedInput> {
        self.queue.iter().filter(
            |row| !matches!(&self.edit, Edit::Open(edit) if edit.target == Target::Local(row.id)),
        )
    }

    pub(crate) fn waiting_here(&self) -> usize {
        self.waiting_inputs().count()
    }

    /// Take row `id` out of the queue: one the session has is asked back.
    pub(super) fn remove_queued(&mut self, id: QueuedInputId) {
        match id {
            QueuedInputId::Session(row) => self.ask(Ask::Withdraw(row)),
            QueuedInputId::Sending(_) => return self.toast("This message is still being sent"),
            QueuedInputId::Unsent(id) => self.queue.retain(|input| input.id != id),
        }
        self.release_scope();
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::*;
    use super::*;
    use crate::tests::CONFIG;
    use crate::tui::app::Work;
    use crate::tui::app::menus::MenuKind;
    use crate::tui::editor::TextField;
    use ratatui::layout::Rect;
    use skyhook_display::Attendance::Attended;
    use skyhook_display::session::Message;
    use skyhook_display::session::SessionEvent;
    use std::sync::Arc;
    use tokio::sync::mpsc;

    type Requests = mpsc::UnboundedReceiver<Ask>;

    /// A busy fixture whose queue the test answers for in place of its session.
    async fn queue_fixture() -> (tempfile::TempDir, App, Requests) {
        let (root, mut app) = fixture().await;
        let requests = busy(&mut app);
        (root, app, requests)
    }

    /// Make `app` busy, what it asks of its queue received by the test in place of
    /// its session.
    fn busy(app: &mut App) -> Requests {
        let (tx, rx) = mpsc::unbounded_channel();
        let super::super::Phase::Open { line, .. } = &mut app.phase else {
            panic!("an open session");
        };
        *line = tx;
        app.claim_root(super::super::lifecycle::Claim::Asked);
        rx
    }

    /// The batches `app` sent its session so far, with the revision each was sent
    /// having folded.
    fn batches(requests: &mut Requests) -> Vec<(Vec<Queued>, Seen)> {
        let mut batches = Vec::new();
        while let Ok(request) = requests.try_recv() {
            if let Ask::Send(Enqueue { prompts, seen }) = request {
                batches.push((prompts, seen));
            }
        }
        batches
    }

    /// The one batch `app` was sent.
    fn sent(requests: &mut Requests) -> Vec<Queued> {
        let mut batches = batches(requests);
        assert_eq!(batches.len(), 1);
        batches.remove(0).0
    }

    fn accepted(id: u64, revision: u64) -> Work {
        Work::QueueSent(Enqueued {
            rows: vec![RowId(id)],
            revision,
        })
    }

    /// Fold observed updates and apply work, as the host does, until `done` holds.
    async fn driven(
        app: &mut App,
        work: &mut mpsc::UnboundedReceiver<Work>,
        done: impl Fn(&App) -> bool,
    ) {
        bounded(async {
            while !done(app) {
                tokio::select! {
                    update = app.recv_observation() => {
                        let records = app.observe(update.expect("observation open"));
                        app.observed(records);
                    }
                    applied = work.recv() => app.work(applied.expect("work channel open")),
                }
            }
        })
        .await;
    }

    /// Every notice so far: journaled with a session, otherwise sent back as work.
    async fn notices(app: &App, rx: &mut mpsc::UnboundedReceiver<Work>) -> Vec<String> {
        app.flushed().await;
        let mut notices = Vec::new();
        if let Some(viewer) = app.viewer() {
            let records = journal(viewer).await;
            notices.extend(records.iter().filter_map(|record| match &record.event {
                SessionEvent::Status { message } => Some(message.clone()),
                _ => None,
            }));
        }
        while let Ok(work) = rx.try_recv() {
            if let Work::Unsaved { message, .. } = work {
                notices.push(message);
            }
        }
        notices
    }

    async fn image_row() -> Submission {
        // The fixture's model does not support images: a claimed row that fails.
        Submission {
            text: "image".into(),
            attachments: vec![png_attachment("image.png").await],
        }
    }

    fn texts(batch: &[Queued]) -> Vec<&str> {
        batch.iter().map(|row| row.text.as_str()).collect()
    }

    /// Whether a stop holds `rows` rows for the session's root.
    fn holds(app: &App, rows: usize) -> bool {
        app.root_held() && app.root_rows().len() == rows
    }

    /// The row of `app`'s queue that says `text`, the session's or one waiting here.
    fn row(app: &App, text: &str) -> QueuedInputId {
        let mut held = app.root_rows().iter();
        let held = held.find(|row| row.text == text);
        let unsent = || app.queue.iter().find(|row| row.submission.text == text);
        let held = held.map(|row| QueuedInputId::Session(row.id));
        held.or_else(|| unsent().map(|row| QueuedInputId::Unsent(row.id)))
            .unwrap()
    }

    /// What the rows waiting here say, in their order.
    fn waiting(app: &App) -> Vec<&str> {
        let rows = app.queue.iter();
        rows.map(|row| row.submission.text.as_str()).collect()
    }

    /// Whether the composer edits the row that said `text`.
    fn editing(app: &App, text: &str) -> bool {
        app.editing() && app.editor.text() == text
    }

    /// Submitting follows the latest activity, even from a view pinned by a text click.
    #[tokio::test]
    async fn submission_follows_latest_from_a_pinned_view() {
        use skyhook_display::provider::protocol::AssistantItem;
        let (_root, mut app, mut model, _session) = played_fixture().await;
        let text = "ordinary prose\n".repeat(100);
        let answer = vec![AssistantItem::text("pin", 0, &text)];
        exchange(&mut app, &mut model, "question", answer).await;
        let _requests = busy(&mut app);
        app.refresh();
        let screen = draw(&mut app);
        let (x, y) = (screen.lines().enumerate())
            .find_map(|(y, line)| Some((line[..line.find("ordinary")?].chars().count(), y)))
            .unwrap();
        click(&mut app, Rect::new(x as u16, y as u16, 1, 1));
        assert!(app.view().top.is_some() && app.selection.is_some());
        app.submit("next".into());
        assert!(app.view().top.is_none() && app.selection.is_none());
    }

    /// Another viewer's row doesn't identify either send. Only the batch's own
    /// answer and the observation of its rows or revision retire it.
    #[tokio::test]
    async fn busy_submissions_are_shown_sending_until_the_session_shows_them() {
        use crossterm::event::{KeyCode, KeyModifiers as M};
        use skyhook_display::session::{AgentActivity, ObservedActivity};
        let (_root, mut app, mut requests) = queue_fixture().await;
        let revision = app.snapshot.revision;
        let image = image_row().await;
        app.submit(image.clone());
        app.snapshot.revision += 1;
        app.submit("second".into());
        let [(first, seen), (second, later)]: [_; 2] = batches(&mut requests).try_into().unwrap();
        assert_eq!((seen, later), (Seen::At(revision), Seen::At(revision + 1)));
        assert_eq!(texts(&first), ["image"]);
        assert_eq!(first[0].attachments, image.attachments);
        assert_eq!(first[0].choice, app.choice);
        assert_eq!(texts(&second), ["second"]);

        let root = app.root_agent().clone();
        let row = |id, text: &str| QueuedRow {
            id: RowId(id),
            text: text.into(),
            attachments: 0,
            choice: None,
            mode: None,
            state: QueueState::Waiting,
        };
        let activity = ObservedActivity {
            state: AgentActivity::Working,
            since: 0,
            queued: vec![row(1, "other")],
            held: false,
        };
        app.snapshot.activity.insert(root.clone(), activity);
        app.observed(false);
        assert!(draw(&mut app).contains("3 prompt(s) queued · /queue"));

        // The menu cursor can pass both sends to reach a row waiting here.
        app.queue_stopped = true;
        app.submit("third".into());
        app.command(Command::Queue);
        for _ in 0..3 {
            key(&mut app, KeyCode::Down, M::NONE);
        }
        app.refresh_menu();
        assert_eq!(app.menu.as_ref().unwrap().selected(), 3);

        let shown = revision + 3;
        app.work(accepted(2, shown));
        assert_eq!(app.history, ["image"]);
        app.work(accepted(3, shown + 1));
        assert_eq!(app.history, ["image", "second"]);
        assert_eq!(app.follow_ups(), 3);
        app.snapshot.revision += 1;
        let activity = app.snapshot.activity.get_mut(&root).unwrap();
        activity.queued.push(row(2, "image"));
        app.observed(false);
        assert_eq!(app.follow_ups(), 3);
        app.snapshot.revision = shown + 1;
        app.observed(false);
        assert_eq!(app.follow_ups(), 2);
        assert_eq!(waiting(&app), ["third"]);
    }

    #[tokio::test]
    async fn a_refused_batch_stays_pending_for_retry_and_its_failed_turn_reports_it_once() {
        let (_root, mut app) = fixture().await;
        let mut rx = capture_work(&mut app);
        app.submit(image_row().await);
        app.submit("second".into());
        app.submit("third".into());
        // The held rows and the answers can arrive in either order.
        driven(&mut app, &mut rx, |app| holds(app, 3) && !app.sending()).await;
        assert_eq!(shown(&app, "does not support image inputs").await, 1);
        assert!(app.queue.is_empty());
        let screen = draw(&mut app);
        assert!(
            screen.contains("3 prompt(s) queued · held · /retry"),
            "{screen}"
        );
        // Enter on an empty composer sends none of them, and says how to.
        use crossterm::event::{KeyCode, KeyModifiers as M};
        key(&mut app, KeyCode::Enter, M::NONE);
        let told = app.toast.as_ref().map(|(told, _)| told.as_str());
        assert!(
            told.is_some_and(|hint| hint.contains("/retry") && hint.contains("model and mode"))
        );
        assert!(holds(&app, 3) && !app.busy());
        shut_down(&app).await;
    }

    /// Batches held for `/retry` wait here in the order their rows were submitted, ahead
    /// of what was queued since, wherever a retry sent between the refusals put them.
    #[tokio::test]
    async fn refused_batches_wait_in_the_order_they_were_submitted() {
        let (_root, mut app, mut requests) = queue_fixture().await;
        let refuse = |app: &mut App| {
            let refusal = Refusal::UnknownModel("test/first".parse().unwrap());
            app.work(Work::QueueRefused { refusal });
        };
        for text in ["first", "second", "third"] {
            app.submit(text.into());
        }
        assert_eq!(batches(&mut requests).len(), 3);
        refuse(&mut app);
        app.submit("fourth".into());
        assert_eq!(waiting(&app), ["first", "fourth"]);
        refuse(&mut app);
        assert_eq!(waiting(&app), ["first", "second", "fourth"]);
        // The third batch is still on its way when the rest is sent again.
        app.command(Command::Resume);
        assert_eq!(texts(&sent(&mut requests)), ["first", "second", "fourth"]);
        app.queue_stopped = true;
        app.submit("fifth".into());
        refuse(&mut app);
        assert_eq!(waiting(&app), ["third", "fifth"]);
        refuse(&mut app);
        let all = ["first", "second", "third", "fourth", "fifth"];
        assert_eq!(waiting(&app), all);
        app.command(Command::Resume);
        assert_eq!(texts(&sent(&mut requests)), all);
    }

    /// The refused rows and what was written since remain separate, including
    /// the attachments and the choices each message carries. `/resume` resends those
    /// choices; `/retry` replaces both on every row.
    #[tokio::test]
    async fn refused_batches_stay_separate_from_the_draft() {
        let (_root, mut app, mut requests) = queue_fixture().await;
        let first = app.choice.clone();
        let first_mode = app.mode.clone();
        app.submit(image_row().await);
        app.submit("second".into());
        app.choice = Some(
            "test/seeing"
                .parse::<skyhook_display::provider::model::ModelRef>()
                .unwrap()
                .into(),
        );
        app.mode = "other".parse().unwrap();
        app.submit("third".into());
        app.editor.set("draft".into());
        app.editor.attach(png_attachment("draft.png").await);
        assert_eq!(batches(&mut requests).len(), 3);
        let refusal = Refusal::UnknownMode(app.mode.clone());
        app.work(Work::QueueRefused { refusal });
        let shown = app.snapshot.revision + 1;
        app.work(accepted(1, shown));
        let refusal = Refusal::UnknownModel("test/first".parse().unwrap());
        app.work(Work::QueueRefused { refusal });
        assert_eq!(app.history, ["second"]);
        assert_eq!(waiting(&app), ["image", "third"]);
        assert!(app.queue_stopped);
        app.command(Command::Resume);
        let resumed = sent(&mut requests);
        assert_eq!(texts(&resumed), ["image", "third"]);
        assert_eq!(resumed[0].choice, first);
        assert_eq!(resumed[0].mode, Some(first_mode));
        assert_eq!(resumed[0].attachments, image_row().await.attachments);
        assert_eq!(resumed[1].choice, app.choice);
        assert_eq!(resumed[1].mode, Some(app.mode.clone()));

        let refusal = Refusal::UnknownMode(app.mode.clone());
        app.work(Work::QueueRefused { refusal });
        app.choice = Some(ModelChoice::Model("test/third".parse().unwrap()));
        app.mode = "review".parse().unwrap();
        app.command(Command::Retry);
        let retried = sent(&mut requests);
        assert_eq!(texts(&retried), ["image", "third"]);
        for (before, after) in resumed.iter().zip(&retried) {
            assert_eq!(after.choice, app.choice);
            assert_eq!(after.mode.as_ref(), Some(&app.mode));
            assert_eq!(after.attachments, before.attachments);
        }
        assert_eq!(app.editor.text(), "draft");
        assert_eq!(
            app.editor.attachments(),
            [png_attachment("draft.png").await.into()]
        );
    }

    #[tokio::test]
    async fn a_failed_journal_keeps_refused_and_unsent_rows_even_during_an_edit() {
        use skyhook_display::session::SessionPhase;
        let (_root, mut app, mut requests) = queue_fixture().await;
        app.submit("first".into());
        app.submit("second".into());
        assert_eq!(batches(&mut requests).len(), 2);
        app.queue_stopped = true;
        app.submit(image_row().await);
        app.editor.set("draft".into());
        app.edit_queued(row(&app, "image"));
        let failure = skyhook_display::session::JournalFailure::from(REJECTED.to_owned());
        app.snapshot.phase = SessionPhase::Failed(failure.clone());
        for _ in 0..2 {
            let refusal = Refusal::JournalFailed(failure.clone());
            app.work(Work::QueueRefused { refusal });
            app.deliver_queue();
            assert!(editing(&app, "image"));
        }
        app.discard_edit();
        app.command(Command::Resume);
        app.submit("later".into());
        assert_eq!(waiting(&app), ["first", "second", "image", "later"]);
        assert_eq!(app.queue[2].submission, image_row().await);
        assert_eq!(app.editor.text(), "draft");
        assert!(batches(&mut requests).is_empty());
        assert!(app.history.is_empty());
    }

    #[tokio::test]
    async fn a_journal_failure_during_a_shared_edit_keeps_both_messages() {
        let (_root, mut app, _model, session) = played_fixture().await;
        let mut work = capture_work(&mut app);
        app.submit(image_row().await);
        driven(&mut app, &mut work, |app| holds(app, 1) && !app.sending()).await;
        app.editor.set("draft".into());
        app.editor.attach(png_attachment("draft.png").await);
        app.edit_queued(row(&app, "image"));
        driven(&mut app, &mut work, |app| editing(app, "image")).await;
        fail_journal(&app, &session).await;
        observe_to_end(&mut app, &mut work).await;
        let mut replacement = app.editor.take();
        assert!(!app.settled());
        replacement.text = "replacement".into();
        app.submit(replacement.clone());
        assert_eq!(app.editor.text(), "draft");
        let draft = app.editor.take();
        assert_eq!(draft.attachments, [png_attachment("draft.png").await]);
        assert!(!app.settled());
        while matches!(app.edit, Edit::Pending) {
            app.work(recv(&mut work).await);
        }
        assert!(matches!(app.edit, Edit::Idle));
        assert!(app.queue_stopped);
        assert_eq!(app.queue[0].submission, replacement);
        assert!(!app.settled());
    }

    /// Editing a row holds the queue: `/retry` leaves it paused and nothing is
    /// sent. Saving preserves its place, an empty Enter removes it, and what stopped
    /// the queue holds it still.
    #[tokio::test]
    async fn an_edit_holds_its_place_in_the_local_queue() {
        use crossterm::event::{KeyCode, KeyModifiers as M};
        let (_root, mut app, mut requests) = queue_fixture().await;
        app.queue_stopped = true;
        for text in ["before", "edited", "behind", "last"] {
            app.submit(text.into());
        }
        // Submit `text` in place of what the composer holds of the row being edited.
        let resubmit = |app: &mut App, text: &str| {
            app.editor.take();
            app.submit(text.into());
        };
        app.edit_queued(row(&app, "edited"));
        app.command(Command::Retry);
        app.tick();
        assert!(editing(&app, "edited"));
        for removed in ["behind", "before"] {
            app.remove_queued(row(&app, removed));
        }
        resubmit(&mut app, "edited again");
        assert_eq!(waiting(&app), ["edited again", "last"]);
        app.edit_queued(row(&app, "last"));
        app.editor.take();
        key(&mut app, KeyCode::Enter, M::NONE);
        assert_eq!(waiting(&app), ["edited again"]);
        app.edit_queued(row(&app, "edited again"));
        resubmit(&mut app, "final");
        assert_eq!(waiting(&app), ["final"]);
        assert!(app.queue_stopped);
        assert!(batches(&mut requests).is_empty());
        app.command(Command::Resume);
        let resumed = sent(&mut requests);
        assert_eq!((resumed.len(), resumed[0].text.as_str()), (1, "final"));
        assert!(!app.queue_stopped);
    }

    #[tokio::test]
    async fn a_claimed_row_leaves_the_draft_alone_and_a_refused_edit_is_recoverable() {
        let (_root, mut app, mut requests) = queue_fixture().await;
        let row = RowId(1);
        let ask = |app: &mut App, requests: &mut Requests| {
            app.edit_queued(QueuedInputId::Session(row));
            assert!(matches!(requests.try_recv(), Ok(Ask::Edit(id)) if id == row));
        };
        app.editor.set("draft".into());
        let choice = app.choice.clone();
        let mode = app.mode.clone();
        ask(&mut app, &mut requests);
        app.work(Work::QueueEdit {
            row,
            result: Err(Refusal::RowTaken),
        });
        assert_eq!(app.editor.text(), "draft");
        assert!(app.toast.is_some());
        ask(&mut app, &mut requests);
        // `/resume` discards an open edit, not one still waiting for the session.
        // A second edit must not get ahead of the save below.
        app.command(Command::Resume);
        app.edit_queued(QueuedInputId::Session(RowId(2)));
        let message = Queued {
            text: "editable".into(),
            attachments: image_row().await.attachments,
            choice: Some(
                "test/seeing"
                    .parse::<skyhook_display::provider::model::ModelRef>()
                    .unwrap()
                    .into(),
            ),
            mode: Some("other".parse().unwrap()),
        };
        app.work(Work::QueueEdit {
            row,
            result: Ok(message.clone()),
        });
        assert_eq!(app.choice, message.choice);
        assert_eq!(app.mode, message.mode.clone().unwrap());
        // Continue can restart an interrupted root without the row being edited.
        use skyhook_display::session::{AgentActivity, ObservedActivity, TurnFailure};
        app.snapshot.activity.insert(
            app.root_agent().clone(),
            ObservedActivity {
                state: AgentActivity::Stopped(TurnFailure::Interrupted),
                since: 0,
                queued: Vec::new(),
                held: false,
            },
        );
        app.command(Command::Retry);
        let Ok(Ask::Continue { request, .. }) = requests.try_recv() else {
            panic!("continue")
        };
        assert_eq!(
            (&request.choice, &request.mode),
            (choice.as_ref().unwrap(), &mode)
        );
        let mut submitted = app.editor.take();
        submitted.text = "edited".into();
        app.submit(submitted);
        let Ok(Ask::FinishEdit {
            row: id,
            end: EditEnd::Save(saved),
        }) = requests.try_recv()
        else {
            panic!("save")
        };
        assert_eq!(id, row);
        assert_eq!(saved.attachments, message.attachments);
        assert_eq!(saved.choice, message.choice);
        assert_eq!(saved.mode, message.mode);
        assert_eq!(app.editor.text(), "draft");
        assert_eq!((&app.choice, &app.mode), (&choice, &mode));
        app.editor.set("more draft".into());
        let refusal = Refusal::UnknownMode(app.mode.clone());
        app.work(Work::EditFinished {
            row,
            failed: Some((refusal, EditEnd::Save(saved))),
        });
        assert!(editing(&app, "edited"));
        app.discard_edit();
        assert_eq!(app.editor.text(), "more draft");
        assert!(app.queue.is_empty());
    }

    const REJECTED: &str = "fixture credentials rejected";

    /// A terminal failure, unlike a refused connection, which retries.
    fn rejected() -> skyhook_display::provider::ProviderError {
        skyhook_display::provider::ProviderErrorKind::Authentication.error(REJECTED)
    }

    /// How many entries of the root's conversation show `text`, once every
    /// notice sent so far is journaled.
    async fn shown(app: &App, text: &str) -> usize {
        app.flushed().await;
        let read = read(app, app.root_agent()).await;
        let entries = read.entries(&app.outputs, false);
        entries
            .iter()
            .filter(|entry| entry.text().contains(text))
            .count()
    }

    async fn continued(app: &mut App, rx: &mut mpsc::UnboundedReceiver<Work>) -> Work {
        bounded(async {
            loop {
                match recv(rx).await {
                    work @ Work::Continued { .. } => break work,
                    work => app.work(work),
                }
            }
        })
        .await
    }

    fn agent_failed(event: &SessionEvent) -> bool {
        matches!(event, SessionEvent::AgentFailed { .. })
    }

    /// A failed root turn, whether a submission or /retry started it, is shown once
    /// in the conversation: its request's card. A /retry answers once its turn is
    /// taken, the app working until that turn ends; one refused before its turn
    /// starts reports its own error.
    #[tokio::test]
    async fn a_failed_root_turn_is_shown_once() {
        let (_root, mut app, mut model, session) = played_fixture().await;
        let mut rx = capture_work(&mut app);
        let root = app.root_agent().clone();
        app.choice = Some(
            "test/seeing"
                .parse::<skyhook_display::provider::model::ModelRef>()
                .unwrap()
                .into(),
        );
        app.submit(Submission {
            text: "first".into(),
            attachments: vec![png_attachment("first.png").await],
        });
        model.turn().await.fail(rejected());
        let held = |app: &App| stopped(&app.snapshot, &root) && app.queue.is_empty();
        driven(&mut app, &mut rx, held).await;
        assert_eq!(shown(&app, REJECTED).await, 1);

        app.command(Command::Retry);
        let work = continued(&mut app, &mut rx).await;
        assert!(matches!(
            work,
            Work::Continued {
                result: Ok(Some(_)),
                ..
            }
        ));
        app.work(work);
        // Released by the answer, the app works on until it has seen the turn run.
        assert!(!app.owns_root() && app.snapshot.revision < app.activity_revision);
        model.turn().await.fail(rejected());
        observe_seen_until(&mut app, |app, seen| {
            count(seen, agent_failed) == 2 && stopped(&app.snapshot, &root)
        })
        .await;
        assert_eq!(shown(&app, REJECTED).await, 2);

        // Swapping to a model without image support refuses the continue.
        app.choice = Some(
            "test/first"
                .parse::<skyhook_display::provider::model::ModelRef>()
                .unwrap()
                .into(),
        );
        app.command(Command::Retry);
        let work = continued(&mut app, &mut rx).await;
        let Work::Continued {
            result: Err(error), ..
        } = &work
        else {
            panic!("the swap is refused");
        };
        assert!(error.to_string().contains("does not support image inputs"));
        app.work(work);
        assert_eq!(shown(&app, "does not support image inputs").await, 1);
        assert_eq!(shown(&app, REJECTED).await, 2);
        session.shutdown().await.unwrap();
    }

    /// Reopening a session whose last root turn failed shows that failure
    /// once, and takes new input.
    #[tokio::test]
    async fn a_reopened_failed_session_takes_new_input() {
        let (_root, mut app, mut model, session) = played_fixture().await;
        let _rx = capture_work(&mut app);
        let root = app.root_agent().clone();
        app.submit("first".into());
        model.turn().await.fail(rejected());
        observe_until(&mut app, |app| stopped(&app.snapshot, &root)).await;
        shut_down(&app).await;
        let reopened = app.resume(session.id()).await;
        let prepared = prepared(reopened).await;
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut app = app.sibling(Some(prepared), app.sessions.clone(), tx);
        app.submit("second".into());
        let user = |event: &SessionEvent| {
            matches!(
                event,
                SessionEvent::MessageCommitted {
                    message: Message::User(_)
                }
            )
        };
        // Only the second is committed after the reopening.
        observe_seen_until(&mut app, |_, seen| count(seen, user) == 1).await;
        assert!(app.queue.is_empty());
        assert_eq!(shown(&app, REJECTED).await, 1);
        shut_down(&app).await;
    }

    #[tokio::test]
    async fn choosing_a_model_during_backoff_retries_without_a_message() {
        let (_root, mut app, mut model, _session) = played_fixture().await;
        let asked = ask(app.viewer().unwrap(), "initial");
        let unavailable = skyhook_display::provider::ProviderErrorKind::Unavailable.error("down");
        let hour = Some(std::time::Duration::from_secs(3600));
        model.turn().await.fail(unavailable.with_retry_after(hour));
        observe_until(&mut app, |app| {
            app.snapshot.requests.retrying(app.root_agent())
        })
        .await;
        let seeing = "test/seeing"
            .parse::<skyhook_display::provider::model::ModelRef>()
            .unwrap();
        app.choose_model(seeing.clone().into());
        model.turn().await.answer("done");
        assert_eq!(bounded(asked).await.unwrap().unwrap(), "done");
        observe_record(&mut app, answered).await;
        let requests = &app.snapshot.requests;
        let latest = requests.latest(app.root_agent()).unwrap();
        assert_eq!(requests.get(latest).unwrap().profile.name, seeing);
        shut_down(&app).await;
    }

    /// `/retry` tries held rows on the bottom bar's model, even one the root
    /// already runs, so swapping then retrying does swap, and that model stays
    /// remembered however late the session answers the send before it.
    #[tokio::test]
    async fn retry_tries_held_rows_on_the_bottom_bar_model() {
        let (_root, mut app, mut model, session) = played_fixture().await;
        app.persist_preferences();
        let mut rx = capture_work(&mut app);
        let root = app.root_agent().clone();
        app.choice = Some(
            "test/seeing"
                .parse::<skyhook_display::provider::model::ModelRef>()
                .unwrap()
                .into(),
        );
        app.submit("warmup".into());
        model.turn().await.answer("ok");
        observe_seen_until(&mut app, |_, seen| count(seen, answered) == 1).await;
        driven(&mut app, &mut rx, |app| !app.sending()).await;
        app.projection.reconcile(&app.snapshot);
        let active = app.projection.outline(&root).unwrap();
        assert_eq!(active.model.to_string(), "test/seeing");
        app.choice = Some(
            "test/first"
                .parse::<skyhook_display::provider::model::ModelRef>()
                .unwrap()
                .into(),
        );
        app.submit(image_row().await);
        // Fold the stop, leaving the send's answer on the work channel until after /retry.
        observe_until(&mut app, |app| holds(app, 1)).await;
        app.choice = Some(
            "test/seeing"
                .parse::<skyhook_display::provider::model::ModelRef>()
                .unwrap()
                .into(),
        );
        app.command(Command::Retry);
        model.turn().await.answer("seen");
        let work = continued(&mut app, &mut rx).await;
        assert!(matches!(
            work,
            Work::Continued {
                result: Ok(Some(_)),
                ..
            }
        ));
        app.work(work);
        assert_eq!(app.history, ["warmup", "image"]);
        // What the retry ran on is remembered, not what the row captured.
        let seeing: ModelChoice = "test/seeing"
            .parse::<skyhook_display::provider::model::ModelRef>()
            .unwrap()
            .into();
        let saved = prefs_saved(&app).await;
        assert_eq!(saved, *app.prefs.saved.borrow());
        assert_eq!(saved.last.unwrap().choice, seeing);
        session.shutdown().await.unwrap();
    }

    /// Cancel, save and an empty Enter on a held queue leave the unsent draft
    /// untouched, and the root receives only the rows left, in their original order.
    #[tokio::test]
    async fn held_edits_preserve_order_without_sending_the_draft() {
        use crossterm::event::{KeyCode, KeyModifiers as M};
        let (_root, mut app, mut model, session) = played_fixture().await;
        let mut rx = capture_work(&mut app);
        // The session refuses the image, and holds it with every row behind it.
        app.submit(image_row().await);
        for text in ["second", "third", "fourth", "fifth"] {
            app.submit(text.into());
        }
        driven(&mut app, &mut rx, |app| holds(app, 5)).await;
        let sent = |rows| move |app: &App| app.queue.is_empty() && holds(app, rows);
        app.remove_queued(row(&app, "fifth"));
        driven(&mut app, &mut rx, sent(4)).await;
        app.editor.set("draft".into());
        app.editor.attach(png_attachment("draft.png").await);
        app.edit_queued(row(&app, "image"));
        driven(&mut app, &mut rx, |app| editing(app, "image")).await;
        assert_eq!(
            app.editor.attachments(),
            [png_attachment("image.png").await.into()]
        );
        app.discard_edit();
        driven(&mut app, &mut rx, |app| {
            matches!(app.edit, Edit::Idle) && holds(app, 4)
        })
        .await;
        assert_eq!(app.editor.text(), "draft");
        app.edit_queued(row(&app, "second"));
        driven(&mut app, &mut rx, |app| editing(app, "second")).await;
        app.submit("second edited".into());
        driven(&mut app, &mut rx, |app| {
            matches!(app.edit, Edit::Idle)
                && holds(app, 4)
                && app.root_rows()[1].text == "second edited"
        })
        .await;
        app.edit_queued(row(&app, "third"));
        driven(&mut app, &mut rx, |app| editing(app, "third")).await;
        app.editor.take();
        key(&mut app, KeyCode::Enter, M::NONE);
        driven(&mut app, &mut rx, |app| {
            matches!(app.edit, Edit::Idle) && holds(app, 3)
        })
        .await;
        assert_eq!(app.editor.text(), "draft");
        assert_eq!(
            app.editor.attachments(),
            [png_attachment("draft.png").await.into()]
        );
        app.choice = Some(
            "test/seeing"
                .parse::<skyhook_display::provider::model::ModelRef>()
                .unwrap()
                .into(),
        );
        app.command(Command::Retry);
        model.turn().await.answer("seen");
        driven(&mut app, &mut rx, |app| app.queue.is_empty() && !app.busy()).await;
        assert_eq!(
            committed_texts(app.viewer().unwrap()).await,
            ["image", "second edited", "fourth"]
        );
        session.shutdown().await.unwrap();
    }

    /// A message the session refuses before any turn takes it, as a reopened session
    /// whose root cannot activate does, waits locally with why, unsaved,
    /// and is not recalled as sent.
    #[tokio::test]
    async fn a_row_refused_before_a_turn_is_reported() {
        let (_root, mut app, mut model, session) = played_fixture().await;
        let root = session.root_agent().clone();
        app.submit("first".into());
        model.turn().await.answer("ok");
        observe_seen_until(&mut app, |_, seen| count(seen, answered) == 1).await;
        shut_down(&app).await;
        model.refuse(&root);
        let viewer = app.resume(session.id()).await;
        attach(&mut app, viewer).await;
        let mut rx = capture_work(&mut app);
        app.persist_preferences();
        let recalled = app.history.clone();
        app.submit("second".into());
        bounded(async {
            while app.sending() {
                app.work(recv(&mut rx).await);
            }
        })
        .await;
        assert_eq!(waiting(&app), ["second"]);
        assert_eq!(prefs_saved(&app).await.last, None);
        assert_eq!(app.history, recalled);
        let notices = unsaved(&app, app.root_agent());
        assert!(
            notices
                .iter()
                .any(|notice| notice.contains("no longer opens")),
            "{notices:?}"
        );
        shut_down(&app).await;
    }

    /// An app showing a session reopened on a configuration that renamed its
    /// model, `test/first`, to `test/second`, and the work it sends from then.
    async fn gone_fixture() -> (tempfile::TempDir, App, mpsc::UnboundedReceiver<Work>) {
        let (root, mut app) = draft_fixture().await;
        let created = app.create().await;
        shutdown(&created).await;
        let session = created.facts().id;
        // The session is opened again once its first viewer has left.
        drop(created);
        app.reconfigure(&CONFIG.replace("first:", "second:")).await;
        let viewer = app.resume(session).await;
        let work = capture_work(&mut app);
        attach(&mut app, viewer).await;
        (root, app, work)
    }

    fn model_changes(records: &[Arc<skyhook_display::session::EventRecord>]) -> Vec<String> {
        let changed = records.iter().filter_map(|record| match &record.event {
            SessionEvent::ModelChanged { profile, .. } => Some(profile.name.to_string()),
            _ => None,
        });
        changed.collect()
    }

    /// A session reopened after its model left the configuration keeps a message
    /// queued and opens the model picker: the model chosen there runs the session,
    /// which then takes the message.
    #[tokio::test]
    async fn a_session_whose_model_is_gone_holds_the_queue_until_a_model_is_picked() {
        let (_root, mut app, mut work) = gone_fixture().await;
        app.submit("held".into());
        // The session refuses the batch a row sends on the model it no longer has.
        driven(&mut app, &mut work, |app| app.queue_stopped).await;
        let notices = notices(&app, &mut work).await;
        assert_eq!(app.waiting_here(), 1);
        let pointed = "model `test/first` is not configured; choose another with /model";
        assert!(
            notices.iter().any(|notice| notice.contains(pointed)),
            "{notices:?}"
        );
        let picker = app.menu.as_ref().map(|menu| &menu.kind);
        let Some(MenuKind::Models(models)) = picker else {
            panic!("the model picker opens");
        };
        let second = models
            .iter()
            .position(|item| item.value.to_string() == "test/second");
        app.menu.as_mut().unwrap().select(second.unwrap());
        app.choose();
        driven(&mut app, &mut work, |app| app.queue.is_empty()).await;
        assert!(!app.queue_stopped);
        let changed = model_changes(&journal(app.viewer().unwrap()).await);
        assert_eq!(changed, ["test/second"]);
        shut_down(&app).await;
    }

    /// Switching away from an idle session as its picked model activates does
    /// not close it first.
    #[tokio::test]
    async fn a_picked_model_activating_keeps_the_session_open() {
        let (_root, mut app, mut rx) = gone_fixture().await;
        assert!(app.settled());
        app.choose_model(
            "test/second"
                .parse::<skyhook_display::provider::model::ModelRef>()
                .unwrap()
                .into(),
        );
        assert!(!app.settled(), "an activation in flight keeps the session");
        let activated = bounded(async {
            loop {
                if let Work::Activated(activated) = recv(&mut rx).await {
                    break activated;
                }
            }
        });
        assert!(activated.await.is_ok());
        assert!(app.settled());
        let changed = model_changes(&journal(app.viewer().unwrap()).await);
        assert_eq!(changed, ["test/second"]);
        shut_down(&app).await;
    }

    /// The texts of the user messages `viewer`'s session committed, in order.
    async fn committed_texts(viewer: &skyhook::display::Viewer) -> Vec<String> {
        use skyhook_display::session::UserPart;
        let records = journal(viewer).await;
        let users = records.iter().filter_map(|record| match &record.event {
            SessionEvent::MessageCommitted {
                message: Message::User(parts),
            } => parts.iter().find_map(|part| match part {
                UserPart::Text { text } => Some(text.clone()),
                _ => None,
            }),
            _ => None,
        });
        users.collect()
    }

    /// An interrupt asked while the batch sent before it is held up on its way reaches
    /// the session after that batch, which it stops: no turn starts that the person did
    /// not start. The session holds the row, as the terminal shows, until a
    /// submission made having seen the stop runs it, then that one.
    #[tokio::test]
    async fn an_interrupt_holds_a_batch_held_up_before_it() {
        use crossterm::event::{KeyCode, KeyModifiers as M};
        let (_root, mut app, mut model, session) = played_fixture().await;
        let mut rx = capture_work(&mut app);
        let root = app.root_agent().clone();
        let first = ask(app.viewer().unwrap(), "first");
        let _first = model.turn().await;
        let release = hold_line(&mut app);
        app.submit("second".into());
        app.interrupt();
        release.send(()).unwrap();
        let held = |app: &App| stopped(&app.snapshot, &root) && holds(app, 1) && !app.sending();
        driven(&mut app, &mut rx, held).await;
        assert!(bounded(first).await.unwrap().is_err());
        assert!(draw(&mut app).contains("1 prompt(s) queued · held"));
        app.editor.set("third".into());
        key(&mut app, KeyCode::Enter, M::NONE);
        let turn = model.turn().await;
        let viewer = app.viewer().unwrap();
        assert_eq!(committed_texts(viewer).await, ["first", "second", "third"]);
        turn.answer("done");
        driven(&mut app, &mut rx, |app| app.queue.is_empty()).await;
        session.shutdown().await.unwrap();
    }

    /// A batch refused once its viewer's connection ended, its server having departed,
    /// waits for /retry, told why.
    #[tokio::test]
    async fn a_batch_refused_once_its_connection_ended_waits() {
        use skyhook_display::{Opening, Title};
        let (_root, mut app) = fixture().await;
        let (depart, departure) = tokio::sync::oneshot::channel();
        let across = served(&app.sessions, async { departure.await.unwrap() }).await;
        let session = app.facts().unwrap().id;
        let viewer = bounded(across.open(Opening::resume(session, Attended))).await;
        let viewer = viewer.unwrap();
        attach(&mut app, viewer.clone()).await;
        let mut requests = busy(&mut app);
        app.submit("first".into());
        assert_eq!(batches(&mut requests).len(), 1);
        depart.send(Refusal::SignedOut).unwrap();
        assert_eq!(bounded(viewer.call(Title)).await, Err(Refusal::SignedOut));
        app.work(Work::QueueRefused {
            refusal: Refusal::SignedOut,
        });
        assert_eq!(waiting(&app), ["first"]);
    }
}
