//! Transient model failure recovery, usage accounting, and the records of failures
//! that may end a turn.

use super::{HarnessError, SessionRuntime, TurnContext};
use crate::session::{CoreState, Key, Wait};
use skyhook_display::identity::AgentId;
use skyhook_display::provider::protocol::Usage;
use skyhook_display::session::{AttemptFailure, AttemptRef, SessionEvent};

/// The fallback delay before a first retry, doubled per failure up to the cap.
const BACKOFF_BASE: std::time::Duration = std::time::Duration::from_secs(1);
const BACKOFF_CAP: std::time::Duration = std::time::Duration::from_secs(30);

/// Server hints take precedence over the exponential fallback, including hints
/// longer than its cap. `attempt` counts transient failures of the frozen
/// request, independently of context/validation attempts.
fn recovery_delay(
    error: &skyhook_display::provider::ProviderError,
    attempt: u64,
) -> std::time::Duration {
    error.retry_after().unwrap_or_else(|| {
        // Five doublings pass the cap; more would only overflow.
        (BACKOFF_BASE * (1 << attempt.saturating_sub(1).min(5))).min(BACKOFF_CAP)
    })
}

/// One provider attempt and its last valid cumulative usage. The two stay
/// together even when the owner drops the turn while its stream is pending.
pub(super) struct Attempt {
    pub(super) id: AttemptRef,
    pub(super) usage: Usage,
}

impl Attempt {
    pub(super) fn interrupted(self) -> FailureRecord {
        let outcome = SessionEvent::ModelAttemptInterrupted(self.id);
        FailureRecord::Journaled(self.events(outcome).collect())
    }

    pub(super) fn failed(self, failure: AttemptFailure) -> FailureRecord {
        let outcome = SessionEvent::ModelFailed {
            attempt: self.id,
            failure,
        };
        FailureRecord::Journaled(self.events(outcome).collect())
    }

    /// An attempt's usage commits with its outcome.
    pub(super) fn events(self, outcome: SessionEvent) -> impl Iterator<Item = SessionEvent> {
        SessionEvent::usage(self.id.request, self.usage)
            .into_iter()
            .chain([outcome])
    }
}

/// Records of a failure or interruption, committed on their own or with the
/// turn's end in `end_turn`. A refusal of what the turn took has none: it is
/// the turn's failure itself, journaled even when an interrupt overtook it.
pub(super) enum FailureRecord {
    Journaled(Vec<SessionEvent>),
    Refused,
}

impl FailureRecord {
    pub(super) fn compaction(
        failure: skyhook_display::session::CompactionFailure,
        error: skyhook_display::session::CompactionFault,
    ) -> Self {
        Self::Journaled(vec![SessionEvent::CompactionFailed { failure, error }])
    }

    pub(super) fn events(self, agent: &AgentId) -> impl Iterator<Item = (AgentId, SessionEvent)> {
        let events = match self {
            Self::Journaled(events) => events,
            Self::Refused => Vec::new(),
        };
        events.into_iter().map(move |event| (agent.clone(), event))
    }
}

/// A turn's answer, with why the request boundary right after it refused what
/// waited there, which `end_turn` journals while the answer stands.
pub(super) struct Answered {
    pub(super) text: String,
    pub(super) refused: Option<HarnessError>,
}

/// Why a turn's run ended short of its answer, with the record of the failure
/// that ended it when `end_turn` is to journal it.
pub(super) struct TurnError {
    pub(super) error: HarnessError,
    pub(super) record: Option<FailureRecord>,
}

impl<E: Into<HarnessError>> From<E> for TurnError {
    fn from(error: E) -> Self {
        Self {
            error: error.into(),
            record: None,
        }
    }
}

impl TurnError {
    /// A turn whose work the session refused fails with that refusal.
    pub(super) fn refused(error: HarnessError) -> Self {
        let record = Some(FailureRecord::Refused);
        Self { error, record }
    }
}

/// Only work the next request boundary can take displaces a retry. A choice
/// already in force, edited rows and automatic job deliveries do not.
pub(super) fn steering(state: &CoreState, agent: &AgentId) -> bool {
    if state.agents.queued(agent) {
        return true;
    }
    let Some(choice) = state.agents.get(agent).and_then(|facts| facts.chosen()) else {
        return false;
    };
    state
        .contracts
        .get(agent)
        .is_some_and(|contract| contract.choice() != *choice)
}

impl SessionRuntime {
    /// Wake early for explicit steering. The attempt start checks again in the
    /// core, including when the deadline won the race or was already past.
    pub(super) async fn backoff(
        &self,
        turn: &TurnContext<'_>,
        retry: tokio::time::Sleep,
    ) -> Result<(), HarnessError> {
        let agent = turn.agent.clone();
        let input = Wait::on([Key::Agent(agent.clone())], move |state| {
            steering(state, &agent).then_some(())
        });
        tokio::select! {
            biased;
            () = turn.cancellation.cancelled() => Err(HarnessError::Interrupted),
            () = retry => Ok(()),
            ready = self.store.until(input) => ready.map_err(Into::into),
        }
    }

    /// Journal a transient failure of an attempt and back off before the caller
    /// retries its frozen request (`None`). A permanent error is handed back with
    /// its record, unjournaled: the caller decides whether it ends the turn.
    ///
    /// Only the count of transient failures of the frozen request drives the backoff.
    pub(super) async fn recover_model_failure(
        &self,
        turn: &TurnContext<'_>,
        attempt: Attempt,
        transient: &mut u64,
        error: skyhook_display::provider::ProviderError,
    ) -> Result<Option<(skyhook_display::provider::ProviderError, FailureRecord)>, HarnessError>
    {
        if !error.is_retryable() {
            let record = attempt.failed(AttemptFailure::Final((&error).into()));
            return Ok(Some((error, record)));
        }
        *transient = transient.saturating_add(1);
        let delay = recovery_delay(&error, *transient);
        // The delay runs from the failure, however long its record takes to commit.
        let retry = tokio::time::sleep(delay);
        let retrying = AttemptFailure::Retrying {
            message: error.message.clone(),
            kind: error.kind(),
            delay: delay.into(),
        };
        self.record_failure(turn.agent, attempt.failed(retrying))
            .await?;
        self.backoff(turn, retry).await?;
        Ok(None)
    }

    /// Journal a failure or interruption that settles before its turn ends.
    pub(super) async fn record_failure(
        &self,
        agent: &AgentId,
        record: FailureRecord,
    ) -> Result<(), HarnessError> {
        self.store
            .append_all(record.events(agent).collect())
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    //! Exercise provider-neutral recovery through the real agent loop and durable journal.

    use std::assert_matches;
    use std::sync::{Arc, atomic::Ordering};

    use crate::agent::queue::tests::{enqueue_batch, queued, unsupported, until_held};
    use crate::agent::tests::*;
    use std::time::Duration;

    use super::*;
    use crate::session::{Schema, tests::host};
    use skyhook_display::provider::ProviderErrorKind;
    use skyhook_display::session::{ModelPurpose, Page, RequestPhase, RequestSeq};

    /// A context overflow at invocation, or after streaming text as a Messages stop does.
    fn overflow(streaming: bool) -> Step {
        let error = ProviderErrorKind::ContextWindowExceeded.error("scripted context overflow");
        if streaming {
            let text = delta("cut", ItemKind::Text, "DO NOT COMMIT");
            Step::stream(vec![Ok(text), Err(error)])
        } else {
            Step::fail(error)
        }
    }

    fn answer(text: &str) -> Step {
        Step::new(crate::agent::tests::answer(text))
    }

    struct Fixture {
        workspace: tempfile::TempDir,
        session: SessionHandle,
        script: Arc<Script>,
    }

    impl Fixture {
        async fn new(steps: impl IntoIterator<Item = Step>) -> Self {
            let workspace = tempfile::tempdir().unwrap();
            // One shared script: a retry must not reopen agents or replay tools.
            let script = Script::new(steps, &Requests::default());
            let sessions = workspace.path().join("sessions");
            let config = test_config(workspace.path(), &sessions, script.clone(), true);
            let session = open_session(&Harness::new(config).await.unwrap()).await;
            Self {
                workspace,
                session,
                script,
            }
        }

        fn records(&self) -> Vec<Arc<EventRecord>> {
            self.session.runtime.store.records()
        }
        fn requests(&self) -> Vec<Arc<Served>> {
            self.script.requests.lock().unwrap().clone()
        }

        async fn prompt(&self, text: &str) -> String {
            retrying(&self.session, self.session.prompt(text))
                .await
                .unwrap()
        }

        /// Root history as JSON, plus its number of assistant messages.
        async fn history(&self) -> (String, usize) {
            let store = &self.session.runtime.store;
            let projection = crate::session::tests::projected(store, &self.session.root).await;
            let history: Vec<_> = projection.history().map(|(message, _)| message).collect();
            let assistants = history
                .iter()
                .filter(|message| matches!(message, Message::Assistant(_)));
            let assistants = assistants.count();
            (serde_json::to_string(&history).unwrap(), assistants)
        }
    }

    /// Every retried failure as (request, next attempt, delay, error).
    fn recoveries(records: &[Arc<EventRecord>]) -> Vec<(RequestSeq, u64, u64, Failure)> {
        events!(records, SessionEvent::ModelFailed {
            attempt,
            failure: failure @ AttemptFailure::Retrying { delay, .. },
        } => (attempt.request, attempt.attempt + 1, delay.millis(), failure.failure()))
    }

    fn assert_schedule(records: &[Arc<EventRecord>], expected: &[(u64, u64)]) {
        let scheduled = recoveries(records);
        assert_eq!(scheduled.len(), expected.len());
        for ((request, next, delay, error), &(attempt, seconds)) in
            scheduled.into_iter().zip(expected)
        {
            assert_eq!((next, delay), (attempt, seconds * 1000));
            assert_eq!(error, Failure::from(&recoverable()));
            let requested = crate::session::tests::record_at(records, request.into()).unwrap();
            let purpose = crate::session::tests::request_purpose(records, requested);
            assert_eq!(purpose, Some(ModelPurpose::Agent));
        }
    }

    #[test]
    fn fallback_backoff_caps_without_overflow_and_server_hint_overrides_it() {
        let mut error = recoverable();
        let mut expected = Duration::from_secs(1);
        assert_eq!(recovery_delay(&error, 0), expected);
        for attempt in (1..=64).chain([u64::MAX]) {
            assert_eq!(recovery_delay(&error, attempt), expected);
            expected = (expected * 2).min(Duration::from_secs(30));
        }
        for hint in [0, 1234, 90_000].map(Duration::from_millis) {
            error = ProviderErrorKind::Unavailable
                .error("")
                .with_retry_after(Some(hint));
            assert_eq!(recovery_delay(&error, 1), hint);
            assert_eq!(recovery_delay(&error, u64::MAX), hint);
        }
    }

    #[tokio::test]
    async fn startup_failure_retries_the_frozen_request_and_honors_server_retry_after() {
        let error = ProviderErrorKind::RateLimited
            .error("scripted throttle")
            .with_retry_after(Some(Duration::from_secs(90)));
        let fixture = Fixture::new([Step::fail(error.clone()), answer("recovered")]).await;
        let image = skyhook_media::Attachment::Image {
            file: Some(fixture.workspace.path().join("evidence.png")),
            image: crate::tests::png(b"request image fixture").await,
        };
        let started = tokio::time::Instant::now();
        let prompt =
            fixture
                .session
                .prompt_with_options("continue", vec![image], Selection::default());
        let answer = retrying(&fixture.session, prompt).await;
        assert_eq!(answer.unwrap(), "recovered");
        // A server hint above the fallback cap is honored and journaled.
        assert!(started.elapsed() >= Duration::from_secs(90));
        let records = fixture.records();
        let scheduled = recoveries(&records).into_iter();
        let scheduled = scheduled.map(|(_, attempt, delay, error)| (attempt, delay, error));
        let expected = (
            2,
            90_000,
            Failure::Provider("scripted throttle".into(), ProviderErrorKind::RateLimited),
        );
        assert_eq!(scheduled.collect::<Vec<_>>(), [expected]);
        let requests = fixture.requests();
        assert_eq!(requests.len(), 2);
        // The retry uses the frozen hydrated request on the same context.
        assert_eq!(requests[0], requests[1]);
        assert!(requests[0].messages().any(|message| matches!(message,
            Sent::User(blocks) if blocks.iter().any(|block| matches!(block,
                SentPart::Attachment { attachment: skyhook_media::AttachmentRef::Image(image) }
                    if requests[0].blobs.get(&image.blob).is_ok())))));
        assert_eq!(fixture.script.opened.load(Ordering::SeqCst), 1);
        let (history, assistants) = fixture.history().await;
        assert_eq!(assistants, 1);
        assert!(!history.contains("scripted throttle"));
        fixture.session.shutdown().await.unwrap();
    }

    /// Fail at startup and after each prefix of a stream, including complete tool
    /// arguments. Only usage survives a failed attempt. After the accepted write,
    /// retries must keep its result and restart the attempt counter and backoff.
    #[tokio::test]
    async fn retries_either_side_of_a_tool_preserve_only_committed_work() {
        let observed = usage(71, 13, 5);
        let discarded = json!({"path":"must-not-exist", "content":"bad"});
        let stream = [
            ResponseEvent::Usage(observed),
            delta("partial", ItemKind::Text, "DO NOT COMMIT"),
            delta("discarded", ItemKind::ToolCall, &discarded.to_string()),
        ];
        let failures = (1..=stream.len()).map(|end| {
            let mut prefix = stream[..end].iter().cloned().map(Ok).collect::<Vec<_>>();
            prefix.push(Err(recoverable()));
            Step::stream(prefix)
        });
        let write = json!({"path":"successful-tool", "content":"committed"});
        let write = Step::new(response(vec![tool_call(0, "write", "write", write)]));
        let steps = [Step::fail(recoverable())].into_iter().chain(failures);
        let fixture = Fixture::new(steps.chain([
            write,
            Step::fail(recoverable()),
            Step::fail(recoverable()),
            answer("done"),
        ]))
        .await;
        assert_eq!(fixture.prompt("write once").await, "done");
        let workspace = fixture.workspace.path();
        assert!(!workspace.join("must-not-exist").exists());
        let written = std::fs::read_to_string(workspace.join("successful-tool")).unwrap();
        assert_eq!(written, "committed");
        let (history, _) = fixture.history().await;
        for marker in ["DO NOT COMMIT", "discarded", "must-not-exist"] {
            assert!(!history.contains(marker), "{history}");
        }
        let records = fixture.records();
        assert_eq!(count!(&records, SessionEvent::JobCreated { .. }), 1);
        assert_schedule(&records, &[(2, 1), (3, 2), (4, 4), (5, 8), (2, 1), (3, 2)]);
        let reported =
            events!(&records, SessionEvent::Usage { request, usage } => (*request, *usage));
        let started = events!(&records, SessionEvent::ModelAttemptStarted(attempt) => *attempt);
        assert_eq!(reported, [(started[0].request, observed); 3]);
        assert_eq!(
            crate::session::tests::fold(&records).usage(),
            usage(3 * 71, 3 * 13, 3 * 5)
        );

        assert_eq!(count!(&records, SessionEvent::ModelRequested { .. }), 2);
        let requests = fixture.requests();
        assert_eq!(requests.len(), 8);
        assert_eq!(started.len(), requests.len());
        let store = fixture.session.store();
        for (range, tools) in [(0..5, 0), (5..8, 1)] {
            let first = range.start;
            let request = started[first].request;
            let (_, replayed) = store.reconstruct_model_request(request).await.unwrap();
            let results = replayed.messages().filter(|m| matches!(m, Sent::Tool(_)));
            assert_eq!(results.count(), tools);
            for (attempt, i) in (1..).zip(range) {
                assert_eq!(started[i], AttemptRef { request, attempt });
                assert_eq!(requests[i].request, replayed);
                assert_eq!(requests[i].context_id, requests[first].context_id);
            }
        }
        fixture.session.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn empty_responses_are_retried_and_never_committed() {
        let observed = usage(40, 7, 0);
        let text = |text| AssistantItem::text("empty", 0, text);
        // Nothing, empty or whitespace text, or reasoning alone: no answer and no call.
        let empties = [
            Vec::new(),
            vec![text("")],
            vec![text("   ")],
            vec![AssistantItem::reasoning("thought", 0, "private", None)],
        ];
        let steps = empties.into_iter().map(|items| {
            let mut events = vec![ResponseEvent::Usage(observed)];
            events.extend(response(items));
            Step::new(events)
        });
        let fixture = Fixture::new(steps.chain([answer("recovered")])).await;
        assert_eq!(fixture.prompt("hello").await, "recovered");
        let records = fixture.records();
        let empty = Failure::Provider(
            "provider returned no assistant content".into(),
            ProviderErrorKind::EmptyResponse,
        );
        let scheduled = recoveries(&records);
        let retried = scheduled
            .iter()
            .map(|(_, attempt, _, failure)| (*attempt, failure));
        let expected = [2, 3, 4, 5].map(|attempt| (attempt, &empty));
        assert_eq!(retried.collect::<Vec<_>>(), expected);
        // Each discarded attempt keeps the usage it reported.
        let request = scheduled[0].0;
        let reported = events!(&records, SessionEvent::Usage { request: at, usage } if *at == request => *usage);
        assert_eq!(reported, [observed; 4]);
        let requests = fixture.requests();
        assert!(requests.array_windows().all(|[a, b]| a == b));
        let (history, assistants) = fixture.history().await;
        assert_eq!(assistants, 1);
        assert!(!history.contains("private"));
        fixture.session.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn interrupt_during_backoff_prevents_the_next_invocation() {
        // The failure backs off for longer than any test runs.
        let fixture = Fixture::new([Step::fail(unavailable()), answer("must not run")]).await;
        let mut events = fixture.session.runtime.store.observe().updates;
        let prompt = spawn_prompt(&fixture.session, "recover then cancel");
        let retrying = next_recovery(&mut events).await;
        fixture.session.interrupt().await;
        assert!(bounded(prompt).await.unwrap().is_err());
        // The interrupted turn's end closes the request it left retrying.
        let SessionEvent::ModelFailed { attempt, .. } = retrying.event else {
            unreachable!("a recovery is a retried failure")
        };
        let requests = fixture.session.store().observe().snapshot.requests;
        let phase = &requests.get(attempt.request).unwrap().phase;
        assert_matches!(
            phase,
            skyhook_display::session::RequestPhase::Interrupted {
                attempt: Some(1),
                ..
            }
        );
        assert_eq!(fixture.requests().len(), 1);
        assert_eq!(fixture.script.remaining(), 1);
        fixture.session.shutdown().await.unwrap();
        assert_eq!(fixture.requests().len(), 1);
    }

    #[tokio::test]
    async fn child_recovery_keeps_the_same_owner_job_and_does_not_fail_the_agent() {
        let fixture = Fixture::new([Step::fail(recoverable()), answer("child recovered")]).await;
        let session = &fixture.session;
        let (child, owner) = spawned_child(session).await;
        let mut events = session.runtime.store.observe().updates;
        let (done, received) = oneshot::channel();
        let recover = input("recover", Default::default(), Some(done));
        let received = retrying(session, async {
            send(session, &child, recover).await;
            assert_eq!(next_recovery(&mut events).await.agent, child);
            let state = session.runtime.jobs.snapshot(owner).await.unwrap().state;
            assert_eq!(state, skyhook_display::job::JobState::Running);
            bounded(received).await
        });
        assert_eq!(received.await.unwrap().unwrap(), "child recovered");
        while let Ok(event) = events.try_recv() {
            assert!(
                !matches!(event.event, RuntimeEvent::Activity { agent, activity: Some(activity) } if agent == child && activity.state.is_retryable())
            );
        }
        let requests = fixture.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0], requests[1]);
        assert_eq!(requests[0].context_id, ContextId::from(&child));
        let records = fixture.records();
        assert_eq!(count!(&records, SessionEvent::JobCreated { .. }), 1);
        let child_records = records.iter().filter(|record| record.agent == child);
        assert_eq!(count!(child_records, SessionEvent::AgentInterrupted), 0);
        let opened = fixture.script.opened.load(Ordering::SeqCst);
        assert_eq!(opened, 2, "root plus the original child context");
        fixture.session.shutdown().await.unwrap();
    }

    fn unavailable() -> skyhook_display::provider::ProviderError {
        ProviderErrorKind::Unavailable
            .error("down")
            .with_retry_after(Some(Duration::from_secs(3600)))
    }

    #[tokio::test]
    async fn queued_correction_interrupts_backoff_without_replaying_committed_work() {
        let write = json!({"path":"successful-tool", "content":"committed"});
        let write = Step::new(response(vec![tool_call(0, "write", "write", write)]));
        let observed = usage(17, 3, 1);
        let failure = Step::stream(vec![
            Ok(ResponseEvent::Usage(observed)),
            Ok(delta("discarded", ItemKind::Text, "stale answer")),
            Err(unavailable()),
        ]);
        let fixture = Fixture::new([write, failure, answer("corrected")]).await;
        let mut events = fixture.session.runtime.store.observe().updates;
        let turn = spawn_prompt(&fixture.session, "write once");
        next_recovery(&mut events).await;
        enqueue_batch(&fixture.session, vec![queued("correction", vec![], None)]).await;
        assert_eq!(bounded(turn).await.unwrap().unwrap(), "corrected");
        let records = fixture.records();
        assert_eq!(count!(&records, SessionEvent::JobCreated { .. }), 1);
        assert_eq!(crate::session::tests::fold(&records).usage(), observed);
        let started = events!(&records, SessionEvent::ModelAttemptStarted(attempt) => *attempt);
        assert_eq!(started.len(), 3);
        assert_ne!(started[1].request, started[2].request);
        assert_eq!(started[2].attempt, 1);
        let store = fixture.session.store();
        let (rows, _) = store
            .requests(&fixture.session.root, Page::First.into(), 3)
            .await
            .unwrap();
        let (_, old) = rows
            .iter()
            .find(|(seq, _)| *seq == started[1].request)
            .unwrap();
        assert_matches!(
            old.phase,
            RequestPhase::Interrupted {
                attempt: Some(1),
                ..
            }
        );
        assert_eq!(old.usage, observed);
        let requests = fixture.requests();
        for i in [1, 2] {
            let replayed = store.reconstruct_model_request(started[i].request);
            let (_, replayed) = replayed.await.unwrap();
            assert_eq!(requests[i].request, replayed);
            let results = replayed.messages().filter(|m| matches!(m, Sent::Tool(_)));
            assert_eq!(results.count(), 1);
            let history = rendered(&replayed);
            assert_eq!(history.matches("correction").count(), i - 1);
            assert!(!history.contains("stale answer"));
        }
        fixture.session.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn refused_correction_holds_input_and_settles_the_retry() {
        let (_workspace, _, session) = stepped_session([Step::fail(unavailable())]).await;
        let mut events = session.store().observe().updates;
        let turn = spawn_prompt(&session, "initial");
        next_recovery(&mut events).await;
        let image = queued("correction", vec![unsupported().await], None);
        enqueue_batch(&session, vec![image]).await;
        assert_matches!(
            bounded(turn).await.unwrap(),
            Err(HarnessError::ImagesUnsupported(_))
        );
        until_held(&session, &["correction"]).await;
        let (rows, _) = session
            .store()
            .requests(&session.root, Page::First.into(), 1)
            .await
            .unwrap();
        assert_matches!(
            rows[0].1.phase,
            RequestPhase::Interrupted {
                attempt: Some(1),
                ..
            }
        );
        shutdown_session(session).await;
    }

    #[tokio::test]
    async fn model_switch_steers_an_empty_response_retry() {
        let workspace = tempfile::tempdir().unwrap();
        let empty = Step::new(response(Vec::new())).gated();
        let steps = [empty, answer("done")];
        let script = Script::new(steps, &Requests::default());
        let other = ("other", crate::tests::profile("other", false));
        let config = serving(workspace.path(), script.clone(), [other]);
        let session = open_session(&Harness::new(config).await.unwrap()).await;
        let mut events = session.runtime.store.observe().updates;
        let turn = spawn_prompt(&session, "initial");
        script.request(0).await;
        // Already waiting as the stream ends. The attempt still settles normally.
        bounded(session.activate_on(&model_choice("other")))
            .await
            .unwrap();
        script.release(0);
        next_recovery(&mut events).await;
        assert_eq!(script.request(1).await.model.as_str(), "other");
        assert_eq!(bounded(turn).await.unwrap().unwrap(), "done");
        let records = session.store().records();
        assert_eq!(count!(&records, SessionEvent::ModelChanged { .. }), 1);
        assert_eq!(assistant_commits(&records), 1);
        shutdown_session(session).await;
    }

    #[tokio::test]
    async fn correction_during_summary_backoff_keeps_the_overflow() {
        let fixture = Fixture::new([
            overflow(false),
            Step::fail(unavailable()),
            answer("invalid summary").gated(),
            answer(&summary_json().to_string()),
            answer("done"),
        ])
        .await;
        let mut events = fixture.session.runtime.store.observe().updates;
        let turn = spawn_prompt(&fixture.session, "initial");
        next_recovery(&mut events).await;
        enqueue_batch(
            &fixture.session,
            vec![queued("new direction", vec![], None)],
        )
        .await;
        let next = fixture.script.request(2).await;
        assert!(next.response_schema.is_some());
        assert!(rendered(&next).contains("new direction"));
        // Validation would retry with a fresh request. Steering displaces that
        // entire request, not just its first attempt.
        enqueue_batch(&fixture.session, vec![queued("revision", vec![], None)]).await;
        until_queued(&fixture.session, &fixture.session.root).await;
        fixture.script.release(2);
        let next = fixture.script.request(3).await;
        assert!(next.response_schema.is_some());
        assert!(rendered(&next).contains("revision"));
        assert_eq!(bounded(turn).await.unwrap().unwrap(), "done");
        let records = fixture.records();
        assert_eq!(count!(&records, SessionEvent::Compaction { .. }), 1);
        assert_eq!(
            count!(&records, SessionEvent::ModelRequested { .. }),
            fixture.requests().len()
        );
        fixture.session.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn transient_retries_do_not_exhaust_context_compaction_budget() {
        let fixture = Fixture::new((0..4).map(|_| Step::fail(recoverable())).chain([
            overflow(false),
            answer(&summary_json().to_string()),
            Step::fail(recoverable()),
            answer("recovered after compaction"),
        ]))
        .await;
        let answer = fixture.prompt("continue").await;
        assert_eq!(answer, "recovered after compaction");
        // Summarization and retries keep the agent's context.
        let opened = fixture
            .script
            .opened
            .load(std::sync::atomic::Ordering::SeqCst);
        assert_eq!(opened, 1);
        let requests = fixture.requests();
        assert_eq!(requests.len(), 8);
        let summaries = requests
            .iter()
            .filter(|request| request.response_schema.is_some());
        assert_eq!(summaries.count(), 1);
        assert!(requests[..5].array_windows().all(|[a, b]| a == b));
        assert_ne!(requests[4], requests[6]);
        assert_eq!(requests[6], requests[7]);
        assert_eq!(fixture.script.remaining(), 0);
        let records = fixture.records();
        assert_schedule(&records, &[(2, 1), (3, 2), (4, 4), (5, 8), (7, 1)]);
        assert_eq!(count!(&records, SessionEvent::Compaction { .. }), 1);
        assert_eq!(count!(&records, SessionEvent::JobCreated { .. }), 0);
        fixture.session.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn only_a_switch_at_the_boundary_clears_an_overflow() {
        for (model, selected_mode, compact) in [
            (None, None, true),
            (Some("test"), None, true),
            (Some("other"), None, false),
            (None, Some("review"), false),
        ] {
            let workspace = tempfile::tempdir().unwrap();
            let summary = compact.then(|| answer(&summary_json().to_string()));
            let steps = [overflow(false).gated()]
                .into_iter()
                .chain(summary)
                .chain([answer("done")]);
            let script = Script::new(steps, &Requests::default());
            let other = ("other", crate::tests::profile("other", false));
            let mut config = serving(workspace.path(), script.clone(), [other]);
            config
                .modes
                .modes
                .insert(mode_name("review"), mode(&[Capability::Read], None));
            let session = open_session(&Harness::new(config).await.unwrap()).await;
            let turn = spawn_prompt(&session, "initial");
            script.request(0).await;
            let queued = Queued {
                text: "joined at overflow".into(),
                choice: model.map(model_choice),
                mode: selected_mode.map(mode_name),
                ..Default::default()
            };
            enqueue_batch(&session, vec![queued]).await;
            until_queued(&session, &session.root).await;
            script.release(0);
            let next = script.request(1).await;
            assert_eq!(next.model.as_str(), model.unwrap_or("test"));
            assert_eq!(
                next.response_schema.is_some(),
                compact,
                "{model:?} {selected_mode:?}"
            );
            assert!(rendered(&next).contains("joined at overflow"));
            assert_eq!(bounded(turn).await.unwrap().unwrap(), "done");
            shutdown_session(session).await;
        }
    }

    #[tokio::test]
    async fn context_overflows_compact_even_after_streamed_output_up_to_three_failures() {
        for streaming in [false, true] {
            let summary = || answer(&summary_json().to_string());
            let fixture = Fixture::new([
                overflow(streaming),
                summary(),
                overflow(streaming),
                summary(),
                overflow(streaming),
                answer("must not run"),
            ])
            .await;
            let error = fixture.session.prompt("continue").await.unwrap_err();
            assert_matches!(&error, HarnessError::Provider(error)
                if error.kind() == ProviderErrorKind::ContextWindowExceeded);
            let requests = fixture.requests();
            assert_eq!(
                requests.len(),
                5,
                "three context failures and two summaries"
            );
            assert_eq!(fixture.script.remaining(), 1);
            let records = fixture.records();
            assert!(recoveries(&records).is_empty());
            assert_eq!(count!(&records, SessionEvent::ModelFailed { .. }), 3);
            let summaries = requests
                .iter()
                .filter(|sent| sent.response_schema.is_some());
            assert_eq!(summaries.count(), 2);
            // Text streamed before an overflow is discarded with the attempt.
            assert!(
                requests
                    .iter()
                    .all(|sent| !rendered(sent).contains("DO NOT"))
            );
            assert_eq!(fixture.history().await.1, 0);
            fixture.session.shutdown().await.unwrap();
        }
    }

    /// A separate reader sees only committed transactions: the attempt start is
    /// durable, and replays to what was sent, before the provider is invoked.
    #[tokio::test]
    async fn failed_provider_call_is_journaled_before_invocation() {
        let steps = [Step::fail(ProviderErrorKind::Protocol.error("refused")).gated()];
        let fixture = Fixture::new(steps).await;
        let sessions = fixture.workspace.path().join("sessions");
        let session = &fixture.session;
        let prompt = spawn_prompt(session, "test failure");
        let request = fixture.script.request(0).await;
        let records =
            SessionStore::read_records(&sessions, session.id(), &host(), Schema::JOURNAL).await;
        let records = records.unwrap();
        let SessionEvent::ModelAttemptStarted(AttemptRef {
            request: sequence,
            attempt: 1,
        }) = records.last().unwrap().event
        else {
            panic!("attempt start must be durable before invocation");
        };
        let reconstructed = session.runtime.store.reconstruct_model_request(sequence);
        assert_eq!(reconstructed.await.unwrap(), (model_ref("test"), request));
        fixture.script.release(0);
        assert_matches!(bounded(prompt).await.unwrap(), Err(HarnessError::Provider(error))
            if error.kind() == ProviderErrorKind::Protocol);
        session.shutdown().await.unwrap();
    }
}
