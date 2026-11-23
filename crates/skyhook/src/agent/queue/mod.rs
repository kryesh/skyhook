//! The input each agent takes at its request boundaries: one list in its facts,
//! which its activity publishes and any viewer changes by row.

use super::selection::Adopting;
use super::{
    AgentContext, HarnessError, Selection, SessionHandle, SessionRuntime, Submitted, TurnContext,
};
use crate::session::CoreState;
use skyhook_display::agent::{RowId, Seen};
use skyhook_display::identity::AgentId;
use skyhook_display::session::{Message, UserPart};

#[derive(Debug, Default)]
pub(crate) struct QueuedPrompt {
    pub(crate) text: String,
    pub(crate) attachments: Vec<skyhook_media::Attachment>,
    pub(crate) options: Selection,
}

/// What a queued message says, which the boundary that takes it commits.
#[derive(Clone)]
pub(crate) struct Input {
    pub(crate) content: Vec<UserPart>,
    /// Checked and stored with the batch a request boundary takes it in.
    pub(crate) attachments: Vec<skyhook_media::Attachment>,
    pub(crate) options: Selection,
}

impl Input {
    pub(super) fn images(&self) -> bool {
        self.content.iter().any(UserPart::is_image)
            || (self.attachments.iter())
                .any(|attachment| matches!(attachment, skyhook_media::Attachment::Image { .. }))
    }

    pub(crate) fn model(&self) -> Option<skyhook_display::provider::model::ModelRef> {
        self.options.model.as_ref().map(|model| model.name.clone())
    }

    pub(crate) fn mode(&self) -> Option<skyhook_display::config::mode::ModeName> {
        self.options.mode.as_ref().map(|mode| mode.name.clone())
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

pub(super) struct Row {
    pub(super) id: RowId,
    pub(super) input: Input,
    /// A boundary is taking it: it commits, or a stop queues it again.
    pub(super) claimed: bool,
}

impl Row {
    pub(super) fn observed(&self) -> skyhook_display::session::QueuedRow {
        skyhook_display::session::QueuedRow {
            id: self.id,
            text: self.input.text(),
            attachments: self.input.attachments.len(),
            model: self.input.model(),
            mode: self.input.mode(),
            claimed: self.claimed,
        }
    }
}

impl SessionHandle {
    /// Queue the prompts in order for the next request boundary, from a caller that had
    /// `seen` what it did of the session. Everything queued when a boundary takes it is
    /// one submission, checked and committed whole or not at all. While a stop holds
    /// the root's queue, prompts from a caller that had not seen the stop wait with it;
    /// from one that had, they are a new prompt, refused whole where the session would
    /// refuse it with what it holds. Refused too where the session cannot run, or its
    /// root's model is gone and no prompt names another. Returns the rows they are
    /// queued as: none for no prompts, which are no new prompt and change nothing.
    pub(crate) async fn enqueue_prompts(
        &self,
        prompts: Vec<QueuedPrompt>,
        seen: Seen,
    ) -> Result<Vec<RowId>, HarnessError> {
        if prompts.is_empty() {
            return Ok(Vec::new());
        }
        self.resume_work().await?;
        self.running().await?;
        let root = self.runtime.root_model();
        let named = prompts.iter().any(|prompt| prompt.options.model.is_some());
        if !named && !self.runtime.harness.models.contains_key(&root) {
            return Err(HarnessError::UnknownModel(root));
        }
        let inputs = prompts.into_iter().map(|prompt| Input {
            content: vec![UserPart::Text { text: prompt.text }],
            attachments: prompt.attachments,
            options: prompt.options,
        });
        let inputs = inputs.collect();
        // Queued with the releases, so the turn the root's held wait returns to
        // finds the batch at its next request boundary.
        let queued = Submitted::Queued { inputs, seen };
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

impl SessionRuntime {
    /// What `inputs` commit under as one submission: what `over` names, else the last
    /// model and mode an input names; refused as the session takes no message one of
    /// them carries.
    pub(super) fn resolve<'a>(
        &self,
        inputs: impl DoubleEndedIterator<Item = &'a Input> + Clone,
        over: Selection,
    ) -> Result<Selection, HarnessError> {
        for input in inputs.clone() {
            self.admit_message(&input.attachments, &input.options)?;
        }
        let named = || inputs.clone().rev().map(|input| &input.options);
        Ok(Selection {
            model: (over.model).or_else(|| named().find_map(|options| options.model.clone())),
            mode: (over.mode).or_else(|| named().find_map(|options| options.mode.clone())),
        })
    }

    /// Why `agent` cannot take `ahead`, what its stop holds, then `more`, under
    /// `over`, found before anything is journaled or restarts: as a boundary would
    /// refuse it, or as the profile or the mode the selection names, or else the
    /// model chosen for it that none of these supersedes, cannot take it.
    /// `ahead` runs first, under its own selection, and the rest then join its
    /// first request under the selection that boundary resolves.
    pub(super) fn admits_held(
        &self,
        state: &CoreState,
        agent: &AgentId,
        (ahead, more): (Option<&Input>, &[Input]),
        over: &Selection,
    ) -> Result<(), HarnessError> {
        let held = state
            .agents
            .get(agent)
            .filter(|_| state.agents.holding(agent));
        let (Some(held), Some(contract)) = (held, state.contracts.get(agent)) else {
            return Ok(());
        };
        // The model chosen for the agent, as what is submitted leaves it once sent.
        let mut chosen = held.chosen.clone();
        let submitted = ahead.into_iter().chain(more).map(|input| &input.options);
        submitted
            .chain([over])
            .for_each(|selection| chosen.submitted(selection));
        let held = held.queue.iter().map(|row| &row.input);
        let ahead = ahead.map(|ahead| (vec![ahead], Selection::default()));
        let rest = (held.chain(more).collect::<Vec<_>>(), over.clone());
        let (mut profile, mut mode) = (contract.profile.clone(), contract.mode.clone());
        let mut holds = false;
        for (inputs, over) in ahead.into_iter().chain([rest]) {
            let selection = self.resolve(inputs.iter().copied(), over)?;
            let model = chosen.over(selection.model.map(|model| model.name));
            // What a stage commits stays in the context the stages after it run over.
            holds |= inputs.iter().any(|input| input.images());
            profile = self.profile_for(&profile, model.as_ref(), holds)?;
            let requested = selection.mode.map(|mode| mode.name);
            let name = self.root_mode(mode.as_ref(), requested);
            let facts = self.router.root().known_facts();
            let change = self.mode_change(agent, mode.as_ref(), &name, facts)?;
            mode = change.map(|change| change.mode).or(mode);
        }
        Ok(())
    }

    /// Consume, as one submission before a provider request, every input queued for the
    /// agent now: claim them, admit them, then [`take`](Self::take) them. Whether any
    /// committed: none when it claims nothing, or an interrupt stopped the turn first,
    /// which holds them again. A batch the session refuses fails the turn, which holds it.
    pub(super) async fn consume_queued(
        &self,
        turn: &mut TurnContext<'_>,
        context: &mut AgentContext,
    ) -> Result<bool, HarnessError> {
        let agent = turn.agent.clone();
        let taken = (self.store)
            .live(move |state| state.agents.claim(&agent))
            .await;
        if taken.is_empty() {
            return Ok(false);
        }
        let options = self.resolve(taken.iter(), Selection::default())?;
        match self.take(turn, context, options, &taken).await {
            Ok(()) => Ok(true),
            Err(HarnessError::Interrupted) => Ok(false),
            Err(error) => Err(error),
        }
    }

    /// What `input` says, then its attachments, once their blobs are stored: the
    /// content its message commits.
    pub(super) async fn content(&self, input: &Input) -> Result<Vec<UserPart>, HarnessError> {
        let mut content = input.content.clone();
        for attachment in &input.attachments {
            let attachment = self.store.store_attachment(attachment).await?;
            content.push(UserPart::Attachment { attachment });
        }
        Ok(content)
    }

    /// Select what `taken`, the inputs the agent claimed, commit under, then store
    /// their attachments and commit their messages with that selection in one
    /// transaction, which removes their rows.
    pub(super) async fn take(
        &self,
        turn: &mut TurnContext<'_>,
        context: &mut AgentContext,
        selection: Selection,
        taken: &[Input],
    ) -> Result<(), HarnessError> {
        let images = taken.iter().any(Input::images);
        let selected = self.select(turn, context, selection, images).await?;
        let mut messages = Vec::with_capacity(taken.len());
        for input in taken {
            messages.push(Message::User(self.content(input).await?));
        }
        let adopting = Adopting::Joins(messages);
        self.adopt(turn, context, selected, adopting).await
    }
}

#[cfg(test)]
pub(super) mod tests {
    use skyhook_display::agent::Seen;
    use std::{assert_matches, sync::Arc};

    use super::super::*;
    pub(super) use crate::agent::tests::{
        AssistantItem, Script, Step, bounded, enqueue_prompts, ephemeral_session, events, found,
        models, response, spawn_prompt, turn,
    };
    pub(super) use crate::agent::tests::{Sent, SentPart};
    use skyhook_display::session::UserPart;

    pub(in crate::agent) fn count(script: &Script) -> usize {
        script.requests.lock().unwrap().len()
    }

    /// A session on provider "queue-test" with models "first" (default), "second",
    /// "third" and the text-only "blind".
    pub(in crate::agent) async fn start(
        first_calls_tool: bool,
    ) -> (tempfile::TempDir, Arc<Script>, Arc<SessionHandle>) {
        let todo = ToolCall::new("queue-todo", "todo", json!({"items": []})).unwrap();
        let todo = response(vec![AssistantItem::tool_call("queue-todo", 0, todo)]);
        let first = if first_calls_tool { todo } else { answer(0) };
        start_with(Step::new(first)).await
    }

    /// Request `n` of the [`start`] session is answered `answer-n`.
    fn answer(index: usize) -> Vec<skyhook_display::provider::protocol::ResponseEvent> {
        let text = format!("answer-{index}");
        response(vec![AssistantItem::text("text/0", 0, text)])
    }

    /// The [`start`] session, its first request answered by `first`.
    async fn start_with(first: Step) -> (tempfile::TempDir, Arc<Script>, Arc<SessionHandle>) {
        let root = tempfile::tempdir().unwrap();
        // Only the first two responses are gated.
        let steps = [first.gated(), Step::new(answer(1)).gated()];
        let steps = steps
            .into_iter()
            .chain((2..6).map(|index| Step::new(answer(index))));
        let tracking = Script::new(steps, &Default::default());
        let profile = |model: &str| crate::tests::profile(model, true);
        let sessions = root.path().join("sessions");
        let workspace = crate::agent::Root::Local(root.path().into());
        let blind = ModelProfile {
            supports_images: false,
            ..profile("blind-model")
        };
        let profiles = [
            ("first", profile("first-model")),
            ("second", profile("second-model")),
            ("third", profile("third-model")),
            ("blind", blind),
        ];
        let models = models("queue-test", tracking.clone(), profiles);
        let first = "queue-test/first".parse().unwrap();
        let harness = Harness::new(HarnessConfig {
            coalescing: inbox::Coalescing::NONE,
            ..HarnessConfig::new(workspace, sessions, "test".parse().unwrap(), models, first)
        });
        let harness = harness.await.unwrap();
        let session = Arc::new(ephemeral_session(&harness).await);
        (root, tracking, session)
    }

    /// Whether a message carries the successful result of the first response's todo call.
    pub(in crate::agent) fn todo_finished(message: &Sent) -> bool {
        matches!(message, Sent::Tool(results)
            if results.iter().any(|result| result.call_id == "queue-todo" && !result.is_error))
    }

    /// Queue `inputs` for the root, as a caller that has seen everything so far.
    pub(in crate::agent) async fn enqueue_batch(
        session: &SessionHandle,
        inputs: Vec<QueuedPrompt>,
    ) {
        bounded(enqueue_prompts(session, inputs)).await.unwrap();
    }

    /// [`enqueue_batch`] from a viewer that had folded publication `seen`.
    async fn enqueue_seen(session: &SessionHandle, inputs: Vec<QueuedPrompt>, seen: u64) {
        bounded(session.enqueue_prompts(inputs, Seen::At(seen)))
            .await
            .unwrap();
    }

    /// Take back the root's row that says `text`: whether it was there to take.
    pub(in crate::agent) async fn withdraw(session: &SessionHandle, text: &str) -> bool {
        let (root, text) = (session.root.clone(), text.to_owned());
        let row = session.runtime.store.read(move |state| {
            let row = state.agents.get(&root)?.queue.iter();
            row.into_iter()
                .find(|row| row.input.text() == text)
                .map(|row| row.id)
        });
        match row {
            Some(row) => bounded(session.withdraw(row)).await.is_some(),
            None => false,
        }
    }

    // The provider gate prevents consumption. Waiting for the actual send also covers
    // asynchronous image loading/import, which merely polling once would not do.
    /// Until `count` commands and queued inputs wait for the root.
    pub(in crate::agent) async fn buffered(session: &SessionHandle, count: usize) {
        let (key, root) = (Key::Agent(session.root.clone()), session.root.clone());
        found(session, [key], move |state| {
            let facts = state.agents.get(&root)?;
            (facts.inbox.len() + facts.queue.len() == count).then_some(())
        })
        .await;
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

    /// Committed history as a provider would receive it.
    pub(in crate::agent) fn committed(session: &SessionHandle) -> Vec<Sent> {
        let records = session.runtime.store.records();
        events!(records, SessionEvent::MessageCommitted { message } => crate::agent::tests::sent(message))
    }

    pub(in crate::agent) fn model_changes(session: &SessionHandle) -> Vec<String> {
        let records = session.runtime.store.records();
        events!(records, SessionEvent::ModelChanged { profile } => profile.name.to_string())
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
        session: &SessionHandle,
        text: &str,
        attachments: Vec<skyhook_media::Attachment>,
        model: Option<&str>,
    ) -> QueuedPrompt {
        QueuedPrompt {
            text: text.into(),
            attachments,
            options: session
                .selection(model.map(|model| model.parse().unwrap()).as_ref(), None)
                .unwrap(),
        }
    }

    #[tokio::test]
    async fn an_idle_batch_starts_one_turn_with_every_input() {
        let (_root, tracking, session) = start(false).await;
        let inputs = vec![
            queued(&session, "test:first", vec![], None),
            queued(&session, "test:last", vec![], None),
        ];
        enqueue_batch(&session, inputs).await;
        let request = tracking.request(0).await;
        assert_eq!(texts(request.messages()), ["test:first", "test:last"]);
        tracking.release(0);
        stop(&session).await;
        assert_eq!(count(&tracking), 1);
    }

    /// An input withdrawn once queued is skipped unchecked: what it carries,
    /// text or a selection, cannot refuse its batch or commit.
    #[tokio::test]
    async fn a_withdrawn_input_is_skipped_and_cannot_refuse_its_batch() {
        let (_root, tracking, session) = start(true).await;
        let turn = spawn_prompt(&session, "test:initial");
        tracking.request(0).await;
        let images = crate::tests::over_limit_images().await;
        let third = Some("queue-test/third");
        let inputs = vec![
            queued(&session, "test:one", vec![], Some("queue-test/second")),
            queued(&session, "test:withdrawn", images, third),
            queued(&session, "test:two", vec![], None),
        ];
        enqueue_batch(&session, inputs).await;
        assert!(withdraw(&session, "test:withdrawn").await);
        assert!(!withdraw(&session, "test:withdrawn").await);
        tracking.release(0);
        let next = tracking.request(1).await;
        assert_eq!(next.model.as_str(), "second-model");
        let sent = ["test:initial", "test:one", "test:two"];
        assert_eq!(texts(next.messages()), sent);
        assert_eq!(model_changes(&session), ["queue-test/second"]);
        tracking.release(1);
        bounded(turn).await.unwrap().unwrap();
        stop(&session).await;
        assert_eq!(texts(&committed(&session)), sent);
        assert_eq!(count(&tracking), 2);
    }

    /// Every batch queued at a request boundary is one submission, checked
    /// there: a prompt the session cannot take refuses all of them, whichever
    /// call queued it. Mid tool loop, that fails and parks the turn, and
    /// `continue` makes its next request with the batch, on the model it picks.
    #[tokio::test]
    async fn batches_queued_at_one_boundary_are_checked_and_refused_together() {
        let (_root, tracking, session) = start(true).await;
        let turn = spawn_prompt(&session, "test:initial");
        tracking.request(0).await;
        let first = vec![queued(
            &session,
            "test:a",
            vec![],
            Some("queue-test/second"),
        )];
        enqueue_batch(&session, first).await;
        let blind = vec![queued(
            &session,
            "test:b",
            vec![unsupported().await],
            Some("queue-test/blind"),
        )];
        enqueue_batch(&session, blind).await;
        buffered(&session, 2).await;
        tracking.release(0);
        let ended = bounded(turn).await.unwrap();
        assert_matches!(ended, Err(HarnessError::ImagesUnsupported(_)));
        assert_eq!(failures(&session).len(), 1);
        until_held(&session, &["test:a", "test:b"]).await;
        let continued = retry(&session, "queue-test/third");
        let next = tracking.request(1).await;
        assert_eq!(next.model.as_str(), "third-model");
        assert_eq!(texts(next.messages()), ["test:initial", "test:a", "test:b"]);
        assert!(next.messages().any(todo_finished));
        tracking.release(1);
        assert_eq!(bounded(continued).await.unwrap().unwrap(), "answer-1");
        stop(&session).await;
    }

    /// A batch refused once the turn has answered leaves the answer standing,
    /// and `continue` tries the batch again as a turn of its own.
    #[tokio::test]
    async fn a_batch_refused_after_the_answer_leaves_it_standing() {
        let (_root, tracking, session) = start(false).await;
        let turn = spawn_prompt(&session, "test:initial");
        tracking.request(0).await;
        let blind = Some("queue-test/blind");
        let refused = vec![queued(
            &session,
            "test:refused",
            vec![unsupported().await],
            blind,
        )];
        enqueue_batch(&session, refused).await;
        tracking.release(0);
        assert_eq!(bounded(turn).await.unwrap().unwrap(), "answer-0");
        assert_eq!(failures(&session).len(), 1);
        let continued = retry(&session, "queue-test/second");
        let next = tracking.request(1).await;
        assert_eq!(next.model.as_str(), "second-model");
        assert_eq!(texts(next.messages()), ["test:initial", "test:refused"]);
        tracking.release(1);
        assert_eq!(bounded(continued).await.unwrap().unwrap(), "answer-1");
        stop(&session).await;
    }

    /// Until the root's turn is parked, or not.
    async fn rests(session: &SessionHandle, parked: bool) {
        bounded(async {
            while matches!(turn(session, &session.root), Turn::Parked(_)) != parked {
                tokio::task::yield_now().await;
            }
        })
        .await
    }

    /// The [`start`] session failed by the image a batch it holds brings on the
    /// text-only "blind", which a text input joined.
    struct HeldOnBlind {
        _root: tempfile::TempDir,
        tracking: Arc<Script>,
        session: Arc<SessionHandle>,
    }

    const HELD_ON_BLIND: [&str; 2] = ["test:refused", "test:joined"];

    async fn held_on_blind() -> HeldOnBlind {
        let (_root, tracking, session) = start(false).await;
        held_image(&session, "test:refused").await;
        let joined = queued(&session, "test:joined", vec![], None);
        enqueue_seen(&session, vec![joined], 0).await;
        until_held(&session, &HELD_ON_BLIND).await;
        HeldOnBlind {
            _root,
            tracking,
            session,
        }
    }

    /// A batch an idle root refuses fails its turn, which holds it, with input
    /// queued since joining it. A `continue` the batch refuses, bare or
    /// selecting a model, is refused, journaling nothing and leaving it held as
    /// it was queued: an input withdrawn from it leaves the batch no selection.
    #[tokio::test]
    async fn a_refused_idle_batch_fails_its_turn_and_is_held_through_refused_continues() {
        let HeldOnBlind {
            tracking, session, ..
        } = held_on_blind().await;
        let changes = model_changes(&session);
        let bare = bounded(session.continue_turn()).await;
        assert_matches!(bare, Err(HarnessError::ImagesUnsupported(_)));
        let again = bounded(retry(&session, "queue-test/blind")).await.unwrap();
        assert_matches!(again, Err(HarnessError::ImagesUnsupported(_)));
        until_held(&session, &HELD_ON_BLIND).await;
        assert!(changes.is_empty() && model_changes(&session).is_empty());
        assert_eq!(count(&tracking), 0);
        assert!(withdraw(&session, "test:refused").await);
        let continued = spawn_continue(&session);
        let request = tracking.request(0).await;
        assert_eq!(request.model.as_str(), "first-model");
        assert_eq!(texts(request.messages()), ["test:joined"]);
        tracking.release(0);
        assert_eq!(bounded(continued).await.unwrap().unwrap(), "answer-0");
        assert!(model_changes(&session).is_empty());
        stop(&session).await;
        let failures = failures(&session);
        assert!(
            matches!(&failures[..], [failure] if failure.contains("does not support image inputs")),
            "{failures:?}"
        );
    }

    /// A `continue` on a model that takes the held batch claims it before it
    /// journals anything, so once its selection is journaled nothing in the batch
    /// can be withdrawn, and commits it all on that model.
    #[tokio::test]
    async fn a_continue_on_a_model_that_takes_the_held_batch_claims_and_commits_it() {
        let HeldOnBlind {
            tracking, session, ..
        } = held_on_blind().await;
        let continued = retry(&session, "queue-test/second");
        // Withdrawing what `continue` took finds it already being submitted.
        let selected = |records: &[Arc<EventRecord>]| {
            let changed = |record: &Arc<EventRecord>| {
                matches!(record.event, SessionEvent::ModelChanged { .. })
            };
            records.iter().any(changed).then_some(())
        };
        let selected =
            crate::session::tests::on_records(&session.runtime.store, &session.root, selected);
        bounded(session.runtime.store.until(selected))
            .await
            .unwrap();
        for held in HELD_ON_BLIND {
            assert!(!withdraw(&session, held).await);
        }
        let next = tracking.request(0).await;
        assert_eq!(next.model.as_str(), "second-model");
        assert_eq!(texts(next.messages()), HELD_ON_BLIND);
        tracking.release(0);
        assert_eq!(bounded(continued).await.unwrap().unwrap(), "answer-0");
        rests(&session, false).await;
        stop(&session).await;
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
        let records = session.runtime.store.records().len();
        let third = session.selection(Some(&"queue-test/third".parse().unwrap()), None);
        let idle = bounded(session.continue_turn_with(third.unwrap())).await;
        assert!(idle.unwrap().is_empty());
        assert!(model_changes(&session).is_empty());
        assert_eq!(session.runtime.store.records().len(), records);
        stop(&session).await;
    }

    /// Once a held batch is withdrawn, the root rests at once, and new input
    /// runs on its own.
    #[tokio::test]
    async fn a_withdrawn_held_batch_rests_its_root_for_new_input_alone() {
        let (_root, tracking, session) = start(false).await;
        let empty = skyhook_media::Attachment::Image {
            file: None,
            image: crate::tests::png(b"").await,
        };
        let many = vec![empty; crate::agent::ImageBudget::MAX_IMAGES + 1];
        let many = queued(&session, "test:many-images", many, Some("queue-test/third"));
        enqueue_batch(&session, vec![many]).await;
        until_held(&session, &["test:many-images"]).await;
        let records = session.runtime.store.records().len();
        let bare = bounded(session.continue_turn()).await;
        assert_matches!(bare, Err(HarnessError::ImageLimit));
        assert!(model_changes(&session).is_empty());
        assert_eq!(session.runtime.store.records().len(), records);
        assert!(withdraw(&session, "test:many-images").await);
        rests(&session, false).await;
        enqueue_batch(&session, vec![queued(&session, "test:next", vec![], None)]).await;
        let request = tracking.request(0).await;
        assert_eq!(texts(request.messages()), ["test:next"]);
        tracking.release(0);
        stop(&session).await;
        assert_eq!(failures(&session), [HarnessError::ImageLimit.to_string()]);
        assert_eq!(count(&tracking), 1);
    }

    /// A `continue` is a turn from the moment the root takes it: a second
    /// `continue` while it prepares leaves the root alone, and once that
    /// preparation fails the batch is held again with nothing journaled.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_continue_while_another_prepares_leaves_its_batch_held() {
        let (_root, tracking, session, gate) = gated(false).await;
        held_image(&session, "test:image").await;
        let records = session.runtime.store.records().len();
        let preparing = retry(&session, "gate/gated");
        gate.opening().await;
        assert_eq!(bounded(session.continue_turn()).await.unwrap(), "");
        assert_eq!(turn(&session, &session.root), Turn::Busy);
        gate.open(false);
        let refused = bounded(preparing).await.unwrap();
        assert!(
            matches!(refused, Err(HarnessError::Provider(_))),
            "{refused:?}"
        );
        until_held(&session, &["test:image"]).await;
        assert_eq!(session.runtime.store.records().len(), records);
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
        let records = session.runtime.store.records().len();
        let (runtime, root) = (session.runtime.clone(), session.root.clone());
        let (taken, refused) = oneshot::channel();
        let interrupt = move |state: &mut CoreState| {
            let facts = state.agents.get_mut(&root).unwrap();
            let continuing = AgentCommand::Continue {
                selection: Selection::default(),
                resting: Box::new(facts.set_turn(Turn::Busy)),
                taken,
            };
            state.agents.send(&root, continuing);
            runtime.stop_turns(state, &root)
        };
        assert_eq!(bounded(session.runtime.store.live(interrupt)).await, 1);
        let refused = bounded(refused).await.unwrap();
        assert_matches!(refused, Err(HarnessError::Interrupted));
        until_held(&session, &["test:image"]).await;
        assert_eq!(session.runtime.store.records().len(), records);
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
        let image = queued(&session, "test:image", vec![unsupported().await], blind);
        enqueue_batch(&session, vec![image]).await;
        tracking.release(0);
        let failed = bounded(initial).await.unwrap();
        assert!(
            matches!(failed, Err(HarnessError::ImagesUnsupported(_))),
            "{failed:?}"
        );
        until_held(&session, &["test:image"]).await;
        let records = session.runtime.store.records().len();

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
        assert_eq!(session.runtime.store.records().len(), records);
        gate.open(opens);

        let stopped = bounded(stopped).await.unwrap();
        assert!(stopped.is_err(), "{stopped:?}");
        let request = tracking.request(1).await;
        assert_eq!(request.model.as_str(), "second-model");
        assert_eq!(texts(request.messages()), ["test:initial", "test:image"]);
        tracking.release(1);
        assert_eq!(bounded(next).await.unwrap().unwrap(), "answer-1");
        assert_eq!(model_changes(&session), ["queue-test/second"]);
        stop(&session).await;
    }

    /// Queue `text` with an image the text-only "blind" refuses, and wait until
    /// the root's failed turn holds it.
    async fn held_image(session: &SessionHandle, text: &'static str) {
        let blind = Some("queue-test/blind");
        let image = queued(session, text, vec![unsupported().await], blind);
        enqueue_batch(session, vec![image]).await;
        until_held(session, &[text]).await;
    }

    /// Once a stop of the root holds the rows that say `held`, and nothing else.
    pub(in crate::agent) async fn until_held(session: &SessionHandle, held: &[&str]) {
        bounded(async {
            while self::held(session).is_none_or(|rows| rows != held) {
                tokio::task::yield_now().await;
            }
        })
        .await;
    }

    /// What a stop of the root holds, once one does.
    pub(in crate::agent) fn held(session: &SessionHandle) -> Option<Vec<String>> {
        let root = session.root.clone();
        (session.runtime.store).read(move |state| state.agents.held(&root))
    }

    /// A bare `continue` from a task.
    fn spawn_continue(
        session: &Arc<SessionHandle>,
    ) -> tokio::task::JoinHandle<Result<String, HarnessError>> {
        let session = session.clone();
        tokio::spawn(async move { session.continue_turn().await })
    }

    /// Opens a provider context only once the test lets it, holding a
    /// `continue` that selects its model while it prepares.
    pub(super) struct Gate {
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

    /// The [`start`] session, whose provider "gate" serves model "gated" through
    /// a [`Gate`], with only the first two responses, both gated.
    async fn gated(
        first_calls_tool: bool,
    ) -> (
        tempfile::TempDir,
        Arc<Script>,
        Arc<SessionHandle>,
        Arc<Gate>,
    ) {
        let root = tempfile::tempdir().unwrap();
        let answers = (0..2).map(|index| {
            let item = if index == 0 && first_calls_tool {
                let todo = ToolCall::new("queue-todo", "todo", json!({"items": []})).unwrap();
                AssistantItem::tool_call("queue-todo", 0, todo)
            } else {
                AssistantItem::text("text/0", 0, format!("answer-{index}"))
            };
            Step::new(response(vec![item])).gated()
        });
        let tracking = Script::new(answers, &Default::default());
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
            ("blind", blind),
        ];
        let mut models = models("queue-test", tracking.clone(), profiles);
        models.extend(super::super::tests::models(
            "gate",
            gate.clone(),
            [("gated", profile("gated-model"))],
        ));
        let first = "queue-test/first".parse().unwrap();
        let harness = Harness::new(HarnessConfig {
            coalescing: inbox::Coalescing::NONE,
            ..HarnessConfig::new(workspace, sessions, "test".parse().unwrap(), models, first)
        });
        let harness = harness.await.unwrap();
        let session = Arc::new(ephemeral_session(&harness).await);
        (root, tracking, session, gate)
    }

    /// A direct prompt runs ahead of what a stop holds, which joins its first
    /// request; behind a batch the session would refuse again, it is refused,
    /// journaling nothing, until that batch is taken back.
    #[tokio::test]
    async fn a_direct_prompt_runs_ahead_of_what_the_root_holds() {
        let (_root, tracking, session) = start(false).await;
        held_image(&session, "test:refused").await;
        let records = session.runtime.store.records().len();
        let prompt = bounded(session.prompt("test:direct")).await;
        assert_matches!(prompt, Err(HarnessError::ImagesUnsupported(_)));
        assert_eq!(session.runtime.store.records().len(), records);
        assert!(withdraw(&session, "test:refused").await);
        let held = queued(&session, "test:held", vec![], None);
        enqueue_seen(&session, vec![held], 0).await;
        until_held(&session, &["test:held"]).await;
        let prompt = spawn_prompt(&session, "test:direct");
        let request = tracking.request(0).await;
        assert_eq!(texts(request.messages()), ["test:direct", "test:held"]);
        tracking.release(0);
        assert_eq!(bounded(prompt).await.unwrap().unwrap(), "answer-0");
        stop(&session).await;
    }

    /// Withdrawing the whole batch a refusal mid tool loop held leaves the turn
    /// open: `continue` goes on with it, once, without the batch.
    #[tokio::test]
    async fn continue_goes_on_with_a_turn_whose_held_batch_was_withdrawn() {
        let (_root, tracking, session) = start(true).await;
        let turn_task = spawn_prompt(&session, "test:initial");
        tracking.request(0).await;
        let blind = Some("queue-test/blind");
        let refused = queued(&session, "test:refused", vec![unsupported().await], blind);
        enqueue_batch(&session, vec![refused]).await;
        tracking.release(0);
        assert!(bounded(turn_task).await.unwrap().is_err());
        until_held(&session, &["test:refused"]).await;
        assert!(withdraw(&session, "test:refused").await);
        let continued = retry(&session, "queue-test/first");
        let request = tracking.request(1).await;
        assert_eq!(texts(request.messages()), ["test:initial"]);
        assert!(request.messages().any(todo_finished));
        tracking.release(1);
        assert_eq!(bounded(continued).await.unwrap().unwrap(), "answer-1");
        stop(&session).await;
        assert_eq!(count(&tracking), 2);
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
            .selection(Some(&model.parse().unwrap()), None)
            .unwrap();
        let session = session.clone();
        tokio::spawn(async move {
            let outcome = session.continue_turn_with(options).await?;
            Ok(outcome.answer.unwrap_or_default())
        })
    }

    /// The failures journaled for the session's turns.
    pub(in crate::agent) fn failures(session: &SessionHandle) -> Vec<String> {
        let records = session.runtime.store.records();
        events!(records, SessionEvent::AgentFailed { failure } => failure.to_string())
    }

    /// A batch commits in one transaction: a journal that refuses its last
    /// message keeps every message and the selection out.
    #[tokio::test]
    async fn a_batch_commits_its_selection_and_messages_together() {
        let (_root, tracking, session) = start(false).await;
        let rule = "BEFORE INSERT ON user_part WHEN NEW.text = 'test:last'";
        let _refused = crate::session::tests::refuse(&session.runtime.store, rule);
        let inputs = vec![
            queued(&session, "test:first", vec![], Some("queue-test/second")),
            queued(&session, "test:last", vec![], None),
        ];
        enqueue_batch(&session, inputs).await;
        // The refused write fails the journal, which ends every wait.
        let never = |_: &CoreState| None::<()>;
        let failed = crate::session::Wait::on([Key::Agent(session.root.clone())], never);
        let failed = bounded(session.runtime.store.until(failed)).await;
        assert_matches!(failed, Err(SessionError::JournalFailed(_)));
        assert!(committed(&session).is_empty());
        assert!(model_changes(&session).is_empty());
        assert_eq!(count(&tracking), 0);
    }

    /// Input that reaches its commit once shutdown has begun is refused, not journaled.
    #[tokio::test]
    async fn input_reaching_its_commit_while_shutting_down_is_refused() {
        let (_root, tracking, session) = start(false).await;
        let turn = spawn_prompt(&session, "test:initial");
        tracking.request(0).await;
        let late = vec![queued(&session, "test:late", vec![], None)];
        enqueue_batch(&session, late).await;
        let store = &session.runtime.store;
        bounded(store.enter(Command::BeginShutdown)).await.unwrap();
        tracking.release(0);
        // The refusal leaves the answer standing; closing drops the batch it holds.
        assert_eq!(bounded(turn).await.unwrap().unwrap(), "answer-0");
        stop(&session).await;
        assert_eq!(texts(&committed(&session)), ["test:initial"]);
    }

    /// Input queued by separate calls is not lost at a final response boundary:
    /// it continues the turn, committed exactly once.
    #[tokio::test]
    async fn queued_input_joins_a_final_boundary_once() {
        let (_root, tracking, session) = start(false).await;
        let turn = spawn_prompt(&session, "test:initial");
        tracking.request(0).await;
        let second = Some("queue-test/second");
        enqueue_batch(
            &session,
            vec![queued(&session, "test:first", vec![], second)],
        )
        .await;
        enqueue_batch(
            &session,
            vec![queued(&session, "test:follow-up", vec![], None)],
        )
        .await;
        tracking.release(0);
        let next = tracking.request(1).await;
        let expected = ["test:initial", "test:first", "test:follow-up"];
        assert_eq!(next.model.as_str(), "second-model");
        assert_eq!(texts(next.messages()), expected);
        tracking.release(1);
        bounded(turn).await.unwrap().unwrap();
        stop(&session).await;
        assert_eq!(texts(&committed(&session)), expected);
        assert_eq!(count(&tracking), 2);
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
                queued(&session, "test:one", vec![], Some("queue-test/second")),
                queued(&session, "test:two", vec![], Some("queue-test/third")),
            ];
            enqueue_batch(&session, inputs).await;
            if claimed {
                tracking.release(0);
                // The claim precedes the commit's awaits: stop while it is in progress.
                let root = session.root.clone();
                let claimed = move |state: &CoreState| {
                    let queue = &state.agents.get(&root)?.queue;
                    queue.iter().all(|row| row.claimed).then_some(())
                };
                found(&session, [Key::Agent(session.root.clone())], claimed).await;
            }
            if !shutdown {
                session.interrupt().await;
            }
            stop(&session).await;
            let _ = bounded(turn).await.unwrap();
            let found = texts(&committed(&session));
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
            queued(&session, "test:q2", vec![], None),
            queued(&session, "test:q3", vec![unsupported().await], None),
        ];
        enqueue_batch(&session, rows).await;
        assert_eq!(session.interrupt().await, 1);
        assert!(bounded(turn).await.unwrap().is_err());
        let held = ["test:q2", "test:q3"];
        until_held(&session, &held).await;
        let observed = &session.store().observe().snapshot.activity[&session.root];
        let observed_texts = observed.queued.iter().map(|row| row.text.as_str());
        assert!(observed.held && observed_texts.eq(held));
        let records = session.runtime.store.records().len();
        let refused = bounded(retry(&session, "queue-test/blind")).await.unwrap();
        assert_matches!(refused, Err(HarnessError::ImagesUnsupported(_)));
        assert_eq!(session.runtime.store.records().len(), records);
        until_held(&session, &held).await;
        let continued = spawn_continue(&session);
        let request = tracking.request(1).await;
        assert_eq!(texts(request.messages()), ["test:p1", "test:q2", "test:q3"]);
        tracking.release(1);
        assert_eq!(bounded(continued).await.unwrap().unwrap(), "answer-1");
        stop(&session).await;
    }

    /// An interrupt that stops a continued turn while it prepares holds what was
    /// queued behind it, behind the batch the continue claimed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_interrupt_during_a_continue_holds_what_was_queued_behind_it() {
        let (_root, tracking, session, gate) = gated(true).await;
        let initial = spawn_prompt(&session, "test:initial");
        tracking.request(0).await;
        let blind = Some("queue-test/blind");
        let image = queued(&session, "test:image", vec![unsupported().await], blind);
        enqueue_batch(&session, vec![image]).await;
        tracking.release(0);
        assert!(bounded(initial).await.unwrap().is_err());
        until_held(&session, &["test:image"]).await;
        let stopped = retry(&session, "gate/gated");
        gate.opening().await;
        let behind = queued(&session, "test:behind", vec![], None);
        enqueue_batch(&session, vec![behind]).await;
        assert_eq!(bounded(session.interrupt()).await, 1);
        gate.open(true);
        assert!(bounded(stopped).await.unwrap().is_err());
        until_held(&session, &["test:image", "test:behind"]).await;
        stop(&session).await;
    }

    /// A row a boundary claimed as the stop lands can be taken back as soon as the
    /// stop is observed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_row_claimed_as_the_stop_lands_can_be_taken_back_once_it_is_seen() {
        let (_root, tracking, session, gate) = gated(true).await;
        let initial = spawn_prompt(&session, "test:initial");
        tracking.request(0).await;
        let row = queued(&session, "test:row", vec![], Some("gate/gated"));
        enqueue_batch(&session, vec![row]).await;
        tracking.release(0);
        gate.opening().await;
        assert!(!withdraw(&session, "test:row").await);
        assert_eq!(bounded(session.interrupt()).await, 1);
        let observed = session.store().observe().snapshot.activity;
        assert!(observed[&session.root].state.is_retryable());
        assert!(withdraw(&session, "test:row").await);
        gate.open(true);
        let _ = bounded(initial).await;
        stop(&session).await;
        assert!(texts(&committed(&session)) == ["test:initial"]);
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
        let row = queued(&session, "test:late", vec![], None);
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
        let row = queued(&session, "test:late", vec![], None);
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
        let (_root, tracking, session) = start_with(Step::fail(rejected)).await;
        let turn = spawn_prompt(&session, "test:p1");
        tracking.request(0).await;
        let behind = queued(&session, "test:behind", vec![], None);
        enqueue_batch(&session, vec![behind]).await;
        tracking.release(0);
        assert!(bounded(turn).await.unwrap().is_err());
        until_held(&session, &["test:behind"]).await;
        let after = queued(&session, "test:after", vec![], None);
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

    /// An answer stands: a row the boundary after an answer was taking when an
    /// interrupt landed is held, the caller gets the answer, and the root rests as a
    /// reopen reads it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_answer_stands_when_an_interrupt_lands_behind_it() {
        let (_root, tracking, session, gate) = gated(false).await;
        let initial = spawn_prompt(&session, "test:initial");
        tracking.request(0).await;
        let row = queued(&session, "test:row", vec![], Some("gate/gated"));
        enqueue_batch(&session, vec![row]).await;
        tracking.release(0);
        gate.opening().await;
        assert_eq!(bounded(session.interrupt()).await, 1);
        gate.open(true);
        assert_eq!(bounded(initial).await.unwrap().unwrap(), "answer-0");
        until_held(&session, &["test:row"]).await;
        assert_eq!(turn(&session, &session.root), Turn::Idle);
        stop(&session).await;
    }

    /// A new prompt that lands while a `continue` prepares joins the turn it takes
    /// on; a refusal only preparing finds rests the root as it was, and both wait
    /// with what it held, in the order queued.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_new_prompt_behind_a_continue_preparing_waits_if_the_continue_is_refused() {
        let (_root, _tracking, session, gate) = gated(false).await;
        held_image(&session, "test:image").await;
        let preparing = retry(&session, "gate/gated");
        gate.opening().await;
        let new = queued(&session, "test:new", vec![], None);
        enqueue_batch(&session, vec![new]).await;
        gate.open(false);
        assert!(bounded(preparing).await.unwrap().is_err());
        until_held(&session, &["test:image", "test:new"]).await;
        stop(&session).await;
    }

    /// A direct prompt is admitted with what a stop holds, under the model its own
    /// selection moves the root to, with the images it brings staying in the context the
    /// held rows then run over: one onto a text-only model behind a held image that names
    /// none, and one bringing an image behind a held row that moves the root to that
    /// model, are each refused up front, journaling nothing.
    #[tokio::test]
    async fn a_direct_prompt_is_admitted_with_what_is_held_under_its_own_model() {
        for brings_image in [false, true] {
            let (_root, tracking, session) = start(false).await;
            let turn = spawn_prompt(&session, "test:p1");
            tracking.request(0).await;
            let held = match brings_image {
                false => queued(&session, "test:held", vec![unsupported().await], None),
                true => queued(&session, "test:held", vec![], Some("queue-test/blind")),
            };
            enqueue_batch(&session, vec![held]).await;
            assert_eq!(session.interrupt().await, 1);
            assert!(bounded(turn).await.unwrap().is_err());
            until_held(&session, &["test:held"]).await;
            let records = session.runtime.store.records().len();
            let (images, selection) = match brings_image {
                false => {
                    let blind = "queue-test/blind".parse().unwrap();
                    (Vec::new(), session.selection(Some(&blind), None).unwrap())
                }
                true => (vec![unsupported().await], Selection::default()),
            };
            let prompt = session.prompt_with_options("test:direct", &images, selection);
            assert_matches!(
                bounded(prompt).await,
                Err(HarnessError::ImagesUnsupported(_))
            );
            assert_eq!(session.runtime.store.records().len(), records);
            until_held(&session, &["test:held"]).await;
            stop(&session).await;
        }
    }

    /// A direct prompt runs under its own selection before what is held joins it:
    /// an image onto a text-only model is refused up front, whatever model a held
    /// row names, and the root stays held on its child with nothing journaled.
    #[tokio::test]
    async fn a_direct_prompt_is_admitted_under_its_own_model_before_what_is_held() {
        use crate::agent::tests::{Requests, root_waiting, serving, tool_call};
        for held_model in [Some("test/vision"), None] {
            let root = tempfile::tempdir().unwrap();
            let child = json!({"prompt": "child task", "depth": 0});
            let delegate = Step::new(response(vec![tool_call(0, "agent-0", "agent", child)]));
            let steps = [delegate, Step::new(Vec::new()).midstream()];
            let provider = Script::new(steps, &Requests::default());
            let vision = crate::tests::profile("vision-model", true);
            let config = serving(root.path(), provider.clone(), [("vision", vision)]);
            let harness = Harness::new(config).await.unwrap();
            let session = ephemeral_session(&harness).await;
            let _parent = spawn_prompt(&session, "delegate");
            provider.request(1).await;
            root_waiting(&session).await;
            assert_eq!(session.interrupt().await, 2);
            let row = queued(&session, "held row", vec![], held_model);
            enqueue_seen(&session, vec![row], 0).await;
            let records = session.runtime.store.records().len();
            let text = session.selection(Some(&"test/test".parse().unwrap()), None);
            let image = crate::tests::png(b"direct").await;
            let images = [skyhook_media::Attachment::Image { file: None, image }];
            let direct = session.prompt_with_options("look", &images, text.unwrap());
            assert_matches!(
                bounded(direct).await,
                Err(HarnessError::ImagesUnsupported(_))
            );
            assert_eq!(session.runtime.store.records().len(), records);
            assert_eq!(turn(&session, &session.root), Turn::Held);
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
        let late = queued(&session, "test:late", vec![unsupported().await], blind);
        let input = super::Input {
            content: vec![UserPart::Text { text: late.text }],
            attachments: late.attachments,
            options: late.options,
        };
        let (taken, refused) = oneshot::channel();
        let root = session.root.clone();
        // A reopened root, interrupted with nothing holding its queue, taken on.
        let land = move |state: &mut CoreState| {
            let facts = state.agents.get_mut(&root).unwrap();
            facts.set_turn(crate::agent::agents::INTERRUPTED);
            let resting = Box::new(facts.set_turn(Turn::Busy));
            let continuing = AgentCommand::Continue {
                selection: Selection::default(),
                resting,
                taken,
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
