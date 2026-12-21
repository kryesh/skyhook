//! Child replies, derived from their source history records independently of
//! lifecycle delivery.
use super::delivery::MESSAGE_BATCH_BYTES;
use super::*;
use skyhook_display::session::Message;

const MESSAGE_BATCH_COUNT: usize = 128;

/// The child reply a committed assistant turn projects.
pub(super) struct Reply {
    /// Empty for a whitespace-only turn.
    pub(super) text: String,
    /// The turn made tool calls, so it cannot be the invocation's answer.
    pub(super) progress: bool,
}

impl Reply {
    pub(super) fn of(message: &Message) -> Option<Self> {
        let Message::Assistant(items) = message else {
            return None;
        };
        Some(Self {
            text: skyhook_display::provider::protocol::visible_text(items),
            progress: items.iter().any(|item| item.call().is_some()),
        })
    }
}

impl JobFacts {
    pub(super) fn has_pending(&self) -> bool {
        self.pending_since(0)
    }

    /// Whether anything still pending became pending after stamp `floor`.
    pub(super) fn pending_since(&self, floor: u64) -> bool {
        self.replies_queued().is_some_and(|stamp| stamp > floor)
            || self.lifecycle_pending().is_some_and(|stamp| stamp > floor)
    }

    /// Record a child reply committed at `at`. A blank turn is not a reply. A
    /// turn with tool calls is progress, queued at once. A text-only turn may be
    /// the invocation's answer, which is the job's result: it is held until the
    /// invocation resolves. Live commits, opening and reading back decide alike,
    /// from the committed turn itself.
    pub(super) fn publish_message(
        &mut self,
        id: JobId,
        sequence: MessageSeq,
        reply: Reply,
        at: i64,
        stamps: &Stamps,
    ) {
        let name = self.spec.name.clone();
        let finished = self.end().is_some();
        // A foreground call that returned its result carries nothing more.
        let returned = finished && !self.background && !self.unacknowledged();
        let Some(child) = self.child_mut() else {
            return;
        };
        // A later turn means the answer did not resolve its invocation; replies
        // deliver oldest first. `notify_owner` has usually released it already.
        // A finished job's answer is its result.
        if !finished {
            child.release(stamps);
            child.answer = None;
        }
        let Reply { text, progress } = reply;
        if text.is_empty() || returned {
            return;
        }
        let reply = AgentMessage {
            id,
            name,
            message: sequence,
            text,
        };
        // A finished job has already resolved; a reply that lands after its end
        // is delivered on its own.
        if progress || finished {
            child.queue(reply, at, stamps);
        } else {
            child.answer = Some(Answer::Held { reply, at });
        }
    }

    /// Drop the reply committed at `source`: its owner has it, so an answer
    /// released as it is nothing for completion to withdraw.
    pub(super) fn deliver_message(&mut self, source: MessageSeq) {
        if let Some(child) = self.child_mut() {
            child
                .messages
                .retain(|queued| queued.reply.message != source);
            child.answer.take_if(
                |answer| matches!(answer, Answer::Released(released) if *released == source),
            );
        }
    }
}

impl JobManager {
    /// Release the reply [`Jobs::message_plan`] held and wake the owner for it, for
    /// invocations that resolve without finishing the owning job.
    pub(crate) async fn notify_owner(&self, job: JobId) -> Result<(), JobError> {
        let release = move |state: &CoreState| {
            let released = Jobs::release_answer(state, job)?;
            Ok(Plan::new(released, move |state, _| woken(state, job)))
        };
        self.inner.store.commit(Command::Journal, release).await
    }
}

impl Jobs {
    /// What committing `author`'s assistant turn journals, with the records `follow`
    /// builds from its sequence; through `owner`'s job it is checked and wakes that owner.
    pub(crate) fn message_plan(
        state: &CoreState,
        author: AgentId,
        message: Message,
        owner: Option<JobId>,
        follow: impl FnOnce(RecordSeq) -> Vec<(AgentId, SessionEvent)>,
        after: impl FnOnce(&mut CoreState) + Send + 'static,
    ) -> Result<Plan<MessageSeq>, JobError> {
        let job = owner
            .map(|job| Self::check_child(state, &author, job).map(|()| job))
            .transpose()?;
        let mut entries = vec![(author, SessionEvent::MessageCommitted { message })];
        entries.extend(follow(state.next_sequence()));
        Ok(Plan::new(entries, move |state, records| {
            if let Some(job) = job {
                woken(state, job);
            }
            after(state);
            records[0].sequence.message()
        }))
    }

    /// Whether job `job` takes `child`'s assistant turn, publishing its
    /// visible text once committed; that commit wakes the owner through
    /// [`woken`]. The source sequence is the delivery ID. Empty visible text is
    /// committed to history but produces no delivery/wake.
    ///
    /// A text-only turn is held: completing the job makes it the result, and an
    /// invocation that goes on releases it through [`JobManager::notify_owner`].
    /// A turn with tool calls is progress and wakes the owner at once, as does
    /// a reply committed after the job already finished.
    fn check_child(state: &CoreState, child: &AgentId, job: JobId) -> Result<(), JobError> {
        let entry = state.job(job)?;
        let launched = entry.child().ok_or(JobError::NoChild(job))?;
        if launched.agent.as_ref() != Some(child) {
            return Err(JobError::ChildOwnerMismatch(job));
        }
        Ok(())
    }

    /// What releasing the reply [`Self::message_plan`] held for job `job` journals.
    pub(crate) fn release_answer(
        state: &CoreState,
        job: JobId,
    ) -> Result<Vec<(AgentId, SessionEvent)>, JobError> {
        let entry = state.jobs.get(job).ok_or(JobError::Unknown(job))?;
        let held = entry.child().and_then(|child| child.answer.as_ref());
        let released = matches!(held, Some(Answer::Held { .. })).then(|| {
            (
                entry.agent.clone(),
                SessionEvent::JobMessageReleased { job },
            )
        });
        Ok(released.into_iter().collect())
    }
}

fn message_size(message: &AgentMessage) -> usize {
    // Include the runtime kind discriminator and JSON array separator.
    serde_json::to_vec(&message.sent())
        .map_or(MESSAGE_BATCH_BYTES, |bytes| bytes.len().saturating_add(18))
}

/// Replies in sequence order, bounded by count and by their own byte budget.
pub(super) fn pending_messages(jobs: &Jobs, owner: &AgentId) -> Vec<AgentMessage> {
    let mut messages: Vec<_> = jobs
        .pending(owner)
        .filter_map(|(_, entry)| entry.child())
        .flat_map(|child| child.deliverable().map(|queued| &queued.reply))
        .collect();
    messages.sort_by_key(|message| message.message);
    let mut budget: usize = 0;
    let mut pending = Vec::new();
    for message in messages.into_iter().take(MESSAGE_BATCH_COUNT) {
        let cost = message_size(message);
        if !pending.is_empty() && budget.saturating_add(cost) > MESSAGE_BATCH_BYTES {
            break;
        }
        // Like lifecycle output, always allow one oversized item to make progress.
        budget = budget.saturating_add(cost);
        pending.push(message.clone());
    }
    pending
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::job::tests::commit;
    use crate::tests::TestRuntime;
    use skyhook_display::provider::protocol::AssistantItem;
    use skyhook_tools::output::FieldPointer;

    use crate::job::delivery::{LIFECYCLE_BATCH_BYTES, Notification};

    /// Presented size of a whole reply batch.
    fn batch_size(messages: &[AgentMessage]) -> usize {
        messages.iter().fold(0_usize, |bytes, message| {
            bytes.saturating_add(message_size(message))
        })
    }

    async fn child_job(background: bool) -> (TestRuntime, JobManager, AgentId, AgentId, JobId) {
        let (session, manager, owner) = owner_session().await;
        let (child, job) = agent_job(&session, 1, background).await;
        (session, manager, owner, child, job)
    }

    /// Session, manager and owner without any job, so a test controls job IDs.
    async fn owner_session() -> (TestRuntime, JobManager, AgentId) {
        let session = TestRuntime::new().await;
        let (manager, owner) = (session.jobs.clone(), session.agent.clone());
        (session, manager, owner)
    }

    /// A running child-agent job of the root, and its child agent `index`.
    async fn agent_job(session: &TestRuntime, index: u32, background: bool) -> (AgentId, JobId) {
        let owner = &session.agent;
        let spec = JobSpec {
            background,
            role: JobRole::Agent,
            ..crate::tests::job_spec("agent")
        };
        let job = session.jobs.test_running(owner, spec).await.into_test_id();
        let (store, workspace) = (&session.store, session.root.path());
        let child = crate::session::tests::start_child(store, owner, index, Some(job), workspace);
        (child.await, job)
    }

    /// A running background tool job for `owner`.
    async fn tool_job(manager: &JobManager, owner: &AgentId) -> JobId {
        let spec = JobSpec {
            background: true,
            ..crate::tests::job_spec("exec")
        };
        manager.test_running(owner, spec).await.into_test_id()
    }

    fn envelope_ids(receipt: &Notification) -> Vec<JobId> {
        receipt.views().map(|view| view.id.unwrap()).collect()
    }

    fn assistant(text: &str) -> Message {
        Message::Assistant(vec![AssistantItem::text("text", 0, text)])
    }

    /// A text-only turn, which may be its invocation's answer.
    async fn answer(manager: &JobManager, child: &AgentId, job: JobId, text: &str) -> MessageSeq {
        let message = assistant(text);
        manager
            .commit_child_message(child, job, message, |_| Vec::new())
            .await
            .unwrap()
    }

    /// Acknowledge everything the receipt presents.
    async fn ack(receipt: Notification) {
        receipt.commit(&[]).await.unwrap().unwrap();
    }

    async fn finish(manager: &JobManager, job: JobId) {
        manager
            .test_finish(job, serde_json::json!("saved result"))
            .await;
    }

    fn sequences(receipt: &Notification) -> Vec<MessageSeq> {
        receipt
            .messages()
            .iter()
            .map(|message| message.message)
            .collect()
    }

    async fn first_pending(manager: &JobManager, owner: &AgentId) -> AgentMessage {
        manager.pending_delivery(owner).await.messages()[0].clone()
    }

    /// Seed a child's progress in one commit before inspecting delivery.
    async fn progress_batch(
        session: &TestRuntime,
        child: &AgentId,
        texts: impl IntoIterator<Item = impl AsRef<str>>,
    ) -> Vec<MessageSeq> {
        let entries = texts.into_iter().map(|text| {
            let message = crate::job::tests::progress(text.as_ref());
            (child.clone(), SessionEvent::MessageCommitted { message })
        });
        let records = session.store.append_all(entries.collect()).await.unwrap();
        records
            .iter()
            .map(|record| record.sequence.message())
            .collect()
    }

    /// A finished foreground child's result saves every reply before its answer.
    /// Its view shortens them as any large result, paging reads the rest, and
    /// returning it leaves none to message events, live and across replay.
    #[tokio::test]
    async fn a_finished_foreground_childs_result_saves_all_its_replies() {
        let (session, manager, owner, child, job) = child_job(false).await;
        // More replies than a preview samples, each longer than it shows of one string.
        let body = "x".repeat(1024);
        let texts: Vec<_> = (0..80)
            .map(|index| format!("reply {index} {body}"))
            .collect();
        progress_batch(&session, &child, &texts).await;
        assert!(manager.pending_delivery(&owner).await.messages().is_empty());
        answer(&manager, &child, job, "final").await;
        manager.test_reply(job, "final").await;
        let present = async |args| {
            let view = manager.present_output(args, &Default::default()).await;
            serde_json::from_value::<JobView>(view.unwrap()).unwrap()
        };
        let view = present(output::OutputArgs::new(job)).await;
        let result = view.result.as_ref().unwrap();
        assert_eq!(result["reply"], "final");
        let shown = result["messages"].as_array().unwrap().len();
        assert!(shown < texts.len(), "{result}");
        // Paging continues the field it reads, from the first reply not shown.
        let messages: FieldPointer = "/result/messages".parse().unwrap();
        let first = Some((shown + 1, skyhook_display::job::output::PageUnit::Elements));
        let (mut read, mut start) = (Vec::new(), first);
        while let Some((at, unit)) = start {
            let mut args = output::OutputArgs::new(job);
            (args.field, args.start, args.unit) = (Some(messages.clone()), Some(at), Some(unit));
            let page = present(args).await;
            let preview = page.presentation.as_ref().and_then(|p| p.preview.as_ref());
            let Some(skyhook_display::job::output::OutputPreview::Elements(page_of)) = preview
            else {
                panic!("{page:?}");
            };
            read.extend(page_of.elements.iter().map(|reply| reply["text"].clone()));
            let next = preview.and_then(skyhook_display::job::output::OutputPreview::continuation);
            start = next.map(|next| (next.start, next.unit));
        }
        assert_eq!(read, texts[shown..]);
        for state in [manager.clone(), manager.test_replay()] {
            assert!(!state.has_pending(&owner));
            assert_eq!(crate::job::tests::saved_replies(&state, job).await, texts);
        }
    }

    /// A reply is identified and timed by its source turn, even one committed
    /// outside the manager. Only acknowledged replies appear in the job's history.
    #[tokio::test]
    async fn delivered_replies_follow_their_sources_in_order() {
        let (session, manager, owner, child, job) = child_job(true).await;
        let turn = |text| {
            Message::Assistant(vec![
                AssistantItem::reasoning("thought", 0, "private reasoning", None),
                AssistantItem::text("visible", 1, text),
            ])
        };
        let before = session.store.applied();
        for blank in ["", " \t\n"] {
            manager
                .commit_child_message(&child, job, turn(blank), |_| Vec::new())
                .await
                .unwrap();
            assert!(!manager.has_pending(&owner));
        }
        assert_eq!(session.store.applied(), before.next().next());
        let event = SessionEvent::MessageCommitted {
            message: turn("visible"),
        };
        let first = manager.test_append(child.clone(), event).await.message();
        commit(&manager, &child, job, "").await;
        let second = commit(&manager, &child, job, "progress").await;
        let reply = |message, text: &str| AgentMessage {
            id: job,
            name: None,
            message,
            text: text.into(),
        };
        let expected = [reply(first, "visible"), reply(second, "progress")];
        let ask = crate::job::tests::ask(&manager, job, "continue").await;
        let receipt = manager.pending_delivery(&owner).await;
        let replay = manager.test_replay().pending_delivery(&owner).await;
        for batch in [&receipt, &replay] {
            assert_eq!(batch.messages(), expected);
            assert_eq!(envelope_ids(batch), [job]);
            assert_eq!(
                batch.views().next().unwrap().state,
                Some(JobState::WaitingInput)
            );
        }
        // The waiting phase is journaled; the question belongs to the live ask.
        let view = receipt.views().next().unwrap();
        assert_eq!(
            view.presentation.as_ref().unwrap().question,
            Some(crate::job::tests::question("continue"))
        );
        ack(receipt).await;
        assert!(!manager.has_pending(&owner));
        manager.test_finish(ask, serde_json::json!("answer")).await;
        let third = commit(&manager, &child, job, "undelivered").await;
        let records = session.store.records();
        let delivered = expected.map(|reply| {
            let source = records
                .iter()
                .find(|r| r.sequence == reply.message.into())
                .unwrap();
            (source.timestamp_millis, reply)
        });
        assert_eq!(session.store.replies(job).await.unwrap(), delivered);
        finish(&manager, job).await;
        let receipt = manager.pending_delivery(&owner).await;
        assert_eq!(receipt.messages(), [reply(third, "undelivered")]);
        ack(receipt).await;
        assert!(!manager.test_replay().has_pending(&owner));
    }

    #[tokio::test]
    async fn dropped_receipt_and_failed_parent_commit_keep_messages_and_lifecycle_pending() {
        let (_root, manager, owner, child, job) = child_job(true).await;
        let sequence = commit(&manager, &child, job, "reply").await;
        finish(&manager, job).await;
        drop(manager.pending_delivery(&owner).await);
        let mut receipt = manager.pending_delivery(&owner).await;
        receipt.owner = AgentId::root(skyhook_display::identity::SessionId::generate().unwrap());
        assert!(receipt.commit(&[]).await.is_err());
        for state in [manager.clone(), manager.test_replay()] {
            let receipt = state.pending_delivery(&owner).await;
            assert_eq!(sequences(&receipt), [sequence]);
            assert_eq!(receipt.views().next().unwrap().id, Some(job));
        }
    }

    /// Later batches stay pending for the owner, and a completion arrives with its job's
    /// last reply, even when that reply alone exceeds the reply budget. Batches are
    /// bounded by bytes and by count, and a child blocked on its replies withholds
    /// only its own completion.
    #[tokio::test]
    async fn bounded_batches_rewake_and_do_not_overtake_messages_with_completion() {
        // Sized against the budget so the split points survive retuning it.
        let large = MESSAGE_BATCH_BYTES * 5 / 8;
        // (message sizes, unrelated finished tool job, expected (messages, envelopes) per
        // batch); envelopes index the child's job (0) and the unrelated one (1).
        let cases = [
            (
                vec![large; 3],
                false,
                vec![(1, vec![]), (1, vec![]), (1, vec![0])],
            ),
            (
                vec![large; 3],
                true,
                vec![(1, vec![1]), (1, vec![]), (1, vec![0])],
            ),
            // Reply bytes never defer lifecycle metadata, not even an unrelated job's.
            (
                vec![MESSAGE_BATCH_BYTES + 1000],
                true,
                vec![(1, vec![0, 1])],
            ),
            // Small replies are bounded by count, which no byte budget would reach.
            (
                vec![8; MESSAGE_BATCH_COUNT + 2],
                false,
                vec![(MESSAGE_BATCH_COUNT, vec![]), (2, vec![0])],
            ),
        ];
        let (session, manager, owner) = owner_session().await;
        for (agent, (sizes, unrelated, batches)) in (1..).zip(cases) {
            let (child, job) = agent_job(&session, agent, true).await;
            let texts = sizes.into_iter().map(|size| "x".repeat(size));
            let mut pending = progress_batch(&session, &child, texts).await;
            let mut finished = vec![job];
            if unrelated {
                finished.push(tool_job(&manager, &owner).await);
            }
            for job in &finished {
                finish(&manager, *job).await;
            }
            for (index, (messages, envelopes)) in batches.iter().enumerate() {
                let receipt = manager.pending_delivery(&owner).await;
                assert_eq!(
                    sequences(&receipt),
                    pending.drain(..*messages).collect::<Vec<_>>()
                );
                let expected: Vec<_> = envelopes.iter().map(|index| finished[*index]).collect();
                assert_eq!(envelope_ids(&receipt), expected);
                // Only a reply alone may exceed the budget.
                let size = batch_size(receipt.messages());
                assert!(size <= MESSAGE_BATCH_BYTES || *messages == 1, "{size}");
                ack(receipt).await;
                assert_eq!(manager.has_pending(&owner), index + 1 < batches.len());
            }
            assert!(!manager.test_replay().has_pending(&owner));
        }
    }

    /// The lifecycle budget is denominated in the bytes presentation really emits,
    /// so a fan-in of large presentations is bounded instead of concatenated.
    #[tokio::test]
    async fn lifecycle_batch_bounds_presented_bytes() {
        let (_session, manager, owner) = owner_session().await;
        use skyhook_tools::diagnostic::{DiagnosticViewer, TargetView};
        // A different viewer sees the workspace too, enough to make a single
        // event oversized. Its own agent has room for multiple results.
        let location = ExecutionLocation::root("x".repeat(LIFECYCLE_BATCH_BYTES).into());
        for _ in 0..5 {
            let spec = JobSpec {
                background: true,
                location: location.clone(),
                ..crate::tests::job_spec("test")
            };
            let job = manager.test_running(&owner, spec).await.into_test_id();
            let text = "z".repeat(output::PAGE_BYTES / 4);
            let result = serde_json::json!({"a": text, "b": text, "c": text, "d": text});
            manager.test_finish(job, result).await;
        }
        let host = manager.pending_delivery(&owner).await;
        assert_eq!(host.views().len(), 1);
        let viewer = DiagnosticViewer::new(TargetView::Hidden, &location);
        let receipt = manager.notification(&owner, viewer).await;
        let views: Vec<_> = receipt.views().collect();
        assert!((2..5).contains(&views.len()));
        assert!(serde_json::to_vec(&views).unwrap().len() <= LIFECYCLE_BATCH_BYTES);
    }

    /// Neither releasing an answer repeatedly nor acknowledging an earlier one
    /// changes the partition: delivered replies, pending replies and the result
    /// together account for each text-only turn once, in order.
    #[tokio::test]
    async fn every_answer_reaches_the_owner_once_as_a_reply_or_result() {
        let (session, manager, owner, child, job) = child_job(true).await;
        // A shielded commit that lands after completion has no later turn to release it.
        finish(&manager, job).await;
        ack(manager.pending_delivery(&owner).await).await;
        let late = answer(&manager, &child, job, "late").await;
        let receipt = manager.pending_delivery(&owner).await;
        assert_eq!(sequences(&receipt), [late]);
        ack(receipt).await;

        let cases = [true, false]
            .into_iter()
            .flat_map(|complete| [0, 1, 2].map(|releases| (complete, releases)));
        for (index, (complete, releases)) in (2..).zip(cases) {
            let (child, job) = agent_job(&session, index, true).await;
            let release = async || {
                for _ in 0..releases {
                    manager.notify_owner(job).await.unwrap();
                }
            };
            let first = answer(&manager, &child, job, "first").await;
            assert!(!manager.has_pending(&owner));
            release().await;
            if releases == 1 {
                let receipt = manager.pending_delivery(&owner).await;
                assert_eq!(sequences(&receipt), [first]);
                ack(receipt).await;
                assert!(!manager.has_pending(&owner));
            }
            let last = answer(&manager, &child, job, "last").await;
            release().await;
            if complete {
                manager.test_reply(job, "last").await;
            } else {
                let failure = crate::tool::ToolError::failed("stopped");
                manager.finish(job, failure.into()).await.unwrap();
            }
            let delivered = session.store.replies(job).await.unwrap();
            for state in [manager.clone(), manager.test_replay()] {
                let receipt = state.pending_delivery(&owner).await;
                assert_eq!(envelope_ids(&receipt), [job]);
                let mut seen = Vec::from_iter(delivered.iter().map(|(_, reply)| reply.message));
                seen.extend(sequences(&receipt));
                if complete {
                    let saved = state.test_snapshot(job).await.unwrap().output.unwrap();
                    let saved = ChildResult::deserialize(saved).unwrap();
                    assert!(saved.messages.is_empty());
                    assert_eq!(saved.reply, "last");
                    seen.push(last);
                }
                assert_eq!(
                    seen,
                    [first, last],
                    "complete={complete}, releases={releases}"
                );
            }
            ack(manager.pending_delivery(&owner).await).await;
            assert!(!manager.has_pending(&owner));
        }
        assert!(!manager.test_replay().has_pending(&owner));
    }

    #[tokio::test]
    async fn message_ack_does_not_claim_lifecycle_and_resume_does_not_claim_messages() {
        let (_root, manager, owner, child, job) = child_job(true).await;
        // Replies too large to share a batch give a reply-only first receipt
        // while the question is pending.
        let bulky = "x".repeat(MESSAGE_BATCH_BYTES * 5 / 8);
        let first = commit(&manager, &child, job, &bulky).await;
        let second = commit(&manager, &child, job, &bulky).await;
        let ask = crate::job::tests::ask(&manager, job, "continue").await;
        let receipt = manager.pending_delivery(&owner).await;
        assert_eq!(sequences(&receipt), [first]);
        assert_eq!(receipt.views().len(), 0);
        ack(receipt).await;
        // Acknowledging replies never claims the question the same job is holding.
        assert_eq!(manager.pending_delivery(&owner).await.views().len(), 1);
        manager.test_finish(ask, serde_json::json!("answer")).await;
        let receipt = manager.pending_delivery(&owner).await;
        assert_eq!(receipt.views().len(), 0);
        assert_eq!(receipt.messages()[0].message, second);
        drop(receipt);
        finish(&manager, job).await;
        // A claim without the parent's delivery leaves the last reply pending.
        manager.test_claim(job).await.unwrap();
        let restored = manager.test_replay();
        assert_eq!(first_pending(&restored, &owner).await.message, second);
    }

    #[tokio::test]
    async fn invalid_association_is_refused() {
        let (_root, manager, owner, _child, job) = child_job(false).await;
        for author in [owner.child(2), owner.clone()] {
            let message = assistant("visible");
            let result = manager.commit_child_message(&author, job, message, |_| Vec::new());
            let failure = result.await.unwrap_err();
            assert!(matches!(failure, JobError::ChildOwnerMismatch(refused) if refused == job));
        }
    }
}
