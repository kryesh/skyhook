use super::lifecycle::PendingStart;
use super::line::Ask;
use super::menus::Item;
use super::{App, TITLE_CHARS};
use crate::text::brief;
use crate::tui::commands::Command;
use crate::tui::composer::Submission;
use crate::tui::format::model_label;
#[cfg(test)]
use ratatui::layout::Rect;
use skyhook_display::agent::{RowId, Seen};
use skyhook_display::config::mode::ModeName;
use skyhook_display::provider::model::ModelRef;
use skyhook_display::session::QueuedRow;
use skyhook_display::{Enqueued, Queued, Refusal};

/// A row of the queue: one waiting here, one on its way to the session, each by the
/// place it was queued at here, or one the session holds or has queued.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum QueuedInputId {
    Unsent(u64),
    Sending(u64),
    Session(RowId),
}

/// Where a row waiting here is.
#[derive(Clone, Copy)]
pub(super) enum RowState {
    Waiting,
    /// Taken into the composer to edit: it is never sent until the edit is
    /// submitted, which replaces it, or discarded, which restores it; either queues
    /// it behind what the session has, where the queue then shows it.
    Editing,
}

/// One composer submission the session has not been given: delivery is paused, the
/// call carrying it failed on its way, or an edit holds it.
pub struct QueuedInput {
    /// Its place here: rows waiting here are ordered by it, as they were queued.
    pub(super) id: u64,
    pub(super) state: RowState,
    pub(super) submission: Submission,
    pub(super) model: ModelRef,
    pub(super) mode: ModeName,
    /// What the app had seen of the session when it was written, by which the
    /// session tells a new prompt from one written behind a stop.
    pub(super) seen: Seen,
}

/// A batch sent to the session, shown until the session's own rows show it: those
/// its answer names, or before that any row later than `after`, the last the
/// session showed when it was sent. Its rows are as they waited here, where a
/// refusal returns them.
pub(super) struct Sending {
    rows: Vec<QueuedInput>,
    seen: Seen,
    after: Option<RowId>,
    queued: Option<Enqueued>,
}

/// Why queue delivery is paused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Paused {
    /// Rows wait here until a submission, `/resume` or `/retry` sends them.
    Stopped,
    /// The user took a row back to edit it: nothing waiting here is sent until the
    /// edit is submitted or discarded, whatever stops it meanwhile. `stopped` says
    /// whether something also stopped the queue, which holds it once the edit ends.
    Editing { stopped: bool },
}

/// What a row asked back from the session is wanted for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Then {
    /// To be edited in the composer.
    Edit,
    /// To leave the queue.
    Remove,
}

impl App {
    pub fn submit(&mut self, mut submission: Submission) {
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
        self.reject_pending_questions();
        self.advance_draft();
        let queued = self.queued_input(submission);
        match self.edited() {
            Some(at) => {
                self.requeue(at, queued);
                self.end_edit();
            }
            None => self.wait(queued),
        }
        self.deliver_queue();
        self.dirty = true;
    }

    /// An empty submission sends nothing the session holds: where nothing waits here
    /// either, say how to send what it holds.
    fn tell_held(&mut self) {
        let activity = self.snapshot.activity.get(self.root_agent());
        let held = activity.map_or(0, |activity| activity.held_rows().len());
        match held {
            _ if self.waiting_here() > 0 => {}
            0 => {}
            1 => self.toast("1 row is held: /retry sends it"),
            held => self.toast(format!("{held} rows are held: /retry sends them")),
        }
    }

    /// Have `row` wait here, where it was queued: behind every row queued before it,
    /// those a refusal returned among them, and ahead of every one queued since.
    fn wait(&mut self, row: QueuedInput) {
        let at = self.queue.partition_point(|waiting| waiting.id < row.id);
        self.queue.insert(at, row);
    }

    /// Put `row` in place of the row at `at`, behind every other, where the session
    /// takes it once it is sent: written when that row was, an edit resumes nothing.
    fn requeue(&mut self, at: usize, mut row: QueuedInput) {
        if let Some(edited) = self.queue.remove(at) {
            row.seen = edited.seen;
        }
        self.wait(row);
    }

    /// The rows the session's root holds or has queued, as its last update reads.
    pub(crate) fn root_rows(&self) -> &[QueuedRow] {
        let activity = self.snapshot.activity.get(self.root_agent());
        activity.map_or(&[], |activity| &activity.queued)
    }

    /// Take row `id` into the composer to edit: one the session has is asked back
    /// first, and edited once it is given back.
    pub(super) fn edit_queued(&mut self, id: QueuedInputId) {
        match id {
            QueuedInputId::Session(row) => self.ask(Ask::Withdraw {
                row,
                then: Then::Edit,
            }),
            QueuedInputId::Sending(_) => self.toast("This message is still being sent"),
            QueuedInputId::Unsent(id) => self.edit(id),
        }
    }

    /// Take row `id`, which waits here, into the composer, holding the queue until
    /// the edit is done. An edit already open is queued again, edited or not, and
    /// any other draft is queued.
    fn edit(&mut self, id: u64) {
        let draft = self.editor.take();
        match self.edited() {
            Some(at) if draft.is_empty() => self.discard_at(at),
            Some(at) => {
                let draft = self.queued_input(draft);
                self.requeue(at, draft);
            }
            None if draft.is_empty() => {}
            None => {
                let mut draft = self.queued_input(draft);
                let edited = self.queue.iter().find(|input| input.id == id);
                draft.seen = edited.map_or(draft.seen, |edited| edited.seen);
                self.wait(draft);
            }
        }
        let stopped = matches!(
            self.paused,
            Some(Paused::Stopped | Paused::Editing { stopped: true })
        );
        let Some(input) = self.queue.iter_mut().find(|input| input.id == id) else {
            return;
        };
        input.state = RowState::Editing;
        let submission = input.submission.clone();
        self.paused = Some(Paused::Editing { stopped });
        self.replace_draft(submission);
    }

    /// Discard an open edit: its row is queued again as it was.
    pub(super) fn discard_edit(&mut self) {
        if let Some(at) = self.edited() {
            self.discard_at(at);
        }
        self.end_edit();
    }

    fn discard_at(&mut self, at: usize) {
        if let Some(mut row) = self.queue.remove(at) {
            (row.id, row.state) = (self.next_id(), RowState::Waiting);
            self.wait(row);
        }
    }

    /// End an open edit, leaving the queue as a stop meanwhile left it.
    fn end_edit(&mut self) {
        if let Some(Paused::Editing { stopped }) = self.paused {
            self.paused = stopped.then_some(Paused::Stopped);
        }
    }

    /// The place of the row being edited.
    fn edited(&self) -> Option<usize> {
        (self.queue.iter()).position(|input| matches!(input.state, RowState::Editing))
    }
    pub(super) fn remember_selection(&mut self, model: &ModelRef, mode: &ModeName) {
        let mut saved = self.prefs.saved.borrow_mut();
        if (saved.model.as_ref(), saved.mode.as_ref()) != (Some(model), Some(mode)) {
            (saved.model, saved.mode) = (Some(model.clone()), Some(mode.clone()));
            drop(saved);
            self.save_prefs("model and mode selection");
        }
    }

    /// Pause delivery for `why`; an open edit holds it whatever else does,
    /// remembering a stop for when the edit ends.
    pub(super) fn pause(&mut self, why: Paused) {
        match &mut self.paused {
            Some(Paused::Editing { stopped }) => *stopped |= why == Paused::Stopped,
            paused => *paused = Some(why),
        }
    }

    /// Send the rows waiting here, on the bottom bar's model and mode, as `/retry`
    /// does; whether any.
    pub(super) fn resume_stopped_queue(&mut self) -> bool {
        if self
            .paused
            .take_if(|paused| *paused == Paused::Stopped)
            .is_none()
        {
            return false;
        }
        let waiting = |input: &&mut QueuedInput| matches!(input.state, RowState::Waiting);
        let (model, mode) = (self.model.clone(), self.mode.clone());
        let mut resumed = false;
        for input in self.queue.iter_mut().filter(waiting) {
            (input.model, input.mode) = (model.clone(), mode.clone());
            resumed = true;
        }
        self.deliver_queue();
        resumed
    }

    /// Give the session the rows waiting here, as one batch, shown on their way until
    /// they are its rows.
    pub(super) fn deliver_queue(&mut self) {
        // A batch is let go once answered: the answers pair with the batches in order.
        let sending = std::mem::take(&mut self.sending).into_iter();
        let kept = |sending: &Sending| sending.queued.is_none() || !self.shows(sending);
        self.sending = sending.filter(kept).collect();
        // A session its failed journal stopped takes nothing more.
        if self.snapshot.phase.failure().is_some() {
            return self.queue.clear();
        }
        if self.creating() || self.stopping() || self.paused.is_some() {
            return;
        }
        if self.viewer().is_none() {
            // Retain the head across creation, then register the entire queue.
            if let Some(input) = self.queue.pop_front() {
                self.begin_session(PendingStart::Input(Box::new(input)));
            }
            return;
        }
        let waiting = |input: &QueuedInput| matches!(input.state, RowState::Waiting);
        let (waiting, kept) = std::mem::take(&mut self.queue)
            .into_iter()
            .partition(waiting);
        self.queue = kept;
        let rows = Vec::from(waiting);
        // The batch is as new as its newest row.
        let (mut prompts, mut seen) = (Vec::new(), Seen::Held);
        for input in &rows {
            seen = match (seen, input.seen) {
                (Seen::At(seen), Seen::At(row)) => Seen::At(seen.max(row)),
                (Seen::Held, other) | (other, Seen::Held) => other,
            };
            prompts.push(Queued {
                text: input.submission.text.clone(),
                attachments: input.submission.attachments.clone(),
                model: Some(input.model.clone()),
                mode: Some(input.mode.clone()),
            });
        }
        // Remembered as it is sent, as a command remembers what it runs on: the
        // session's answer can arrive after a newer choice.
        if let Some(last) = rows.last() {
            let (model, mode) = (last.model.clone(), last.mode.clone());
            let after = self.root_rows().iter().map(|row| row.id).max();
            self.sending.push_back(Sending {
                rows,
                seen,
                after,
                queued: None,
            });
            self.remember_selection(&model, &mode);
            self.ask(Ask::Send { prompts, seen });
        }
    }

    /// Whether the session shows `sending`'s rows, or has taken them already.
    fn shows(&self, sending: &Sending) -> bool {
        let mut rows = self.root_rows().iter().map(|row| row.id);
        match &sending.queued {
            Some(queued) => {
                self.snapshot.revision >= queued.revision
                    || rows.any(|row| queued.rows.contains(&row))
            }
            None => rows.any(|row| sending.after.is_none_or(|after| row > after)),
        }
    }

    /// The batches on their way, until the session shows them.
    fn in_flight(&self) -> impl Iterator<Item = &Sending> {
        (self.sending.iter()).filter(|sending| !self.shows(sending))
    }

    pub(super) fn sending(&self) -> bool {
        self.in_flight().next().is_some()
    }

    /// The session took the oldest batch on its way, as `queued`: what it says is
    /// recalled.
    pub(super) fn queue_sent(&mut self, queued: Enqueued) {
        let answered = |sending: &&mut Sending| sending.queued.is_none();
        let Some(sending) = self.sending.iter_mut().find(answered) else {
            return;
        };
        sending.queued = Some(queued);
        let texts = sending.rows.iter().map(|row| row.submission.text.clone());
        self.history.extend(texts.collect::<Vec<_>>());
        self.history_browse = None;
        self.return_refused();
    }

    /// `queued`, which the session gave back, as a row waiting here, behind what the
    /// session holds.
    fn given_back(&mut self, queued: Queued) -> QueuedInput {
        let submission = Submission {
            text: queued.text,
            attachments: queued.attachments,
        };
        let mut row = self.queued_input(submission);
        row.model = queued.model.unwrap_or(row.model);
        row.mode = queued.mode.unwrap_or(row.mode);
        row.seen = Seen::Held;
        row
    }

    /// The session took none of the oldest batch on its way, whose rows wait here
    /// again where they were queued. One refused once its viewer's connection ended, or
    /// for the root's gone model, which the picker then asks for, is held for `/retry`;
    /// one the session refused goes back to the composer, with why.
    pub(super) fn queue_refused(&mut self, refusal: &Refusal) {
        let at = self
            .sending
            .iter()
            .position(|sending| sending.queued.is_none());
        let Some(Sending { rows, seen, .. }) = at.and_then(|at| self.sending.remove(at)) else {
            return;
        };
        let error = crate::tui::format::refusal(refusal);
        let lost = self.viewer().is_some_and(|viewer| !viewer.connected());
        let waits = lost || matches!(refusal, Refusal::UnknownModel(_));
        for mut row in rows {
            row.seen = seen;
            match waits {
                true => self.wait(row),
                false => {
                    let at = self.refused.partition_point(|refused| refused.id < row.id);
                    self.refused.insert(at, row);
                }
            }
        }
        if waits {
            self.pause(Paused::Stopped);
            self.notice(format!(
                "Queued message was not submitted: {error}. Send it again with /retry."
            ));
            if matches!(refusal, Refusal::UnknownModel(_)) {
                self.command(Command::Model);
            }
        } else {
            self.local_notice(format!("Message was not sent: {error}"));
        }
        self.return_refused();
    }

    /// Give the composer the rows the session refused, in their order and ahead of
    /// any draft, once no batch is on its way unanswered: one refused later may
    /// belong among them.
    fn return_refused(&mut self) {
        let unanswered = |sending: &Sending| sending.queued.is_none();
        if self.sending.iter().any(unanswered) || self.refused.is_empty() {
            return;
        }
        let refused = std::mem::take(&mut self.refused).into_iter();
        let draft = self.editor.take();
        let returned = refused.map(|row| row.submission).chain([draft]);
        let mut submission = Submission::default();
        for Submission { text, attachments } in returned {
            if !(submission.text.is_empty() || text.is_empty()) {
                submission.text.push_str("\n\n");
            }
            submission.text.push_str(&text);
            submission.attachments.extend(attachments);
        }
        self.replace_draft(submission);
    }

    /// The session gave back a row asked back for `then`, or none: a boundary was
    /// already taking it, or it was gone.
    pub(super) fn queue_withdrawn(&mut self, row: Option<Queued>, then: Then) {
        let Some(row) = row else {
            return self.toast("This message is already being submitted");
        };
        if then == Then::Edit {
            let row = self.given_back(row);
            let id = row.id;
            self.wait(row);
            self.edit(id);
        }
    }

    /// Send what follows on `model`. A session whose root's model the
    /// configuration no longer has activates on it first, then sends the queue
    /// that model stopped.
    pub(super) fn choose_model(&mut self, model: ModelRef) {
        let models = &self.catalog().models;
        let root = (self.projection.agents.iter()).find(|agent| &agent.id == self.root_agent());
        let gone = root.is_some_and(|root| !models.contains_key(&root.outline.model));
        self.model.clone_from(&model);
        if gone {
            let activating = self.tasks.clone();
            self.ask(Ask::Activate { model, activating });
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
            state: RowState::Waiting,
            submission,
            model: self.model.clone(),
            mode: self.mode.clone(),
            seen: Seen::At(self.snapshot.revision),
        }
    }

    /// The queue as the menu lists it: what the session has and is not taking, in
    /// its order, what is on its way to it, then what waits here.
    pub(super) fn queue_items(&self) -> Vec<Item<QueuedInputId>> {
        let catalog = self.catalog();
        let label = |model: &ModelRef| {
            let served = catalog.models.get(model).map(|model| &model.served);
            model_label(model, served)
        };
        let held = (self.root_rows().iter())
            .filter(|row| !row.claimed)
            .map(|row| {
                let model = row.model.as_ref().map(label).unwrap_or_default();
                let id = QueuedInputId::Session(row.id);
                Item::new(id, brief(&row.text, TITLE_CHARS), model)
            });
        let sending = self.in_flight().flat_map(|sending| &sending.rows);
        let sending = sending.map(|queued| {
            let text = brief(&queued.submission.text, TITLE_CHARS);
            Item::new(
                QueuedInputId::Sending(queued.id),
                text,
                "sending".to_owned(),
            )
        });
        let unsent = self
            .queue
            .iter()
            .filter(|queued| !matches!(queued.state, RowState::Editing));
        let unsent = unsent.map(|queued| {
            let text = brief(&queued.submission.text, TITLE_CHARS);
            Item::new(QueuedInputId::Unsent(queued.id), text, label(&queued.model))
        });
        held.chain(sending).chain(unsent).collect()
    }

    /// The follow-ups the root has to take: the session's rows no boundary is
    /// taking, and those on their way to it.
    pub(crate) fn follow_ups(&self) -> usize {
        let held = self.root_rows().iter().filter(|row| !row.claimed).count();
        held + self
            .in_flight()
            .map(|sending| sending.rows.len())
            .sum::<usize>()
    }

    /// The rows waiting here, but for one being edited.
    pub(crate) fn waiting_here(&self) -> usize {
        let waiting = |row: &&QueuedInput| matches!(row.state, RowState::Waiting);
        self.queue.iter().filter(waiting).count()
    }

    /// Take row `id` out of the queue: one the session has is asked back.
    pub(super) fn remove_queued(&mut self, id: QueuedInputId) {
        match id {
            QueuedInputId::Session(row) => self.ask(Ask::Withdraw {
                row,
                then: Then::Remove,
            }),
            QueuedInputId::Sending(_) => return self.toast("This message is still being sent"),
            QueuedInputId::Unsent(id) => self.queue.retain(|input| input.id != id),
        }
        self.release_scope();
    }
}

#[cfg(test)]
mod tests {
    use super::super::played::*;
    use super::super::tests::*;
    use super::*;
    use crate::tests::CONFIG;
    use crate::tui::app::Work;
    use crate::tui::app::menus::MenuKind;
    use crate::tui::editor::TextField;
    use skyhook_display::Attendance::Attended;
    use skyhook_display::session::Message;
    use skyhook_display::session::SessionEvent;
    use std::assert_matches;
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
            if let Ask::Send { prompts, seen } = request {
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
        app.edited()
            .is_some_and(|at| app.queue[at].submission.text == text)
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

    /// Submissions are sent in order on the bottom bar's model, each batch saying
    /// what the app had seen when it was written, and listed as being sent until the
    /// session's rows show them; each is recalled once the session takes it.
    #[tokio::test]
    async fn busy_submissions_are_shown_sending_until_the_session_shows_them() {
        let (_root, mut app, mut requests) = queue_fixture().await;
        let revision = app.snapshot.revision;
        app.submit(Submission {
            text: "first".into(),
            attachments: vec![png_attachment("first.png").await],
        });
        app.snapshot.revision += 5;
        app.submit("second".into());
        let batches = batches(&mut requests);
        let sent: Vec<_> = (batches.iter())
            .map(|(batch, seen)| (texts(batch), *seen))
            .collect();
        let first = (vec!["first"], Seen::At(revision));
        assert_eq!(sent, [first, (vec!["second"], Seen::At(revision + 5))]);
        assert_eq!(
            batches[0].0[0].attachments,
            [png_attachment("first.png").await]
        );
        let model = batches[0].0[0].model.as_ref().map(ToString::to_string);
        assert_eq!(model.as_deref(), Some("test/first"));
        let listed = |app: &App| {
            let items = app.queue_items().into_iter();
            items
                .map(|item| (matches!(item.value, QueuedInputId::Sending(_)), item.label))
                .collect::<Vec<_>>()
        };
        let sending = |text: &str| (true, text.to_owned());
        assert_eq!(listed(&app), [sending("first"), sending("second")]);
        assert!(draw(&mut app).contains("2 prompt(s) queued · /queue"));
        let shown = app.snapshot.revision + 1;
        let sent = || {
            Work::QueueSent(Enqueued {
                rows: Vec::new(),
                revision: shown,
            })
        };
        app.work(sent());
        assert_eq!(app.history, ["first"]);
        app.work(sent());
        assert_eq!(app.history, ["first", "second"]);
        assert!(app.busy() && listed(&app).len() == 2);
        app.snapshot.revision = shown;
        assert!(listed(&app).is_empty());
    }

    /// With two rows on their way, the queue menu's cursor moves past them, to the row
    /// waiting here.
    #[tokio::test]
    async fn the_queue_menu_cursor_passes_rows_on_their_way() {
        use crossterm::event::{KeyCode, KeyModifiers as M};
        let (_root, mut app, mut requests) = queue_fixture().await;
        app.submit("first".into());
        app.submit("second".into());
        assert_eq!(batches(&mut requests).len(), 2);
        app.pause(Paused::Stopped);
        app.submit("third".into());
        assert_eq!(waiting(&app), ["third"]);
        app.command(Command::Queue);
        key(&mut app, KeyCode::Down, M::NONE);
        key(&mut app, KeyCode::Down, M::NONE);
        app.refresh_menu();
        let selected = app.menu.as_ref().unwrap().selected();
        assert_eq!(selected, 2, "two Downs from the first row reach `third`");
    }

    #[tokio::test]
    async fn a_refused_batch_stays_pending_for_retry_and_its_failed_turn_reports_it_once() {
        let (_root, mut app) = fixture().await;
        let mut rx = capture_work(&mut app);
        app.submit(image_row().await);
        app.submit("second".into());
        app.submit("third".into());
        let refusal = "does not support image inputs";
        bounded(async {
            while shown(&app, refusal).await == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await;
        assert_eq!(shown(&app, refusal).await, 1);
        // The session holds every row for /retry, behind the one it refused.
        driven(&mut app, &mut rx, |app| holds(app, 3)).await;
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
        assert_eq!(told, Some("3 rows are held: /retry sends them"));
        assert!(holds(&app, 3) && !app.busy());
        shut_down(&app).await;
    }

    /// Batches held for `/retry` wait here in the order their rows were submitted, ahead
    /// of what was queued since, wherever a retry sent between the refusals put them.
    #[tokio::test]
    async fn refused_batches_wait_in_the_order_they_were_submitted() {
        let (_root, mut app, mut requests) = queue_fixture().await;
        let refuse = |app: &mut App| {
            let refusal = Refusal::UnknownModel(app.model.clone());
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
        app.pause(Paused::Stopped);
        app.submit("fifth".into());
        refuse(&mut app);
        assert_eq!(waiting(&app), ["third", "fifth"]);
        refuse(&mut app);
        let all = ["first", "second", "third", "fourth", "fifth"];
        assert_eq!(waiting(&app), all);
        app.command(Command::Resume);
        assert_eq!(texts(&sent(&mut requests)), all);
    }

    /// What the session refuses goes back to the composer in the order it was
    /// submitted, ahead of the draft, once every batch on its way is answered, taken
    /// or not: until then it is held apart, where the queue neither lists nor sends
    /// it, and what a batch held for `/retry` returns waits for it.
    #[tokio::test]
    async fn batches_the_session_refuses_return_to_the_composer_in_order() {
        let (_root, mut app, mut requests) = queue_fixture().await;
        app.submit(Submission {
            text: "first".into(),
            attachments: vec![png_attachment("first.png").await],
        });
        for text in ["second", "third"] {
            app.submit(text.into());
        }
        app.editor.set("draft".into());
        app.editor.attach(png_attachment("draft.png").await);
        let unknown = Refusal::UnknownMode(app.mode.clone());
        let refuse = |app: &mut App, refusal: &Refusal| {
            let refusal = refusal.clone();
            app.work(Work::QueueRefused { refusal });
        };
        let take = |app: &mut App| {
            let (rows, revision) = (Vec::new(), app.snapshot.revision);
            app.work(Work::QueueSent(Enqueued { rows, revision }));
        };
        refuse(&mut app, &unknown);
        app.submit("fourth".into());
        assert_eq!(texts(&batches(&mut requests)[3].0), ["fourth"]);
        take(&mut app);
        refuse(&mut app, &unknown);
        let listed = Vec::from_iter(app.queue_items().into_iter().map(|item| item.value));
        assert_matches!(listed[..], [QueuedInputId::Sending(_)]);
        assert_eq!(app.editor.text(), "draft");
        let gone = Refusal::UnknownModel(app.model.clone());
        refuse(&mut app, &gone);
        let returned = "first\n\nthird\n\ndraft";
        assert_eq!(app.editor.text(), returned);
        let first = png_attachment("first.png").await.into();
        let attached = [first, png_attachment("draft.png").await.into()];
        assert_eq!(app.editor.attachments(), attached);
        assert_eq!(waiting(&app), ["fourth"]);
        assert_eq!(app.paused, Some(Paused::Stopped));
        app.command(Command::Resume);
        app.submit("fifth".into());
        refuse(&mut app, &unknown);
        assert_eq!(app.editor.text(), returned);
        take(&mut app);
        assert_eq!(app.editor.text(), format!("fourth\n\n{returned}"));
        assert!(app.queue.is_empty());
        assert_eq!(app.history, ["second", "fifth"]);
    }

    /// A failed journal, which takes the rows waiting here, leaves the composer the
    /// batches it refused.
    #[tokio::test]
    async fn a_failed_journal_returns_what_it_refused_to_the_composer() {
        use skyhook_display::session::SessionPhase;
        let (_root, mut app, _requests) = queue_fixture().await;
        for text in ["first", "second"] {
            app.submit(text.into());
        }
        let failure = skyhook_display::session::JournalFailure::from(REJECTED.to_owned());
        app.snapshot.phase = SessionPhase::Failed(failure.clone());
        for returned in ["", "first\n\nsecond"] {
            let refusal = Refusal::JournalFailed(failure.clone());
            app.work(Work::QueueRefused { refusal });
            app.deliver_queue();
            assert_eq!(app.editor.text(), returned);
        }
        assert!(app.queue.is_empty());
    }

    /// Editing a row holds the queue: `/retry` leaves it paused and nothing is
    /// sent. Submitted, the edit is queued behind every other row, as the session
    /// takes it, and what stopped the queue holds it still.
    #[tokio::test]
    async fn an_edit_holds_the_queue_and_is_queued_behind_once_submitted() {
        let (_root, mut app, mut requests) = queue_fixture().await;
        app.pause(Paused::Stopped);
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
        assert_matches!(app.paused, Some(Paused::Editing { .. }));
        assert!(editing(&app, "edited"));
        for removed in ["behind", "before"] {
            app.remove_queued(row(&app, removed));
        }
        resubmit(&mut app, "edited again");
        assert_eq!(waiting(&app), ["last", "edited again"]);
        app.edit_queued(row(&app, "edited again"));
        app.remove_queued(row(&app, "last"));
        resubmit(&mut app, "final");
        assert_eq!(waiting(&app), ["final"]);
        assert_eq!(app.paused, Some(Paused::Stopped));
        assert!(batches(&mut requests).is_empty());
        app.command(Command::Resume);
        let resumed = sent(&mut requests);
        assert_eq!((resumed.len(), resumed[0].text.as_str()), (1, "final"));
        assert_eq!(app.paused, None);
    }

    /// A row the session has is edited once the session gives it back; one a
    /// boundary is taking stays the session's, and the draft stays in the composer.
    #[tokio::test]
    async fn editing_a_row_of_the_session_asks_it_back_unless_it_is_being_submitted() {
        let (_root, mut app, mut requests) = queue_fixture().await;
        let asked = |requests: &mut Requests| match requests.try_recv() {
            Ok(Ask::Withdraw { row, then }) => (row, then),
            _ => panic!("the row is asked back"),
        };
        app.editor.set("draft".into());
        app.edit_queued(QueuedInputId::Session(RowId(1)));
        assert_eq!(asked(&mut requests), (RowId(1), Then::Edit));
        app.work(Work::QueueWithdrawn {
            row: None,
            then: Then::Edit,
        });
        assert_eq!(app.editor.text(), "draft");
        let toast = app.toast.take().map(|(toast, _)| toast);
        assert_eq!(
            toast.as_deref(),
            Some("This message is already being submitted")
        );
        app.edit_queued(QueuedInputId::Session(RowId(2)));
        let (row, then) = asked(&mut requests);
        let given = Queued {
            text: "editable".into(),
            attachments: Vec::new(),
            model: None,
            mode: None,
        };
        assert_eq!(row, RowId(2));
        app.work(Work::QueueWithdrawn {
            row: Some(given),
            then,
        });
        assert!(editing(&app, "editable"));
        assert_eq!(app.editor.text(), "editable");
        // The draft the edit took the composer from waits behind it.
        assert_eq!(app.queue[1].submission.text, "draft");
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
        app.model = "test/seeing".parse().unwrap();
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
        observe_until(&mut app, |app| {
            count(&app.journal, agent_failed) == 2 && stopped(&app.snapshot, &root)
        })
        .await;
        assert_eq!(shown(&app, REJECTED).await, 2);

        // Swapping to a model without image support refuses the continue.
        app.model = "test/first".parse().unwrap();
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
        observe_until(&mut app, |app| count(&app.journal, user) == 1).await;
        assert!(app.queue.is_empty());
        assert_eq!(shown(&app, REJECTED).await, 1);
        shut_down(&app).await;
    }

    /// `/retry` tries held rows on the bottom bar's model, even one the root
    /// already runs, so swapping then retrying does swap, and that model stays
    /// remembered however late the session answers the send before it.
    #[tokio::test]
    async fn retry_tries_held_rows_on_the_bottom_bar_model() {
        let (_root, mut app, mut model, session) = played_fixture().await;
        let mut rx = capture_work(&mut app);
        let root = app.root_agent().clone();
        app.model = "test/seeing".parse().unwrap();
        app.submit("warmup".into());
        model.turn().await.answer("ok");
        observe_until(&mut app, |app| count(&app.journal, answered) == 1).await;
        // The warmup's batch answered, the next answer on the work channel is the image's.
        let sent = |app: &App| app.sending.iter().all(|sending| sending.queued.is_some());
        driven(&mut app, &mut rx, sent).await;
        app.projection.reconcile(&app.snapshot);
        let active = app
            .projection
            .agents
            .iter()
            .find(|agent| agent.id == root)
            .unwrap();
        assert_eq!(active.outline.model.to_string(), "test/seeing");
        app.model = "test/first".parse().unwrap();
        app.submit(image_row().await);
        // The session holds the row with the turn that refused it, and its answer to
        // the send arrives only after the retry.
        let mut late = None;
        bounded(async {
            while !holds(&app, 1) || late.is_none() {
                tokio::select! {
                    update = app.recv_observation() => {
                        let records = app.observe(update.expect("observation open"));
                        app.observed(records);
                    }
                    applied = rx.recv() => match applied.expect("work channel open") {
                        work @ Work::QueueSent(_) => late = Some(work),
                        work => app.work(work),
                    },
                }
            }
        })
        .await;
        app.model = "test/seeing".parse().unwrap();
        app.command(Command::Retry);
        app.work(late.unwrap());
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
        let seeing: ModelRef = "test/seeing".parse().unwrap();
        assert_eq!(app.prefs.saved.borrow().model, Some(seeing.clone()));
        let saved = prefs_saved(&app).await;
        let remembered = app.prefs.saved.borrow().clone();
        assert_eq!(
            (saved.model, saved.mode),
            (remembered.model, remembered.mode)
        );
        session.shutdown().await.unwrap();
    }

    /// Only the row edited or deleted is taken back from those the session holds:
    /// an edit discarded, or left for another edit and then submitted, and a draft an
    /// edit queues, are queued behind what the session still holds.
    #[tokio::test]
    async fn an_edited_held_row_is_queued_behind_what_the_session_holds() {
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
        app.edit_queued(row(&app, "image"));
        driven(&mut app, &mut rx, |app| editing(app, "image")).await;
        app.discard_edit();
        app.editor.take();
        app.tick();
        driven(&mut app, &mut rx, sent(4)).await;
        app.editor.set("draft".into());
        app.edit_queued(row(&app, "second"));
        driven(&mut app, &mut rx, |app| editing(app, "second")).await;
        app.edit_queued(row(&app, "fourth"));
        driven(&mut app, &mut rx, |app| editing(app, "fourth")).await;
        app.submit("fourth edited".into());
        driven(&mut app, &mut rx, sent(5)).await;
        app.flushed().await;
        app.model = "test/seeing".parse().unwrap();
        app.command(Command::Retry);
        model.turn().await.answer("seen");
        driven(&mut app, &mut rx, |app| app.queue.is_empty() && !app.busy()).await;
        assert_eq!(
            committed_texts(app.viewer().unwrap()).await,
            ["third", "image", "draft", "second", "fourth edited"]
        );
        session.shutdown().await.unwrap();
    }

    /// A message the session refuses before any turn takes it, as a reopened session
    /// whose root cannot activate does, goes back to the composer with why, unsaved,
    /// and is not recalled as sent.
    #[tokio::test]
    async fn a_row_refused_before_a_turn_is_reported() {
        let (_root, mut app, mut model, session) = played_fixture().await;
        let root = session.root_agent().clone();
        app.submit("first".into());
        model.turn().await.answer("ok");
        observe_until(&mut app, |app| count(&app.journal, answered) == 1).await;
        shut_down(&app).await;
        model.refuse(&root);
        let viewer = app.resume(session.id()).await;
        attach(&mut app, viewer).await;
        let mut rx = capture_work(&mut app);
        let recalled = app.history.clone();
        app.submit("second".into());
        bounded(async {
            loop {
                let work = recv(&mut rx).await;
                let done = matches!(work, Work::QueueRefused { .. });
                app.work(work);
                if done {
                    break;
                }
            }
        })
        .await;
        assert_eq!(app.editor.text(), "second");
        assert!(app.queue.is_empty() && app.history == recalled);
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
            SessionEvent::ModelChanged { profile } => Some(profile.name.to_string()),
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
        driven(&mut app, &mut work, |app| app.paused.is_some()).await;
        let notices = notices(&app, &mut work).await;
        assert!(matches!(app.queue[0].state, RowState::Waiting));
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
        assert!(app.paused.is_none());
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
        app.choose_model("test/second".parse().unwrap());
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
        let held = |app: &App| stopped(&app.snapshot, &root) && holds(app, 1);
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
