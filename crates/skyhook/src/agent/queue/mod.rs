//! The input each agent takes at its request boundaries: one list in its facts,
//! which its activity publishes and any viewer changes by row.

use super::selection::{Adopting, Selecting};
use super::{
    AgentContext, HarnessError, Selection, SessionHandle, SessionRuntime, Submitted, TurnContext,
};
use crate::session::CoreState;
use skyhook_display::agent::{RowId, Seen};
use skyhook_display::identity::AgentId;
use skyhook_display::session::{QueueState, UserPart};
use skyhook_display::{EditEnd, Queued, Refusal};
use skyhook_media::Attachment;
use std::sync::Arc;

/// What a queued message says, which the boundary that takes it commits.
#[derive(Clone)]
pub(crate) struct Input {
    pub(crate) content: Vec<UserPart>,
    /// Checked and stored with the batch a request boundary takes it in.
    pub(crate) attachments: Vec<Attachment>,
    pub(crate) options: Selection,
}

impl Input {
    /// Raw text can come straight from a host or another process, without
    /// going through file import. Images already satisfy the blob bound.
    pub(super) fn prompt(
        text: String,
        attachments: Vec<Attachment>,
        options: Selection,
    ) -> Result<Self, HarnessError> {
        for part in &attachments {
            if let Attachment::Text { content, .. } = part
                && content.len() as u64 > skyhook_media::MAX_BLOB_BYTES
            {
                return Err(HarnessError::TextAttachmentTooLarge);
            }
        }
        Ok(Self {
            content: vec![UserPart::Text { text }],
            attachments,
            options,
        })
    }

    pub(super) fn images(&self) -> bool {
        self.content.iter().any(UserPart::is_image)
            || (self.attachments.iter())
                .any(|attachment| matches!(attachment, Attachment::Image { .. }))
    }

    /// What it says, without its attachments.
    pub(crate) fn text(&self) -> String {
        let text = self.content.iter().filter_map(|part| match part {
            UserPart::Text { text } | UserPart::ParentInput { text } => Some(text.as_str()),
            _ => None,
        });
        text.collect()
    }
}

impl From<Input> for Queued {
    fn from(input: Input) -> Self {
        Self {
            text: input.text(),
            choice: input.options.model,
            mode: input.options.mode,
            attachments: input.attachments,
        }
    }
}

/// Identity shared by one viewer and the rows it holds, not a reference to the
/// viewer itself: its last clone leaving must give up those edits.
#[derive(Clone, Default)]
pub(crate) struct QueueEditor(Arc<()>);

pub(super) enum State {
    Waiting,
    Editing(QueueEditor),
    /// A direct prompt waits for its own between-turn command.
    Prompt,
    Claimed,
}

pub(super) struct Row {
    pub(super) id: RowId,
    /// The first ID assigned to this submission, even if since withdrawn.
    pub(super) batch: RowId,
    /// Queued as a redirect, but behind an edit when submitted.
    pub(super) redirect: bool,
    pub(super) input: Input,
    pub(super) state: State,
    /// Whether the root replied since it was sent: since it was queued, or since an
    /// edit last replaced what it says.
    pub(super) before_reply: bool,
}

impl Row {
    /// What a boundary commits for it: what it says, behind the note that it was sent
    /// before the root's last reply when it was.
    pub(super) fn taken(&self) -> Input {
        let mut input = self.input.clone();
        if self.before_reply {
            input.content.insert(0, UserPart::SentBeforeReply);
        }
        input
    }

    pub(super) fn observed(&self) -> skyhook_display::session::QueuedRow {
        skyhook_display::session::QueuedRow {
            id: self.id,
            text: self.input.text(),
            attachments: self.input.attachments.len(),
            choice: self.input.options.model.clone(),
            mode: self.input.options.mode.clone(),
            state: match self.state {
                State::Waiting => QueueState::Waiting,
                State::Editing(_) => QueueState::Editing,
                State::Prompt | State::Claimed => QueueState::Claimed,
            },
        }
    }

    pub(super) fn unclaim(&mut self) {
        if matches!(self.state, State::Claimed) {
            self.state = State::Waiting;
        }
    }

    fn edited_by(&self, editor: &QueueEditor) -> bool {
        matches!(&self.state, State::Editing(owner) if Arc::ptr_eq(&owner.0, &editor.0))
    }
}

impl SessionHandle {
    fn queued_input(&self, prompt: Queued) -> Result<Input, HarnessError> {
        let options = self.selection(prompt.choice.as_ref(), prompt.mode.as_ref())?;
        Input::prompt(prompt.text, prompt.attachments, options)
    }

    pub(crate) async fn edit_row(&self, id: RowId, editor: QueueEditor) -> Result<Queued, Refusal> {
        let root = self.root.clone();
        self.runtime
            .store
            .live(move |state| {
                let facts = state.agents.get_mut(&root).ok_or(Refusal::RowTaken)?;
                let row = facts
                    .queue
                    .iter_mut()
                    .find(|row| row.id == id)
                    .ok_or(Refusal::RowTaken)?;
                match row.state {
                    State::Prompt | State::Claimed => Err(Refusal::RowTaken),
                    State::Editing(_) => Err(Refusal::RowEditing),
                    State::Waiting => {
                        row.state = State::Editing(editor);
                        Ok(row.input.clone().into())
                    }
                }
            })
            .await
    }

    pub(crate) async fn finish_edit(
        &self,
        id: RowId,
        editor: QueueEditor,
        end: EditEnd,
    ) -> Result<(), Refusal> {
        let end = match end {
            EditEnd::Save(prompt) => EditEnd::Save(self.queued_input(prompt)?),
            EditEnd::Cancel => EditEnd::Cancel,
            EditEnd::Remove => EditEnd::Remove,
        };
        let (root, runtime) = (self.root.clone(), self.runtime.clone());
        self.runtime
            .store
            .live(move |state| {
                if matches!(end, EditEnd::Save(_)) {
                    state.admits(crate::session::Command::Start)?;
                }
                let facts = state.agents.get_mut(&root).ok_or(Refusal::NoEdit)?;
                let at = facts
                    .queue
                    .iter()
                    .position(|row| row.id == id && row.edited_by(&editor))
                    .ok_or(Refusal::NoEdit)?;
                match end {
                    EditEnd::Save(input) => {
                        facts.submitted(&input.options, Some(id));
                        facts.queue[at].input = input;
                        facts.queue[at].before_reply = false;
                        facts.queue[at].state = State::Waiting;
                    }
                    EditEnd::Cancel => facts.queue[at].state = State::Waiting,
                    EditEnd::Remove => {
                        facts.queue.remove(at);
                        super::agents::settle_held(state, &root);
                    }
                }
                runtime.edit_released(state, root);
                Ok(())
            })
            .await
    }

    pub(crate) fn leave_edits(&self, editor: QueueEditor) {
        // The last viewer clone is gone. Only edits already on the core
        // thread or queued there could still hold this identity.
        if Arc::strong_count(&editor.0) == 1 {
            return;
        }
        let (root, runtime) = (self.root.clone(), self.runtime.clone());
        self.runtime.store.enqueue(move |state| {
            if let Some(facts) = state.agents.get_mut(&root) {
                for row in facts.queue.iter_mut().filter(|row| row.edited_by(&editor)) {
                    row.state = State::Waiting;
                }
                runtime.edit_released(state, root);
            }
        });
    }

    /// Queue `prompts`, in order, for the next request boundary, from a caller that had
    /// `seen` what it did of the session, running the session to take them; refused,
    /// before anything runs or is journaled for them, where the root's model is gone and
    /// none names another. Everything available when a boundary takes it is one submission,
    /// checked and committed whole or not at all. While a stop holds the root's queue,
    /// prompts from a caller that had not seen the stop wait with it; from one that had,
    /// they redirect it once their submission is available. A redirect available
    /// immediately is refused up front where the session would refuse it with what
    /// it holds. Refused too where the session cannot run. Returns the rows they are
    /// queued as: none for no prompts, which are no new prompt and change nothing.
    pub(crate) async fn enqueue(
        &self,
        prompts: Vec<Queued>,
        seen: Seen,
        accepted: Option<super::Accepted>,
    ) -> Result<Vec<RowId>, HarnessError> {
        if prompts.is_empty() {
            return Ok(Vec::new());
        }
        let mut inputs = Vec::with_capacity(prompts.len());
        for prompt in prompts {
            inputs.push(self.queued_input(prompt)?);
        }
        if !inputs.iter().any(|input| input.options.model.is_some()) {
            let root = self.runtime.root_model();
            if !self.runtime.harness.models.contains_key(&root) {
                return Err(HarnessError::UnknownModel(root));
            }
        }
        self.resume_work().await?;
        self.running().await?;
        // Queued with the releases, so the turn the root's held wait returns to
        // finds the batch at its next request boundary.
        let queued = Submitted::Queued {
            inputs,
            seen,
            accepted,
        };
        self.runtime.redirect(&self.root, queued).await
    }

    /// Take back the root's queued row `id`, which then never enters the history:
    /// what it says, unless a boundary is taking it or it is gone.
    pub(crate) async fn withdraw(&self, id: RowId) -> Option<Input> {
        let root = self.root.clone();
        let withdraw = move |state: &mut CoreState| {
            let withdrawn = state.agents.withdraw(&root, id);
            super::agents::settle_held(state, &root);
            withdrawn
        };
        self.runtime.store.live(withdraw).await
    }
}

/// A boundary takes the last model and last mode named, independently. A
/// continuation sits after the rows it resumed, before any later submissions.
fn batch<'a>(
    before: impl Iterator<Item = &'a Input>,
    continuing: Option<&'a Selection>,
    after: &'a [Input],
) -> Result<(Selection, bool), HarnessError> {
    let (mut model, mut mode) = (None, None);
    let mut images = false;
    let row = |input: &'a Input| (&input.options, Some(input));
    let event = continuing.map(|options| (options, None));
    for (options, input) in before.map(row).chain(event).chain(after.iter().map(row)) {
        if let Some(input) = input {
            super::ImageBudget::admit(&input.attachments)?;
            images |= input.images();
        }
        model = options.model.as_ref().or(model);
        mode = options.mode.as_ref().or(mode);
    }
    let options = Selection {
        model: model.cloned(),
        mode: mode.cloned(),
    };
    Ok((options, images))
}

/// A retry can be steered by a model choice alone. It does not take a
/// continuation held behind an edit unless it takes that submission too.
#[derive(Clone, Copy)]
pub(super) enum Intake {
    Queued,
    Retry,
    Continue,
}

impl SessionRuntime {
    /// A queued redirect behind this edit has already been accepted. Recheck
    /// it with the edited input before releasing links; a refusal leaves the
    /// whole queue stopped, just as on the initial submission.
    pub(super) fn edit_released(self: Arc<Self>, state: &mut CoreState, root: AgentId) {
        let facts = state.agents.get_mut(&root).expect("the root runs");
        facts.input_released();
        if facts.redirect().is_some() {
            let supervisor = self.jobs.supervisor().clone();
            state.defer(move || {
                supervisor.spawn(async move { self.redirect(&root, Submitted::Released).await });
            });
        }
    }

    /// Validate the same ordered submission the request boundary will take.
    pub(super) fn admits_held(
        &self,
        state: &CoreState,
        agent: &AgentId,
        continuing: Option<&Selection>,
        more: &[Input],
    ) -> Result<(), HarnessError> {
        let root = &state.agents[agent];
        let rows = if continuing.is_some() {
            root.available()
        } else {
            root.redirect_batch()
        };
        let (selection, images) = batch(rows.iter().map(|row| &row.input), continuing, more)?;
        let facts = self.router.root().known_facts();
        self.resolve(state, agent, &selection, Selecting::Work { images }, facts)
            .map(drop)
    }

    /// Take all available rows in one submission. A continuation command adopts its
    /// selection even with no rows; a resumed wait brings it on the claim.
    pub(super) async fn take_queued(
        &self,
        turn: &mut TurnContext<'_>,
        context: &mut AgentContext,
        taking: Intake,
    ) -> Result<bool, HarnessError> {
        let continuing = matches!(taking, Intake::Continue);
        let agent = turn.agent.clone();
        let (taken, resumed) = self
            .store
            .live(move |state| state.agents.claim(&agent, continuing))
            .await
            .ok_or(HarnessError::Interrupted)?;
        if taken.is_empty() && matches!(taking, Intake::Queued) {
            return Ok(false);
        }
        // A resumed wait has no selection once every held row is withdrawn.
        let (at, selection) = match &resumed {
            Some((at, options)) if continuing || *at > 0 => (*at, Some(options)),
            _ => (0, None),
        };
        let (before, after) = taken.split_at(at);
        let (options, images) = batch(before.iter(), selection, after)?;
        let selected = self
            .select(turn, context, &options, Selecting::Work { images })
            .await?;
        self.adopt(turn, context, selected, Adopting::Joins(taken))
            .await?;
        Ok(true)
    }
}

#[cfg(test)]
pub(super) mod tests {
    use skyhook_display::agent::Seen;
    use std::{assert_matches, sync::Arc};

    use crate::agent::tests::*;

    pub(in crate::agent) fn count(script: &Script) -> usize {
        script.requests.lock().unwrap().len()
    }

    /// A session on provider "queue-test" with models "first" (default), "second",
    /// "third" and the text-only "blind".
    pub(in crate::agent) async fn start(
        first_calls_tool: bool,
    ) -> (tempfile::TempDir, Arc<Script>, Arc<SessionHandle>) {
        let (root, tracking, session, _) = gated(first_calls_tool).await;
        (root, tracking, session)
    }

    /// Request `n` of the [`start`] session is answered `answer-n`.
    fn answer(index: usize) -> Vec<skyhook_display::provider::protocol::ResponseEvent> {
        let text = format!("answer-{index}");
        response(vec![AssistantItem::text("text/0", 0, text)])
    }

    /// Whether a message carries the successful result of the first response's todo call.
    pub(in crate::agent) fn todo_finished(message: &Sent) -> bool {
        matches!(message, Sent::Tool(results)
            if results.iter().any(|result| result.call_id == "queue-todo" && !result.is_error))
    }

    /// Queue `inputs` for the root, as a caller that has seen everything so far.
    pub(in crate::agent) async fn enqueue_batch(session: &SessionHandle, inputs: Vec<Queued>) {
        bounded(enqueue_prompts(session, inputs)).await.unwrap();
    }

    /// [`enqueue_batch`] from a viewer that had folded publication `seen`.
    pub(in crate::agent) async fn enqueue_seen(
        session: &SessionHandle,
        inputs: Vec<Queued>,
        seen: u64,
    ) {
        bounded(enqueue_at(session, inputs, Seen::At(seen)))
            .await
            .unwrap();
    }

    /// Take back the root's row that says `text`: whether it was there to take.
    pub(in crate::agent) async fn withdraw(session: &SessionHandle, text: &str) -> bool {
        let row = session.store().read(|state| {
            let rows = &state.agents.get(&session.root)?.queue;
            rows.iter()
                .find(|row| row.input.text() == text)
                .map(|row| row.id)
        });
        match row {
            Some(row) => bounded(session.withdraw(row)).await.is_some(),
            None => false,
        }
    }

    /// The fixture's own prompts are sent as user text prefixed `test:`.
    pub(in crate::agent) fn texts<'a>(messages: impl IntoIterator<Item = &'a Sent>) -> Vec<String> {
        user_texts(messages)
            .into_iter()
            .filter(|text| text.starts_with("test:"))
            .collect()
    }

    fn user_texts<'a>(messages: impl IntoIterator<Item = &'a Sent>) -> Vec<String> {
        let blocks = messages.into_iter().flat_map(|message| match message {
            Sent::User(blocks) => blocks.as_slice(),
            _ => &[],
        });
        blocks
            .filter_map(|block| match block {
                SentPart::Text { text } => Some(text.clone()),
                _ => None,
            })
            .collect()
    }

    /// The fixture's prompts the model is told were sent before its last reply.
    fn noted<'a>(messages: impl IntoIterator<Item = &'a Sent>) -> Vec<String> {
        const NOTE: &str = "The message below was sent before your last reply.";
        let noted = messages.into_iter().filter_map(|message| match message {
            Sent::User(parts) => match parts.as_slice() {
                [
                    SentPart::Runtime { text: note },
                    SentPart::Text { text },
                    ..,
                ] if note == NOTE => Some(text.clone()),
                _ => None,
            },
            _ => None,
        });
        noted.collect()
    }

    /// Committed history as a provider would receive it.
    fn committed(records: &[Arc<EventRecord>]) -> Vec<Sent> {
        events!(records, SessionEvent::MessageCommitted { message } => crate::agent::tests::sent(message))
    }

    pub(in crate::agent) fn model_changes(records: &[Arc<EventRecord>]) -> Vec<String> {
        events!(records, SessionEvent::ModelChanged { profile, .. } => profile.name.to_string())
    }

    pub(in crate::agent) async fn stop(session: &SessionHandle) {
        bounded(session.shutdown()).await.unwrap();
    }

    /// Parent input reaches the model as user text; the fixture's own prompts are
    /// the `test:` ones, so every other user text is parent input.
    pub(in crate::agent) fn parent_inputs<'a>(
        messages: impl IntoIterator<Item = &'a Sent>,
    ) -> Vec<String> {
        user_texts(messages)
            .into_iter()
            .filter(|text| !text.starts_with("test:"))
            .collect()
    }

    pub(in crate::agent) fn queued(
        text: &str,
        attachments: Vec<skyhook_media::Attachment>,
        model: Option<&str>,
    ) -> Queued {
        Queued {
            text: text.into(),
            attachments,
            choice: model.map(|name| name.parse::<ModelRef>().unwrap().into()),
            mode: None,
        }
    }

    #[tokio::test]
    async fn an_idle_batch_starts_one_turn_with_every_input() {
        let (_root, tracking, session) = start(false).await;
        let inputs = vec![
            queued("test:first", vec![], None),
            queued("test:last", vec![], None),
        ];
        enqueue_batch(&session, inputs).await;
        let request = tracking.request(0).await;
        assert_eq!(texts(request.messages()), ["test:first", "test:last"]);
        tracking.release(0);
        stop(&session).await;
        assert_eq!(count(&tracking), 1);
    }

    /// Only earlier batches reach the next request. An edit holds the entire
    /// batch that contains it, including arrivals behind it, until released. The
    /// next request then carries what the edit saved, or nothing of a removed row.
    /// Each message the root replied past is told as sent before that reply, but for
    /// one an edit replaced since, and the journal replays the request the same.
    #[tokio::test]
    async fn editing_holds_its_batch_and_later_arrivals_in_order() {
        for remove in [false, true] {
            let (_root, tracking, session) = start(false).await;
            enqueue_batch(&session, vec![queued("test:first", vec![], None)]).await;
            tracking.request(0).await;
            enqueue_batch(&session, vec![queued("test:ahead", vec![], None)]).await;
            let batch = vec![
                queued("test:partner", vec![], None),
                queued("test:original", vec![], Some("queue-test/second")),
            ];
            let ids = bounded(enqueue_prompts(&session, batch)).await.unwrap();
            let editor = super::QueueEditor::default();
            let mut edited = bounded(session.edit_row(ids[1], editor.clone()))
                .await
                .unwrap();
            enqueue_batch(&session, vec![queued("test:later", vec![], None)]).await;
            tracking.release(0);
            let request = tracking.request(1).await;
            assert_eq!(texts(request.messages()), ["test:first", "test:ahead"]);
            tracking.release(1);
            activity_is(&session, &session.root, |state| {
                matches!(state, skyhook_display::session::AgentActivity::Idle)
            })
            .await;
            assert_eq!(count(&tracking), 2);
            edited.text = "test:edited".into();
            let mut expected = vec!["test:first", "test:ahead", "test:partner"];
            let (end, models) = if remove {
                (EditEnd::Remove, vec![])
            } else {
                expected.push("test:edited");
                (EditEnd::Save(edited), vec!["queue-test/second"])
            };
            expected.push("test:later");
            bounded(session.finish_edit(ids[1], editor, end))
                .await
                .unwrap();
            let request = tracking.request(2).await;
            assert_eq!(texts(request.messages()), expected);
            assert_eq!(
                noted(request.messages()),
                ["test:ahead", "test:partner", "test:later"]
            );
            let records = session.store().records();
            assert_eq!(model_changes(&records), models);
            let requested = |record: &&Arc<EventRecord>| {
                matches!(record.event, SessionEvent::ModelRequested { .. })
            };
            let last = records.iter().rfind(requested).unwrap().sequence.request();
            let replayed = session.store().reconstruct_model_request(last).await;
            assert_eq!(replayed.unwrap().1, request);
            tracking.release(2);
            stop(&session).await;
        }
    }

    #[tokio::test]
    async fn an_interrupt_during_an_idle_edit_outlasts_the_editor() {
        for continue_first in [false, true] {
            let (_root, tracking, session) = start(false).await;
            let initial = spawn_prompt(&session, "test:first");
            tracking.request(0).await;
            let queued = vec![queued("test:next", vec![], Some("queue-test/second"))];
            let ids = bounded(enqueue_prompts(&session, queued)).await.unwrap();
            let editor = super::QueueEditor::default();
            bounded(session.edit_row(ids[0], editor.clone()))
                .await
                .unwrap();
            tracking.release(0);
            bounded(initial).await.unwrap().unwrap();
            activity_is(&session, &session.root, |state| {
                matches!(state, skyhook_display::session::AgentActivity::Idle)
            })
            .await;
            assert_eq!(bounded(session.interrupt()).await, 1);
            if !continue_first {
                session.leave_edits(editor.clone());
                until_held(&session, &["test:next"]).await;
                assert_eq!(count(&tracking), 1);
            }
            let choice = "queue-test/third".parse::<ModelRef>().unwrap().into();
            let options = session.selection(Some(&choice), None).unwrap();
            let taken = bounded(session.continuation(options, None)).await.unwrap();
            assert!(!taken.is_empty());
            assert_eq!(taken.answer.is_none(), continue_first);
            if continue_first {
                assert_eq!(turn(&session, &session.root), Turn::Idle);
                session.leave_edits(editor);
            }
            let request = tracking.pass(1).await;
            assert_eq!(texts(request.messages()), ["test:first", "test:next"]);
            assert_eq!(request.model.as_str(), "third-model");
            if let Some(answer) = taken.answer {
                bounded(answer).await.unwrap().unwrap();
            }
            stop(&session).await;
        }
    }

    #[tokio::test]
    async fn a_stopped_turn_continues_without_the_edited_submission() {
        let (_root, tracking, session) = start(false).await;
        let initial = spawn_prompt(&session, "test:initial");
        tracking.request(0).await;
        let image = queued("test:image", vec![unsupported().await], None);
        let ids = bounded(enqueue_prompts(&session, vec![image]))
            .await
            .unwrap();
        let editor = super::QueueEditor::default();
        bounded(session.edit_row(ids[0], editor.clone()))
            .await
            .unwrap();
        assert_eq!(session.interrupt().await, 1);
        assert!(bounded(initial).await.unwrap().is_err());
        let choice = "queue-test/blind".parse::<ModelRef>().unwrap().into();
        let options = session.selection(Some(&choice), None).unwrap();
        let taken = bounded(session.continuation(options, None)).await.unwrap();
        let continued = taken.answer.unwrap();
        let request = tracking.pass(1).await;
        assert_eq!(texts(request.messages()), ["test:initial"]);
        assert_eq!(request.model.as_str(), "blind-model");
        assert_eq!(bounded(continued).await.unwrap().unwrap(), "answer-1");
        let edited = queued("test:edited", vec![], None);
        bounded(session.finish_edit(ids[0], editor, EditEnd::Save(edited)))
            .await
            .unwrap();
        let request = tracking.request(2).await;
        assert_eq!(texts(request.messages()), ["test:initial", "test:edited"]);
        stop(&session).await;
    }

    /// At both boundaries, withdraw the incompatible row before the stop,
    /// withdraw everything after it, or retry the whole batch on another model.
    /// Only a mid-tool refusal leaves a turn to continue without the batch.
    #[tokio::test]
    async fn fifo_withdrawal_and_retry_at_every_response_boundary() {
        enum Withdraw {
            Before,
            After,
            Never,
        }
        let one = crate::tests::png(b"one").await;
        let two = crate::tests::png(b"two").await;
        let image = |image| vec![skyhook_media::Attachment::Image { file: None, image }];
        for tool in [false, true] {
            for withdraw_at in [Withdraw::Before, Withdraw::After, Withdraw::Never] {
                let (_root, tracking, session) = start(tool).await;
                let turn = spawn_prompt(&session, "test:initial");
                tracking.request(0).await;
                let first = queued("test:one", image(one.clone()), Some("queue-test/second"));
                let second = queued("test:two", image(two.clone()), Some("queue-test/third"));
                let blind = queued("test:blind", vec![], Some("queue-test/blind"));
                let last = queued("test:last", vec![], None);
                enqueue_batch(&session, vec![first, second]).await;
                enqueue_batch(&session, vec![blind, last]).await;

                let mut rows = vec!["test:one", "test:two", "test:blind", "test:last"];
                let (answer, model) = if matches!(withdraw_at, Withdraw::Before) {
                    assert!(withdraw(&session, rows.remove(2)).await);
                    assert!(!withdraw(&session, "test:blind").await);
                    tracking.release(0);
                    (turn, "third")
                } else {
                    tracking.release(0);
                    let ended = bounded(turn).await.unwrap();
                    if tool {
                        assert_matches!(ended, Err(HarnessError::ImagesUnsupported(_)));
                    } else {
                        assert_eq!(ended.unwrap(), "answer-0");
                    }
                    until_held(&session, &rows).await;
                    let records = session.store().records();
                    assert_eq!(failures(&records).len(), 1);
                    assert_eq!(texts(&committed(&records)), ["test:initial"]);
                    assert!(model_changes(&records).is_empty());
                    if matches!(withdraw_at, Withdraw::After) {
                        for text in rows.drain(..) {
                            assert!(withdraw(&session, text).await);
                        }
                        if !tool {
                            assert_eq!(bounded(continue_turn(&session)).await.unwrap(), "");
                            stop(&session).await;
                            assert_eq!(count(&tracking), 1);
                            continue;
                        }
                    }
                    (retry(&session, "queue-test/second"), "second")
                };
                let next = tracking.pass(1).await;
                assert_eq!(next.messages().any(todo_finished), tool);
                assert_eq!(next.model.as_str(), format!("{model}-model"));
                // Only the answer is a reply the rows were sent before, not the call.
                let replied_past = if tool { &[][..] } else { &rows[..] };
                assert_eq!(noted(next.messages()), replied_past);
                let images = next
                    .images()
                    .map(|image| next.blobs.get(&image.blob).unwrap());
                let expected = if rows.is_empty() {
                    vec![]
                } else {
                    vec![one.bytes(), two.bytes()]
                };
                assert_eq!(images.collect::<Vec<_>>(), expected);
                rows.insert(0, "test:initial");
                assert_eq!(texts(next.messages()), rows);
                assert_eq!(bounded(answer).await.unwrap().unwrap(), "answer-1");
                stop(&session).await;
                let records = session.store().records();
                assert_eq!(texts(&committed(&records)), rows);
                assert_eq!(model_changes(&records), [format!("queue-test/{model}")]);
                assert_eq!(count(&tracking), 2);
            }
        }
    }

    /// The retry either takes the whole held batch under another model,
    /// or takes only the unnamed row once the incompatible row is withdrawn.
    #[tokio::test]
    async fn a_refused_idle_batch_fails_its_turn_and_is_held_through_refused_continues() {
        let held = ["test:refused", "test:joined"];
        for take_back in [false, true] {
            let (_root, tracking, session) = start(false).await;
            held_image(&session, held[0]).await;
            enqueue_seen(&session, vec![queued(held[1], vec![], None)], 0).await;
            let before = session.store().applied();
            let bare = bounded(continue_turn(&session)).await;
            assert_matches!(bare, Err(HarnessError::ImagesUnsupported(_)));
            let again = bounded(retry(&session, "queue-test/blind")).await.unwrap();
            assert_matches!(again, Err(HarnessError::ImagesUnsupported(_)));
            assert_eq!(session.store().applied(), before);
            assert_eq!(count(&tracking), 0);
            until_held(&session, &held).await;
            let (continued, expected, model) = if take_back {
                assert!(withdraw(&session, held[0]).await);
                (spawn_continue(&session), &held[1..], "first-model")
            } else {
                let continued = retry(&session, "queue-test/second");
                // Once the selection is journaled nothing it took is withdrawable.
                let changed = |records: &[Arc<EventRecord>]| {
                    records
                        .iter()
                        .any(|record| matches!(record.event, SessionEvent::ModelChanged { .. }))
                        .then_some(())
                };
                let store = session.store();
                let selected = crate::session::tests::on_records(store, &session.root, changed);
                bounded(store.until(selected)).await.unwrap();
                for text in held {
                    assert!(!withdraw(&session, text).await);
                }
                (continued, &held[..], "second-model")
            };
            let request = tracking.pass(0).await;
            assert_eq!(request.model.as_str(), model);
            assert_eq!(texts(request.messages()).as_slice(), expected);
            assert_eq!(bounded(continued).await.unwrap().unwrap(), "answer-0");
            assert_eq!(turn(&session, &session.root), Turn::Idle);
            stop(&session).await;
            let records = session.store().records();
            assert_eq!(model_changes(&records).is_empty(), take_back);
            let failures = failures(&records);
            assert_matches!(&failures[..], [failure] if failure.contains("does not support image inputs"));
        }
    }

    /// A `continue` with nothing to resume changes nothing, though it selects a
    /// model.
    #[tokio::test]
    async fn a_continue_with_nothing_to_resume_changes_nothing() {
        let (_root, tracking, session) = start(false).await;
        let prompted = spawn_prompt(&session, "test:answered");
        tracking.request(0).await;
        tracking.release(0);
        assert_eq!(bounded(prompted).await.unwrap().unwrap(), "answer-0");
        let before = session.store().applied();
        let third = session.selection(
            Some(&"queue-test/third".parse::<ModelRef>().unwrap().into()),
            None,
        );
        let idle = bounded(continue_turn_with(&session, third.unwrap())).await;
        assert!(idle.unwrap().is_empty());
        assert!(model_changes(&session.store().records()).is_empty());
        assert_eq!(session.store().applied(), before);
        stop(&session).await;
    }

    /// Once a held batch is withdrawn, or removed from its edit, the root rests at
    /// once, and new input runs on its own.
    #[tokio::test]
    async fn a_withdrawn_held_batch_rests_its_root_for_new_input_alone() {
        for edited in [false, true] {
            let (_root, tracking, session) = start(false).await;
            let many = crate::tests::over_limit_images().await;
            let many = queued("test:many-images", many, Some("queue-test/third"));
            let ids = bounded(enqueue_prompts(&session, vec![many]))
                .await
                .unwrap();
            until_held(&session, &["test:many-images"]).await;
            let before = session.store().applied();
            let bare = bounded(continue_turn(&session)).await;
            assert_matches!(bare, Err(HarnessError::ImageLimit));
            assert!(model_changes(&session.store().records()).is_empty());
            assert_eq!(session.store().applied(), before);
            if edited {
                let editor = super::QueueEditor::default();
                bounded(session.edit_row(ids[0], editor.clone()))
                    .await
                    .unwrap();
                bounded(session.finish_edit(ids[0], editor, EditEnd::Remove))
                    .await
                    .unwrap();
            } else {
                assert!(withdraw(&session, "test:many-images").await);
            }
            assert_eq!(turn(&session, &session.root), Turn::Idle);
            enqueue_batch(&session, vec![queued("test:next", vec![], None)]).await;
            let request = tracking.request(0).await;
            assert_eq!(texts(request.messages()), ["test:next"]);
            tracking.release(0);
            stop(&session).await;
            assert_eq!(
                failures(&session.store().records()),
                [HarnessError::ImageLimit.to_string()]
            );
            assert_eq!(count(&tracking), 1);
        }
    }

    /// A `continue` is a turn from the moment the root takes it: a second
    /// `continue` while it prepares leaves the root alone, and once that
    /// preparation fails the batch is held again with nothing journaled.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_continue_while_another_prepares_leaves_its_batch_held() {
        let (_root, tracking, session, gate) = gated(false).await;
        held_image(&session, "test:image").await;
        let before = session.store().applied();
        let preparing = retry(&session, "gate/gated");
        gate.opening().await;
        assert_eq!(bounded(continue_turn(&session)).await.unwrap(), "");
        assert_eq!(turn(&session, &session.root), Turn::Busy);
        gate.open(false);
        let refused = bounded(preparing).await.unwrap();
        assert!(
            matches!(refused, Err(HarnessError::Provider(_))),
            "{refused:?}"
        );
        until_held(&session, &["test:image"]).await;
        assert_eq!(session.store().applied(), before);
        let continued = retry(&session, "queue-test/second");
        assert_eq!(tracking.request(0).await.model.as_str(), "second-model");
        tracking.release(0);
        assert_eq!(bounded(continued).await.unwrap().unwrap(), "answer-0");
        stop(&session).await;
    }

    /// An interrupt that reaches a `continue` before the root takes it stops it:
    /// nothing is journaled or requested, and the batch waits for the next
    /// `continue`. One that lands while the `continue` prepares is
    /// `a_continue_waits_for_a_stopped_continue_to_unwind`'s.
    #[tokio::test]
    async fn an_interrupt_before_the_root_takes_a_continue_stops_it() {
        let (_root, tracking, session) = start(false).await;
        held_image(&session, "test:image").await;
        let before = session.store().applied();
        let (runtime, root) = (session.runtime.clone(), session.root.clone());
        let (taken, refused) = oneshot::channel();
        let interrupt = move |state: &mut CoreState| {
            agents::claim_root(state, &root, Selection::default(), taken, &mut None);
            runtime.stop_turns(state, &root)
        };
        assert_eq!(bounded(session.runtime.store.live(interrupt)).await, 1);
        let refused = bounded(refused).await.unwrap();
        assert_matches!(refused, Err(HarnessError::Interrupted));
        until_held(&session, &["test:image"]).await;
        assert_eq!(session.store().applied(), before);
        let continued = retry(&session, "queue-test/second");
        let request = tracking.request(0).await;
        assert_eq!(request.model.as_str(), "second-model");
        assert_eq!(texts(request.messages()), ["test:image"]);
        tracking.release(0);
        assert_eq!(bounded(continued).await.unwrap().unwrap(), "answer-0");
        stop(&session).await;
    }

    /// A `continue` behind one an interrupt stopped while it prepared waits for
    /// that one to unwind, however its preparation ends: the stopped one
    /// commits nothing and holds its batch again, which the next commits under
    /// its own selection.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_continue_waits_for_a_stopped_continue_to_unwind() {
        for opens in [true, false] {
            continue_behind_a_stopped_continue(opens).await;
        }
    }

    async fn continue_behind_a_stopped_continue(opens: bool) {
        let (_root, tracking, session, gate) = gated(true).await;
        let initial = spawn_prompt(&session, "test:initial");
        tracking.request(0).await;
        let blind = Some("queue-test/blind");
        let image = queued("test:image", vec![unsupported().await], blind);
        enqueue_batch(&session, vec![image]).await;
        tracking.release(0);
        let failed = bounded(initial).await.unwrap();
        assert!(
            matches!(failed, Err(HarnessError::ImagesUnsupported(_))),
            "{failed:?}"
        );
        until_held(&session, &["test:image"]).await;
        let before = session.store().applied();

        let stopped = retry(&session, "gate/gated");
        gate.opening().await;
        assert_eq!(bounded(session.interrupt()).await, 1);
        let root = Key::Agent(session.root.clone());
        let reading = |root| {
            session
                .runtime
                .store
                .read(|state| state.waits_reading(root))
        };
        let waits = reading(&root);
        let next = retry(&session, "queue-test/second");
        // Until the stopped one unwinds, the next neither claims the root nor
        // journals anything.
        bounded(async {
            while reading(&root) == waits && turn(&session, &session.root) == Turn::Stopping {
                tokio::task::yield_now().await;
            }
        })
        .await;
        assert_eq!(turn(&session, &session.root), Turn::Stopping);
        assert_eq!(session.store().applied(), before);
        gate.open(opens);

        let stopped = bounded(stopped).await.unwrap();
        assert!(stopped.is_err(), "{stopped:?}");
        let request = tracking.request(1).await;
        assert_eq!(request.model.as_str(), "second-model");
        assert_eq!(texts(request.messages()), ["test:initial", "test:image"]);
        tracking.release(1);
        assert_eq!(bounded(next).await.unwrap().unwrap(), "answer-1");
        assert_eq!(
            model_changes(&session.store().records()),
            ["queue-test/second"]
        );
        stop(&session).await;
    }

    /// Queue `text` with an image the text-only "blind" refuses, and wait until
    /// the root's failed turn holds it.
    async fn held_image(session: &SessionHandle, text: &'static str) {
        let blind = Some("queue-test/blind");
        let image = queued(text, vec![unsupported().await], blind);
        enqueue_batch(session, vec![image]).await;
        until_held(session, &[text]).await;
    }

    /// Once a stop of the root holds the rows that say `held`, and nothing else.
    pub(in crate::agent) async fn until_held(session: &SessionHandle, held: &[&str]) {
        let root = session.root.clone();
        let expected: Vec<String> = held.iter().map(|row| (*row).to_owned()).collect();
        found(session, [Key::Agent(root.clone())], move |state| {
            (state.agents.held(&root)? == expected).then_some(())
        })
        .await;
    }

    /// What a stop of the root holds, once one does.
    pub(in crate::agent) fn held(session: &SessionHandle) -> Option<Vec<String>> {
        session
            .store()
            .read(|state| state.agents.held(&session.root))
    }

    /// A bare `continue` from a task.
    fn spawn_continue(
        session: &Arc<SessionHandle>,
    ) -> tokio::task::JoinHandle<Result<String, HarnessError>> {
        let session = session.clone();
        tokio::spawn(async move { continue_turn(&session).await })
    }

    /// Opens a provider context only once the test lets it, holding a
    /// `continue` that selects its model while it prepares.
    struct Gate {
        script: Arc<Script>,
        opening: tokio::sync::Semaphore,
        opens: tokio::sync::Mutex<tokio::sync::mpsc::UnboundedReceiver<bool>>,
        open: tokio::sync::mpsc::UnboundedSender<bool>,
    }

    impl Gate {
        /// Once a context has begun to open.
        async fn opening(&self) {
            bounded(self.opening.acquire()).await.unwrap().forget();
        }

        /// Let the opening context through, or fail it.
        fn open(&self, opens: bool) {
            self.open.send(opens).unwrap();
        }
    }

    impl crate::provider::Provider for Gate {
        fn open_context(
            &self,
            context: skyhook_display::provider::protocol::ContextId,
        ) -> Result<
            Box<dyn crate::provider::ProviderContext>,
            skyhook_display::provider::ProviderError,
        > {
            self.opening.add_permits(1);
            // Opening a context is synchronous: the worker hands its other tasks
            // on while it waits for the test.
            let opens = async { self.opens.lock().await.recv().await };
            let opens = tokio::task::block_in_place(|| {
                tokio::runtime::Handle::current().block_on(bounded(opens))
            });
            match opens {
                Some(true) => self.script.open_context(context),
                _ => {
                    Err(skyhook_display::provider::ProviderErrorKind::Protocol.error("not opened"))
                }
            }
        }
    }

    type Gated = (
        tempfile::TempDir,
        Arc<Script>,
        Arc<SessionHandle>,
        Arc<Gate>,
    );

    /// The same session with its provider opening under the test's control.
    async fn gated(first_calls_tool: bool) -> Gated {
        let first = if first_calls_tool {
            let todo = ToolCall::new("queue-todo", "todo", json!({"items": []})).unwrap();
            response(vec![AssistantItem::tool_call("queue-todo", 0, todo)])
        } else {
            answer(0)
        };
        start_with(Step::new(first)).await
    }

    async fn start_with(first: Step) -> Gated {
        let root = tempfile::tempdir().unwrap();
        let steps = [first.gated(), Step::new(answer(1)).gated()];
        let steps = steps
            .into_iter()
            .chain((2..6).map(|index| Step::new(answer(index))));
        let tracking = Script::new(steps, &Default::default());
        let (open, opens) = tokio::sync::mpsc::unbounded_channel();
        let gate = Arc::new(Gate {
            script: tracking.clone(),
            opening: tokio::sync::Semaphore::new(0),
            opens: tokio::sync::Mutex::new(opens),
            open,
        });
        let profile = |model: &str| crate::tests::profile(model, true);
        let blind = ModelProfile {
            supports_images: false,
            ..profile("blind-model")
        };
        let sessions = root.path().join("sessions");
        let workspace = crate::agent::Root::Local(root.path().into());
        let profiles = [
            ("first", profile("first-model")),
            ("second", profile("second-model")),
            ("third", profile("third-model")),
            ("blind", blind),
        ];
        let mut models = models("queue-test", tracking.clone(), profiles);
        models.extend(super::super::tests::models(
            "gate",
            gate.clone(),
            [("gated", profile("gated-model"))],
        ));
        let first: ModelRef = "queue-test/first".parse().unwrap();
        let harness = Harness::new(HarnessConfig {
            coalescing: inbox::Coalescing::NONE,
            ..HarnessConfig::new(workspace, sessions, "test".parse().unwrap(), models, first)
        });
        let harness = harness.await.unwrap();
        let session = Arc::new(open_session(&harness).await);
        (root, tracking, session, gate)
    }

    /// A blocking row can be withdrawn independently. The refused prompt
    /// was not queued; its resubmission follows the surviving rows once.
    #[tokio::test]
    async fn a_direct_prompt_follows_what_the_root_holds() {
        let (_root, tracking, session) = start(false).await;
        held_image(&session, "test:refused").await;
        let held = queued("test:held", vec![], None);
        enqueue_seen(&session, vec![held], 0).await;
        let before = session.store().applied();
        let prompt = bounded(session.prompt("test:direct")).await;
        assert_matches!(prompt, Err(HarnessError::ImagesUnsupported(_)));
        assert_eq!(session.store().applied(), before);
        assert!(withdraw(&session, "test:refused").await);
        until_held(&session, &["test:held"]).await;
        let prompt = spawn_prompt(&session, "test:direct");
        let request = tracking.request(0).await;
        assert_eq!(texts(request.messages()), ["test:held", "test:direct"]);
        tracking.release(0);
        assert_eq!(bounded(prompt).await.unwrap().unwrap(), "answer-0");
        stop(&session).await;
    }

    /// Stopping during selection leaves the prompt in its original place,
    /// not ahead of the held image or behind new arrivals.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_interrupted_direct_batch_resumes_once_in_order() {
        let (_root, tracking, session, gate) = gated(false).await;
        held_image(&session, "test:image").await;
        let gated = "gate/gated".parse::<ModelRef>().unwrap().into();
        let options = session.selection(Some(&gated), None).unwrap();
        let direct = tokio::spawn({
            let session = session.clone();
            async move {
                session
                    .prompt_with_options("test:direct", vec![], options)
                    .await
            }
        });
        gate.opening().await;
        enqueue_batch(&session, vec![queued("test:later", vec![], None)]).await;
        assert_eq!(bounded(session.interrupt()).await, 1);
        gate.open(true);
        assert_matches!(
            bounded(direct).await.unwrap(),
            Err(HarnessError::Interrupted)
        );
        let ordered = ["test:image", "test:direct", "test:later"];
        until_held(&session, &ordered).await;
        assert!(committed(&session.store().records()).is_empty());
        let resumed = retry(&session, "queue-test/second");
        let request = tracking.pass(0).await;
        assert_eq!(texts(request.messages()), ordered);
        assert_eq!(request.images().count(), 1);
        assert_eq!(bounded(resumed).await.unwrap().unwrap(), "answer-0");
        assert_eq!(texts(&committed(&session.store().records())), ordered);
        stop(&session).await;
    }

    pub(in crate::agent) async fn unsupported() -> skyhook_media::Attachment {
        skyhook_media::Attachment::Image {
            file: None,
            image: crate::tests::png(b"unsupported").await,
        }
    }

    /// `continue` from a task, on `model`.
    pub(in crate::agent) fn retry(
        session: &Arc<SessionHandle>,
        model: &str,
    ) -> tokio::task::JoinHandle<Result<String, HarnessError>> {
        let options = session
            .selection(Some(&model.parse::<ModelRef>().unwrap().into()), None)
            .unwrap();
        let session = session.clone();
        tokio::spawn(async move {
            let outcome = continue_turn_with(&session, options).await?;
            Ok(outcome.answer.unwrap_or_default())
        })
    }

    /// The failures journaled for the session's turns.
    pub(in crate::agent) fn failures(records: &[Arc<EventRecord>]) -> Vec<String> {
        events!(records, SessionEvent::AgentFailed { failure } => failure.to_string())
    }

    /// A batch commits in one transaction: a journal that refuses its last
    /// message keeps every message, its attachments and the selection out.
    #[tokio::test]
    async fn a_batch_commits_its_selection_and_messages_together() {
        let (_root, tracking, session) = start(false).await;
        let rule = "BEFORE INSERT ON user_part WHEN NEW.text = 'test:last'";
        let store = &session.runtime.store;
        let _refused = crate::session::tests::refuse(store, rule);
        let notes = skyhook_media::Attachment::Text {
            file: None,
            content: "notes".into(),
        };
        let second = Some("queue-test/second");
        let first = queued("test:first", vec![notes], second);
        let over = skyhook_media::Attachment::Text {
            file: None,
            content: "x".repeat(skyhook_media::MAX_BLOB_BYTES as usize + 1),
        };
        let last = queued("test:last", vec![over], None);
        let refused = enqueue_prompts(&session, vec![first.clone(), last]);
        assert_matches!(
            bounded(refused).await,
            Err(HarnessError::TextAttachmentTooLarge)
        );
        assert!(
            session.store().observe().snapshot.activity[&session.root]
                .queued
                .is_empty()
        );
        let readable = skyhook_media::Attachment::Text {
            file: None,
            content: "x".repeat(skyhook_media::MAX_BLOB_BYTES as usize),
        };
        let inputs = vec![first, queued("test:last", vec![readable], None)];
        enqueue_batch(&session, inputs).await;
        // The refused write fails the journal, which ends every wait.
        let never = |_: &CoreState| None::<()>;
        let failed = crate::session::Wait::on([Key::Agent(session.root.clone())], never);
        let failed = bounded(store.until(failed)).await;
        assert_matches!(failed, Err(SessionError::JournalFailed(_)));
        assert_matches!(
            store.blob(skyhook_media::BlobRef::of(b"notes")).await,
            Err(SessionError::Blob {
                reason: crate::session::BlobError::Missing,
                ..
            })
        );
        let records = session.store().records();
        assert!(committed(&records).is_empty());
        assert!(model_changes(&records).is_empty());
        assert_eq!(count(&tracking), 0);
    }

    /// Input that reaches its commit once shutdown has begun is refused, not journaled.
    #[tokio::test]
    async fn input_reaching_its_commit_while_shutting_down_is_refused() {
        let (_root, tracking, session) = start(false).await;
        let turn = spawn_prompt(&session, "test:initial");
        tracking.request(0).await;
        let late = vec![queued("test:late", vec![], None)];
        enqueue_batch(&session, late).await;
        let store = &session.runtime.store;
        bounded(store.enter(Command::BeginShutdown)).await.unwrap();
        tracking.release(0);
        // The refusal leaves the answer standing; closing drops the batch it holds.
        assert_eq!(bounded(turn).await.unwrap().unwrap(), "answer-0");
        stop(&session).await;
        assert_eq!(
            texts(&committed(&session.store().records())),
            ["test:initial"]
        );
    }

    /// An interrupt or shutdown that lands before a batch is claimed, or while the
    /// claim commits, commits the batch whole or not at all, and nothing unclaimed.
    #[tokio::test]
    async fn interrupt_and_shutdown_commit_a_batch_whole_or_not_at_all() {
        for (shutdown, claimed) in [(false, false), (true, false), (false, true), (true, true)] {
            let (_root, tracking, session) = start(false).await;
            let turn = spawn_prompt(&session, "test:initial");
            tracking.request(0).await;
            let inputs = vec![
                queued("test:one", vec![], Some("queue-test/second")),
                queued("test:two", vec![], Some("queue-test/third")),
            ];
            enqueue_batch(&session, inputs).await;
            if claimed {
                tracking.release(0);
                // The claim precedes the commit's awaits: stop while it is in progress.
                let root = session.root.clone();
                let claimed = move |state: &CoreState| {
                    let queue = &state.agents.get(&root)?.queue;
                    queue
                        .iter()
                        .all(|row| matches!(row.state, super::State::Claimed))
                        .then_some(())
                };
                found(&session, [Key::Agent(session.root.clone())], claimed).await;
            }
            if !shutdown {
                session.interrupt().await;
            }
            stop(&session).await;
            let _ = bounded(turn).await.unwrap();
            let found = texts(&committed(&session.store().records()));
            match claimed {
                true => assert!(found.len() == 1 || found[1..] == ["test:one", "test:two"]),
                false => assert_eq!((&found[1..], count(&tracking)), (&[][..], 1)),
            }
        }
    }

    /// An interrupt holds what was queued behind the turn it stops, which every
    /// observer reads, for `continue`: one the held prompts would refuse is
    /// refused up front, and the next carries them where a re-sent queue would.
    #[tokio::test]
    async fn an_interrupt_holds_what_was_queued_for_continue() {
        let (_root, tracking, session) = start(false).await;
        let turn = spawn_prompt(&session, "test:p1");
        tracking.request(0).await;
        let rows = vec![
            queued("test:q2", vec![], None),
            queued("test:q3", vec![unsupported().await], None),
        ];
        enqueue_batch(&session, rows).await;
        assert_eq!(session.interrupt().await, 1);
        assert!(bounded(turn).await.unwrap().is_err());
        let held = ["test:q2", "test:q3"];
        until_held(&session, &held).await;
        let observed = &session.store().observe().snapshot.activity[&session.root];
        let observed_texts = observed.queued.iter().map(|row| row.text.as_str());
        assert!(observed.held && observed_texts.eq(held));
        let before = session.store().applied();
        let refused = bounded(retry(&session, "queue-test/blind")).await.unwrap();
        assert_matches!(refused, Err(HarnessError::ImagesUnsupported(_)));
        assert_eq!(session.store().applied(), before);
        until_held(&session, &held).await;
        let continued = spawn_continue(&session);
        let request = tracking.request(1).await;
        assert_eq!(texts(request.messages()), ["test:p1", "test:q2", "test:q3"]);
        tracking.release(1);
        assert_eq!(bounded(continued).await.unwrap().unwrap(), "answer-1");
        stop(&session).await;
    }

    /// A refused or interrupted attempt gives back the original row, ahead
    /// of what arrived during preparation. Neither takes the override.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn withdrawing_after_a_stopped_continue_returns_the_original_options() {
        for interrupt in [false, true] {
            let (_root, _tracking, session, gate) = gated(false).await;
            let image = queued(
                "test:image",
                vec![unsupported().await],
                Some("queue-test/blind"),
            );
            let original = image.choice.clone();
            let ids = bounded(enqueue_prompts(&session, vec![image]))
                .await
                .unwrap();
            until_held(&session, &["test:image"]).await;
            let gated = "gate/gated".parse::<ModelRef>().unwrap().into();
            let options = session
                .continuing(&gated, &crate::config::default_mode())
                .unwrap();
            let preparing = tokio::spawn({
                let session = session.clone();
                async move { session.continuation(options, None).await }
            });
            gate.opening().await;
            assert!(bounded(session.withdraw(ids[0])).await.is_none());
            let edit = session.edit_row(ids[0], super::QueueEditor::default());
            assert_matches!(bounded(edit).await, Err(skyhook_display::Refusal::RowTaken));
            let behind = queued("test:behind", vec![], None);
            enqueue_batch(&session, vec![behind]).await;
            if interrupt {
                assert_eq!(bounded(session.interrupt()).await, 1);
            }
            gate.open(interrupt);
            assert!(bounded(preparing).await.unwrap().is_err());
            until_held(&session, &["test:image", "test:behind"]).await;
            let withdrawn = bounded(session.withdraw(ids[0])).await.unwrap();
            assert_eq!(withdrawn.options.model, original);
            assert_eq!(withdrawn.options.mode, None);
            stop(&session).await;
        }
    }

    /// A viewer is past a stop exactly when its snapshot shows it: one that folded
    /// only a publication posted inside the stop's own step, ahead of the stop's,
    /// queues a row the root holds.
    #[tokio::test]
    async fn a_viewer_whose_snapshot_misses_the_stop_queues_a_held_row() {
        let (_root, tracking, session) = start(false).await;
        let turn = spawn_prompt(&session, "test:p1");
        tracking.request(0).await;
        let (runtime, root) = (session.runtime.clone(), session.root.clone());
        let interrupt = move |state: &mut CoreState| {
            runtime.stop_turns(state, &root);
            let agent = root.clone();
            runtime.store.post(RuntimeEvent::TurnCompleted { agent });
            runtime.store.revision()
        };
        let seen = bounded(session.runtime.store.live(interrupt)).await;
        assert!(bounded(turn).await.unwrap().is_err());
        let row = queued("test:late", vec![], None);
        enqueue_seen(&session, vec![row], seen).await;
        until_held(&session, &["test:late"]).await;
        assert_eq!(count(&tracking), 1);
        stop(&session).await;
    }

    /// Every stop is seen afresh: a viewer that had seen a stop a `continue` then took
    /// on, but not the stop after it, queues a row the root holds.
    #[tokio::test]
    async fn a_viewer_that_saw_only_an_earlier_stop_queues_a_held_row() {
        let (_root, tracking, session) = start(false).await;
        let turn = spawn_prompt(&session, "test:p1");
        tracking.request(0).await;
        assert_eq!(bounded(session.interrupt()).await, 1);
        assert!(bounded(turn).await.unwrap().is_err());
        let seen = session.store().revision();
        let continued = spawn_continue(&session);
        tracking.request(1).await;
        assert_eq!(bounded(session.interrupt()).await, 1);
        assert!(bounded(continued).await.unwrap().is_err());
        let row = queued("test:late", vec![], None);
        enqueue_seen(&session, vec![row], seen).await;
        until_held(&session, &["test:late"]).await;
        assert_eq!(count(&tracking), 2);
        stop(&session).await;
    }

    /// A turn that fails holds what was queued behind it, and what is queued
    /// once it has failed, without starting a turn: `continue` carries both.
    #[tokio::test]
    async fn a_failed_turn_holds_what_is_queued_behind_and_after_it() {
        let rejected =
            skyhook_display::provider::ProviderErrorKind::Authentication.error("rejected");
        let (_root, tracking, session, _) = start_with(Step::fail(rejected)).await;
        let turn = spawn_prompt(&session, "test:p1");
        tracking.request(0).await;
        let behind = queued("test:behind", vec![], None);
        enqueue_batch(&session, vec![behind]).await;
        tracking.release(0);
        assert!(bounded(turn).await.unwrap().is_err());
        until_held(&session, &["test:behind"]).await;
        let after = queued("test:after", vec![], None);
        enqueue_seen(&session, vec![after], 0).await;
        until_held(&session, &["test:behind", "test:after"]).await;
        assert_eq!(count(&tracking), 1);
        let continued = spawn_continue(&session);
        let request = tracking.request(1).await;
        let sent = ["test:p1", "test:behind", "test:after"];
        assert_eq!(texts(request.messages()), sent);
        tracking.release(1);
        assert_eq!(bounded(continued).await.unwrap().unwrap(), "answer-1");
        stop(&session).await;
    }

    /// An interrupt makes a claimed row withdrawable as soon as the stop is
    /// observed. After a final response the answer stands, the row still held.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_row_claimed_as_the_stop_lands_can_be_taken_back_once_it_is_seen() {
        for tool in [false, true] {
            let (_root, tracking, session, gate) = gated(tool).await;
            let initial = spawn_prompt(&session, "test:initial");
            tracking.request(0).await;
            let row = queued("test:row", vec![], Some("gate/gated"));
            enqueue_batch(&session, vec![row]).await;
            tracking.release(0);
            gate.opening().await;
            assert!(!withdraw(&session, "test:row").await);
            assert_eq!(bounded(session.interrupt()).await, 1);
            if tool {
                let observed = session.store().observe().snapshot.activity;
                assert!(observed[&session.root].state.is_retryable());
                assert!(withdraw(&session, "test:row").await);
            }
            gate.open(true);
            let answer = bounded(initial).await.unwrap();
            if !tool {
                assert_eq!(answer.unwrap(), "answer-0");
                until_held(&session, &["test:row"]).await;
                assert_eq!(turn(&session, &session.root), Turn::Idle);
            }
            stop(&session).await;
            assert_eq!(
                texts(&committed(&session.store().records())),
                ["test:initial"]
            );
        }
    }

    /// Selection covers the whole batch, including history and images on
    /// either side of the redirect. No refusal releases the child.
    #[tokio::test]
    async fn a_direct_prompt_is_admitted_with_the_held_batch_before_redirecting() {
        let image = unsupported().await;
        let text = Some("test/test");
        let vision = Some("test/vision");
        #[derive(PartialEq)]
        enum ImageIn {
            History,
            Held,
            Direct,
        }
        // For each image position try (held, direct) choices on the same stop.
        // Every refusal must leave the child held for the final, valid redirect.
        let direct = [(vision, text), (None, text), (text, None), (vision, None)];
        let held_row = [(None, text), (text, vision)];
        let history = [(vision, text), (text, None), (text, vision)];
        for (at, choices) in [
            (ImageIn::Direct, direct.as_slice()),
            (ImageIn::Held, held_row.as_slice()),
            (ImageIn::History, history.as_slice()),
        ] {
            let root = tempfile::tempdir().unwrap();
            let child = json!({"prompt": "child task", "depth": 0});
            let delegate = Step::new(response(vec![tool_call(0, "agent-0", "agent", child)]));
            let steps = [
                delegate,
                Step::new(Vec::new()).midstream(),
                Step::new(answer(2)),
            ];
            let provider = Script::new(steps, &Requests::default());
            let profile = crate::tests::profile("vision-model", true);
            let mut config = serving(root.path(), provider.clone(), [("vision", profile)]);
            let look = mode_name("look");
            config
                .modes
                .modes
                .insert(look.clone(), mode(&[Capability::Read], None));
            let harness = Harness::new(config).await.unwrap();
            let session = open_session(&harness).await;
            let images = |position| Vec::from_iter((at == position).then(|| image.clone()));
            let delegate = queued("delegate", images(ImageIn::History), vision);
            enqueue_batch(&session, vec![delegate]).await;
            provider.request(1).await;
            root_waiting(&session).await;
            assert_eq!(session.interrupt().await, 2);
            for &(held_model, direct) in choices {
                let mut row = queued("test:held", images(ImageIn::Held), held_model);
                row.mode = Some(look.clone());
                enqueue_seen(&session, vec![row], 0).await;
                let before = session.store().applied();
                let choice = direct.map(|name| name.parse::<ModelRef>().unwrap().into());
                let override_mode = direct.is_none().then(crate::config::default_mode);
                let selection = session
                    .selection(choice.as_ref(), override_mode.as_ref())
                    .unwrap();
                let attachments = images(ImageIn::Direct);
                let prompt =
                    session.prompt_with_options("test:look", attachments, selection.clone());
                if direct.or(held_model) == vision {
                    assert_eq!(bounded(prompt).await.unwrap(), "answer-2");
                    let request = provider.request(2).await;
                    assert_eq!(texts(request.messages()), ["test:held", "test:look"]);
                    assert_eq!(request.images().count(), 1);
                    assert_eq!(request.model.as_str(), "vision-model");
                    assert_eq!(session.changes_mode(&look), override_mode.is_some());
                    continue;
                }
                assert_matches!(
                    bounded(prompt).await,
                    Err(HarnessError::ImagesUnsupported(_))
                );
                if at == ImageIn::History {
                    if direct == text {
                        let row = queued("new row", vec![], text);
                        let queued = bounded(enqueue_prompts(&session, vec![row])).await;
                        assert_matches!(queued, Err(HarnessError::ImagesUnsupported(_)));
                        let continued = bounded(session.continuation(selection, None)).await;
                        assert_matches!(continued, Err(HarnessError::ImagesUnsupported(_)));
                    } else {
                        let continued = bounded(continue_turn(&session)).await;
                        assert_matches!(continued, Err(HarnessError::ImagesUnsupported(_)));
                    }
                }
                assert_eq!(session.store().applied(), before);
                assert_eq!(turn(&session, &session.root), Turn::Held);
                assert_eq!(held(&session).unwrap(), ["test:held"]);
                assert!(withdraw(&session, "test:held").await);
            }
            stop(&session).await;
        }
    }

    /// A `continue` refused once it took the root on queues again whatever it
    /// claimed, whether or not a stop holds the root: a row another caller queued
    /// before the root's loop claimed it can be taken back. Held by nothing, it is
    /// the root's next boundary's to take, whose refusal holds it.
    #[tokio::test]
    async fn a_refused_continue_queues_again_what_it_claimed() {
        let (_root, tracking, session) = start(false).await;
        let answered = spawn_prompt(&session, "test:answered");
        tracking.request(0).await;
        tracking.release(0);
        assert_eq!(bounded(answered).await.unwrap().unwrap(), "answer-0");
        let blind = Some("queue-test/blind");
        let late = queued("test:late", vec![unsupported().await], blind);
        let options = session
            .selection(late.choice.as_ref(), late.mode.as_ref())
            .unwrap();
        let input = super::Input::prompt(late.text, late.attachments, options).unwrap();
        let (taken, refused) = oneshot::channel();
        let root = session.root.clone();
        // A reopened root, interrupted with nothing holding its queue, taken on.
        let land = move |state: &mut CoreState| {
            let facts = state.agents.get_mut(&root).unwrap();
            facts.set_turn(crate::agent::agents::INTERRUPTED);
            let resting = Box::new(facts.set_turn(Turn::Busy));
            let continuing = AgentCommand::Continue {
                resting,
                taken,
                accepted: None,
            };
            state.agents.send(&root, continuing);
            state.agents.queue(&root, vec![input]);
        };
        session.runtime.store.live(land).await;
        let refused = bounded(refused).await.unwrap();
        assert_matches!(refused, Err(HarnessError::ImagesUnsupported(_)));
        until_held(&session, &["test:late"]).await;
        assert!(withdraw(&session, "test:late").await);
        stop(&session).await;
    }
}
