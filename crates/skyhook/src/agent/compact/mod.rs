//! Runtime orchestration for transactional compaction. Original messages remain journaled.

use std::{collections::BTreeSet, num::NonZeroU64};

use super::{
    AgentContext, HarnessError, SessionRuntime, TurnContext,
    recovery::{FailureRecord, TurnError},
};
use skyhook_base::job::JobId;
use skyhook_display::{
    provider::{ProviderErrorKind, model::ModelProfile},
    session::{AttemptRef, CompactionFailure, CompactionTrigger, MessageSeq},
};

/// Context/validation recovery is bounded independently of transient retries.
pub(super) const MAX_COMPACTION_ATTEMPTS: u8 = 3;
/// Each validation retry waits this much longer than the one before.
pub(super) const RETRY_BACKOFF: std::time::Duration = std::time::Duration::from_millis(100);

mod checkpoint;
mod retention;
pub(super) mod summary;

/// What survives a fresh summary request, even if a job finished during the last one.
#[derive(Default)]
struct Compaction {
    model_attempt: Option<AttemptRef>,
    fit: SummaryFit,
    ceiling: Option<NonZeroU64>,
    origins: BTreeSet<MessageSeq>,
    host_jobs: BTreeSet<JobId>,
}

/// How a summary request is shrunk after one overflowed the context window: each stage
/// changes something that can make the next fit.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum SummaryFit {
    #[default]
    Full,
    /// Half the output reserve.
    HalfReserve,
    /// Half the output reserve, with the older half after the opening exchange
    /// reduced to dialogue (`Projection::trim`).
    HalfHistory,
}

impl Compaction {
    /// Without a sent limit the reported occupancy left no room at all, which a
    /// smaller reserve cannot fix, so history goes first.
    fn overflow(&mut self) {
        self.fit = match self.fit {
            SummaryFit::Full if self.ceiling.is_some() => SummaryFit::HalfReserve,
            _ => SummaryFit::HalfHistory,
        };
    }
}

impl SummaryFit {
    /// Fit the configured output within the space the reported occupancy leaves.
    /// Dropping history on retry must not raise the limit again.
    fn output(
        self,
        profile: &ModelProfile,
        occupied: u64,
        ceiling: Option<NonZeroU64>,
    ) -> Result<NonZeroU64, HarnessError> {
        let available = profile.max_context.get().saturating_sub(occupied);
        let limit = NonZeroU64::new(profile.max_output.get().min(available)).ok_or_else(|| {
            ProviderErrorKind::ContextWindowExceeded.error(
                "compaction summary leaves no room for output within the model context window",
            )
        })?;
        let limit = match self {
            SummaryFit::Full => limit,
            SummaryFit::HalfReserve | SummaryFit::HalfHistory => {
                NonZeroU64::new(limit.get() / 2).unwrap_or(limit)
            }
        };
        Ok(ceiling.map_or(limit, |ceiling| limit.min(ceiling)))
    }
}

pub(super) enum Compacted {
    Installed,
    Steered,
}

impl SessionRuntime {
    /// Install a valid checkpoint, retrying recoverable summary failures. A failure
    /// that ends the turn, unless an interrupt, is handed back with its record.
    pub(super) async fn compact_history(
        &self,
        turn: &mut TurnContext<'_>,
        context: &mut AgentContext,
        trigger: CompactionTrigger,
    ) -> Result<Compacted, TurnError> {
        let mut round = Compaction::default();
        for attempt in 1..=MAX_COMPACTION_ATTEMPTS {
            let previous = round.model_attempt;
            let result = self.compact_inner(turn, context, trigger, &mut round).await;
            // A request commits with its first attempt. A failure before that
            // commit must not name a previous round's attempt.
            let failure = match round.model_attempt {
                Some(id) if Some(id) != previous => CompactionFailure::Attempted(id),
                _ => CompactionFailure::BeforeRequest,
            };
            match result {
                Ok(outcome) => return Ok(outcome),
                // Refused before it requested anything, the turn ends interrupted
                // with no compaction to fail.
                Err(HarnessError::Interrupted) if failure == CompactionFailure::BeforeRequest => {
                    return Err(HarnessError::Interrupted.into());
                }
                Err(error) => {
                    use skyhook_display::session::CompactionFault;
                    let fault = CompactionFault::from(&error);
                    let ends = !fault.retryable() || attempt == MAX_COMPACTION_ATTEMPTS;
                    if fault == CompactionFault::Overflowed {
                        round.overflow();
                    }
                    let interrupted = fault == CompactionFault::Interrupted;
                    let record = FailureRecord::compaction(failure, fault);
                    if ends && !interrupted {
                        let record = Some(record);
                        return Err(TurnError { error, record });
                    }
                    // The backoff runs from the failure, however long its record takes to commit.
                    let backoff = tokio::time::sleep(RETRY_BACKOFF * u32::from(attempt));
                    self.record_failure(turn.agent, record).await?;
                    if ends {
                        return Err(error.into());
                    }
                    self.backoff(turn, backoff).await?;
                }
            }
        }
        unreachable!("bounded attempts return a result")
    }
}

#[cfg(test)]
mod tests {
    use std::{assert_matches, sync::Arc};

    use serde_json::json;
    use tokio_util::sync::CancellationToken;

    use super::{SummaryFit, TurnError};
    use crate::agent::tests::Served;
    pub(super) use crate::agent::tests::{
        Requests, Script, Sent, Step, answer, bounded, count, cut, events, interrupt_on, model_ref,
        open_session, recoverable, response, retrying, set_root_turn, spawn_prompt, summary_json,
        test_config, todo, until_queued, usage,
    };
    use crate::agent::{HarnessError, SessionHandle, Turn, TurnContext};
    use skyhook_display::provider::model::StateMode;
    use skyhook_display::{
        provider::{
            ProviderErrorKind,
            protocol::{AssistantItem, CutReason, ResponseEvent, ToolCall, Usage},
        },
        session::{
            CompactionFault, CompactionTrigger, Message, SessionEvent, TodoStatus, UserPart,
        },
    };

    /// The summary's output limit is the configured one within the space the completed
    /// response's reported occupancy leaves; no space left fails as an overflow.
    #[test]
    fn summary_output_limit_fits_the_reported_occupancy() {
        let mut profile = crate::tests::profile("test", false);
        profile.max_context = crate::tests::limit(1_000);
        for reserve in [1, 400, 999] {
            profile.max_output = crate::tests::limit(reserve);
            for used in (0..=1_001).chain([u64::MAX]) {
                match SummaryFit::Full.output(&profile, used, None) {
                    Ok(limit) => {
                        let limit = limit.get();
                        assert!(limit <= reserve && used + limit <= 1_000);
                        assert!(limit == reserve || used + limit == 1_000);
                    }
                    Err(error) => {
                        assert!(used >= 1_000);
                        assert_matches!(error, HarnessError::Provider(error)
                            if error.kind() == ProviderErrorKind::ContextWindowExceeded);
                    }
                }
            }
        }
    }

    /// A summary answer after reasoning, which must not enter the continuation.
    pub(super) fn summary(text: impl std::fmt::Display) -> Vec<ResponseEvent> {
        let reasoning =
            "Reasoning before the answer is not JSON and must not enter the continuation.";
        response(vec![
            AssistantItem::reasoning("reasoning/0", 0, reasoning, None),
            AssistantItem::text("text/1", 1, text.to_string()),
        ])
    }

    /// Streams `usage`, then holds until released.
    pub(super) fn held_after(usage: Usage) -> Step {
        let mut events = vec![ResponseEvent::Usage(usage)];
        events.extend(answer("never released"));
        Step::new(events).midstream()
    }

    pub(super) struct Fixture {
        pub(super) workspace: tempfile::TempDir,
        pub(super) session: SessionHandle,
        pub(super) script: Arc<Script>,
    }

    impl Fixture {
        /// A session that answered one research prompt; `steps` serve what follows,
        /// from step 1.
        pub(super) async fn new(steps: impl IntoIterator<Item = Step>) -> Self {
            Self::with_state_mode(steps, StateMode::default()).await
        }

        /// A fixture whose model receives runtime state as `state_mode` directs.
        pub(super) async fn with_state_mode(
            steps: impl IntoIterator<Item = Step>,
            state_mode: StateMode,
        ) -> Self {
            let workspace = tempfile::tempdir().unwrap();
            let steps = [Step::new(answer("done"))].into_iter().chain(steps);
            let script = Script::new(steps, &Requests::default());
            let sessions = workspace.path().join("sessions");
            let mut config = test_config(workspace.path(), &sessions, script.clone(), false);
            config.models[&model_ref("test")].profile.state_mode = state_mode;
            let harness = crate::agent::Harness::new(config).await.unwrap();
            let session = open_session(&harness).await;
            session
                .prompt("Research the existing task and preserve its constraints.")
                .await
                .unwrap();
            Self {
                workspace,
                session,
                script,
            }
        }

        pub(super) fn requests(&self) -> Vec<Arc<Served>> {
            self.script.requests.lock().unwrap().clone()
        }

        pub(super) async fn add_input(&self) {
            let text = "Continue the existing task.".into();
            let next = Message::User(vec![UserPart::Text { text }]);
            self.session
                .runtime
                .commit(&self.session.root, next)
                .await
                .unwrap();
        }

        pub(super) fn records(&self) -> Vec<Arc<skyhook_display::session::EventRecord>> {
            self.session.runtime.store.records()
        }

        pub(super) async fn history(&self) -> crate::session::Projection {
            crate::session::tests::projected(&self.session.runtime.store, &self.session.root).await
        }

        pub(super) async fn compact(&self) -> Result<(), HarnessError> {
            let compacted = self.compact_for(CompactionTrigger::Overflow).await;
            compacted.map_err(|failed| failed.error)
        }

        /// Compact for `trigger` as a turn of the root's own, which an interrupt
        /// stops as it would any. The record of a failure that would end the turn
        /// comes back unjournaled, as the turn's end journals it.
        pub(super) async fn compact_for(
            &self,
            trigger: CompactionTrigger,
        ) -> Result<(), TurnError> {
            let runtime = &self.session.runtime;
            let agent = &self.session.root;
            let (contract, mut capabilities) = runtime
                .held(agent, |contract, capabilities| {
                    (contract.clone(), capabilities)
                })
                .unwrap();
            let depth = runtime.agents(|agents| agents[agent].available_depth);
            let (_, model) = contract
                .context
                .as_deref()
                .expect("a request precedes compaction");
            let conversation = runtime
                .open_conversation(agent, model.profile.clone())
                .unwrap();
            let surface = crate::agent::context::Surface {
                system: runtime
                    .system_prompt(
                        agent,
                        &contract.location,
                        (depth, &capabilities),
                        contract.mode.as_ref(),
                        runtime.router.root().known_facts(),
                    )
                    .await
                    .unwrap(),
                tools: model.tools.clone(),
            };
            let (mut context, _) = crate::agent::AgentContext::open(
                agent,
                conversation,
                Some(surface),
                &runtime.store,
            )
            .await
            .unwrap();
            let cancellation = CancellationToken::new();
            let mut turn = TurnContext {
                agent,
                owner_job: None,
                cancellation: &cancellation,
                location: &contract.location,
                streaming: None,
                capabilities: &mut capabilities,
            };
            let (root, token) = (agent.clone(), cancellation.clone());
            runtime.store.enqueue(move |state| {
                let facts = state.agents.get_mut(&root).expect("the root runs");
                facts.turn_token = token;
                facts.set_turn(Turn::Busy);
            });
            let compacted = runtime
                .compact_history(&mut turn, &mut context, trigger)
                .await;
            set_root_turn(&self.session, Turn::Idle);
            compacted.map(drop)
        }
    }

    /// An interrupt that lands as the summary's request commits, or once it is sent,
    /// fails the round on its attempt, the last thing sent: the request commits with
    /// its first attempt. The failure names only an attempt that committed.
    #[tokio::test]
    async fn an_interrupt_either_side_of_a_summary_attempt_start_fails_on_what_committed() {
        use skyhook_display::provider::protocol::HistoryLifetime;
        let summarizing: fn(&SessionEvent) -> bool = |event| {
            matches!(event, SessionEvent::ModelRequested { history_lifetime, .. }
                if *history_lifetime == HistoryLifetime::Detached)
        };
        for started in [false, true] {
            let overflow = ProviderErrorKind::ContextWindowExceeded.error("prompt is too long");
            let steps = [
                Step::stream(vec![Err(overflow)]),
                Step::new(summary(summary_json())).gated(),
            ];
            let fixture = Fixture::new(steps).await;
            let session = &fixture.session;
            let behind = match started {
                true => None,
                false => Some(interrupt_on(session, &session.root, summarizing).await),
            };
            let prompt = spawn_prompt(session, "Continue.");
            let interrupted = match behind {
                Some(interrupted) => bounded(interrupted).await,
                None => {
                    fixture.script.request(2).await;
                    session.interrupt().await
                }
            };
            assert_eq!(interrupted, 1);
            let interrupted = bounded(prompt).await.unwrap();
            assert_matches!(interrupted, Err(HarnessError::Interrupted));
            let records = fixture.records();
            let failed = events!(&records, SessionEvent::CompactionFailed { failure, error }
                => (*failure, error.clone()));
            let [(failure, CompactionFault::Interrupted)] = failed[..] else {
                panic!("{started}: {failed:?}")
            };
            let attempts = events!(&records, SessionEvent::ModelAttemptStarted(attempt)
                if Some(attempt.request) == failure.request() => *attempt);
            assert!(failure.attempt().is_some(), "{started}");
            assert_eq!(failure.attempt(), attempts.last().copied(), "{started}");
            fixture.session.shutdown().await.unwrap();
        }
    }

    /// An interrupt that lands once the summary is in, before its checkpoint
    /// commits, installs nothing: the round fails interrupted.
    #[tokio::test]
    async fn an_interrupt_before_the_checkpoint_commits_installs_nothing() {
        let mut summarized = summary(summary_json());
        let end = summarized.pop().unwrap();
        summarized.extend([ResponseEvent::Usage(usage(1, 0, 1)), end]);
        let fixture = Fixture::new([Step::new(summarized)]).await;
        let used: fn(&SessionEvent) -> bool = |event| matches!(event, SessionEvent::Usage { .. });
        let interrupted = interrupt_on(&fixture.session, &fixture.session.root, used).await;
        let (result, stopped) =
            bounded(async { tokio::join!(fixture.compact(), interrupted) }).await;
        assert_eq!(stopped, 1);
        assert!(
            matches!(result, Err(HarnessError::Interrupted)),
            "{result:?}"
        );
        let records = fixture.records();
        assert_eq!(count!(&records, SessionEvent::Compaction { .. }), 0);
        let failed =
            events!(&records, SessionEvent::CompactionFailed { error, .. } => error.clone());
        assert_eq!(failed, [CompactionFault::Interrupted]);
        fixture.session.shutdown().await.unwrap();
    }

    /// An interrupt that lands right behind a queued batch joining at the boundary
    /// an overflow sent the turn back to ends it before its compaction journals
    /// anything: no summary context, request or failure.
    #[tokio::test]
    async fn an_interrupt_behind_a_join_ends_the_turn_before_its_compaction_journals() {
        let overflow = ProviderErrorKind::ContextWindowExceeded.error("prompt is too long");
        let steps = [
            Step::fail(overflow).gated(),
            Step::new(answer("unrequested")),
        ];
        let fixture = Fixture::new(steps).await;
        let session = &fixture.session;
        let prompt = spawn_prompt(session, "Continue.");
        fixture.script.request(1).await;
        let queued = skyhook_display::Queued {
            text: "joined".into(),
            ..Default::default()
        };
        let seen = session.store().revision();
        crate::agent::tests::enqueue_at(
            session,
            vec![queued],
            skyhook_display::agent::Seen::At(seen),
        )
        .await
        .unwrap();
        until_queued(session, &session.root).await;
        let joined: fn(&SessionEvent) -> bool = |event| {
            matches!(
                event,
                SessionEvent::MessageCommitted {
                    message: Message::User(_)
                }
            )
        };
        let interrupted = interrupt_on(session, &session.root, joined).await;
        let from = fixture.records().len();
        fixture.script.release(1);
        assert_eq!(bounded(interrupted).await, 1);
        let interrupted = bounded(prompt).await.unwrap();
        assert!(
            matches!(interrupted, Err(HarnessError::Interrupted)),
            "{interrupted:?}"
        );
        let records = fixture.records();
        let compacting = records[from..].iter().filter(|record| {
            matches!(
                &record.event,
                SessionEvent::ModelContext { .. }
                    | SessionEvent::ModelRequested { .. }
                    | SessionEvent::CompactionFailed { .. }
            )
        });
        assert_eq!(compacting.count(), 0, "{:#?}", &records[from..]);
        fixture.session.shutdown().await.unwrap();
    }

    /// The fault of the compaction failure that ends a turn, carried for its end.
    fn final_fault(
        compacted: Result<(), TurnError>,
        agent: &skyhook_display::identity::AgentId,
    ) -> CompactionFault {
        let Err(TurnError {
            record: Some(record),
            ..
        }) = compacted
        else {
            panic!("compaction did not fail for good");
        };
        let faults = record.events(agent).filter_map(|(_, event)| match event {
            SessionEvent::CompactionFailed { error, .. } => Some(error),
            _ => None,
        });
        let [fault] = faults.collect::<Vec<_>>().try_into().unwrap();
        fault
    }

    /// A summary that fails for good ends the turn on its compaction failure, which
    /// commits right ahead of the turn's end and is reported by its request, live
    /// and once reopened: whether the failure settles the request, as a refused
    /// summary's does, or the summary's own model failure settled it first.
    #[tokio::test]
    async fn a_summary_failing_for_good_ends_the_turn_on_its_compaction_failure() {
        let partial = vec![AssistantItem::text("text/0", 0, "partial")];
        let refused = Step::new(cut(partial, CutReason::Refusal));
        let rejected = Step::fail(ProviderErrorKind::InvalidRequest.error("summary rejected"));
        for failing in [refused, rejected] {
            let overflow = ProviderErrorKind::ContextWindowExceeded.error("prompt is too long");
            let fixture = Fixture::new([Step::stream(vec![Err(overflow)]), failing]).await;
            let error = fixture.session.prompt("Continue.").await.unwrap_err();
            assert!(!matches!(error, HarnessError::Interrupted), "{error}");
            let records = fixture.records();
            let compaction = records
                .iter()
                .rposition(|record| matches!(record.event, SessionEvent::CompactionFailed { .. }));
            let ended = &records[compaction.unwrap() + 1];
            assert!(
                matches!(ended.event, SessionEvent::AgentFailed { .. }),
                "{:?}",
                ended.event
            );
            let ledger = crate::session::tests::fold(&records);
            let ended = ledger.facts.get(&ended.sequence);
            assert!(
                matches!(ended, Some(skyhook_display::session::Fact::EndedOn)),
                "{error}"
            );
            fixture.session.shutdown().await.unwrap();
        }
    }

    /// A cut-off summary, even one holding a whole answer, is retried as truncated,
    /// as are a tool call and an unusable continuation; a refused one fails the
    /// round at once, diagnosed as what it was. None of them changes history or
    /// todos.
    #[tokio::test]
    async fn failed_summaries_preserve_history() {
        use skyhook_display::session::FailureKind;
        let arguments = json!({"path":"must-not-exist", "content":"side effect"});
        let call = ToolCall::new("never-execute", "write", arguments).unwrap();
        let tool_call = response(vec![AssistantItem::tool_call("never-execute", 0, call)]);
        let reasoning = AssistantItem::reasoning("reasoning/0", 0, "thinking", None);
        let text = AssistantItem::text("text/1", 1, summary_json().to_string());
        let partial = || vec![AssistantItem::text("text/0", 0, "partial")];
        let mut blank_todo = summary_json();
        blank_todo["todos"] = json!([{"text":" \t", "status":"pending"}]);
        let mut unknown = summary_json();
        unknown["jobs"] = json!([99999]);
        type Expected = fn(&CompactionFault) -> bool;
        let cases: [(_, usize, Expected); 5] = [
            (
                cut(vec![reasoning, text], CutReason::MaxTokens),
                3,
                |fault| matches!(fault, CompactionFault::Truncated),
            ),
            (tool_call, 3, |fault| {
                matches!(fault, CompactionFault::ToolCall)
            }),
            (summary(unknown), 3, |fault| {
                matches!(fault, CompactionFault::UnknownJob)
            }),
            (summary(blank_todo), 3, |fault| {
                matches!(fault, CompactionFault::Continuation(_))
            }),
            (cut(partial(), CutReason::Refusal), 1, |fault| {
                matches!(fault, CompactionFault::Summary(FailureKind::Refused))
            }),
        ];
        for (events, attempts, expected) in cases {
            let steps = (0..3).map(|_| Step::new(events.clone()));
            let fixture = Fixture::new(steps).await;
            let (todos, agent) = (&fixture.session.runtime.store, &fixture.session.root);
            let old_todos = vec![todo("Preserve unfinished work", TodoStatus::InProgress)];
            todos.replace_todos(agent, old_todos.clone()).await.unwrap();
            let before = fixture.history().await;
            let compacted = fixture.compact_for(CompactionTrigger::Overflow);
            let fault = final_fault(retrying(&fixture.session, compacted).await, agent);
            assert!(expected(&fault), "{fault}");
            let records = fixture.records();
            let faults =
                events!(&records, SessionEvent::CompactionFailed { error, .. } => error.clone());
            assert_eq!(faults, vec![fault.clone(); attempts - 1]);
            let requests = fixture.requests().len() - 1;
            let unchanged = fixture.history().await == before;
            let compactions = count!(&records, SessionEvent::Compaction { .. });
            let kept_todos = todos.inspect_todos(agent) == old_todos;
            let outcome = (requests, unchanged, compactions, kept_todos);
            assert_eq!(outcome, (attempts, true, 0, true), "{fault}");
            fixture.session.shutdown().await.unwrap();
        }
    }
}
