//! Creating and draining a response's tool calls, and recovering missing results.

use super::SessionRuntime;
use crate::tool::executor::ToolExecutor;
use skyhook_base::job::JobId;
use skyhook_display::identity::AgentId;
use skyhook_display::provider::protocol::{ToolCall, ToolResult};
use skyhook_display::session::{Message, MessageSeq, SessionEvent};
use skyhook_display::tool::policy::CapabilitySet;

/// A model call between its job's publication and its result.
pub(super) enum CreatedCall {
    Created {
        executor: ToolExecutor,
        call_id: String,
        name: String,
        created: Box<crate::tool::executor::CreatedInvocation>,
    },
    /// Settled without a job: planning failed or the tool is unavailable.
    Settled(ToolResult),
}

impl CreatedCall {
    /// The job the call blocks on that its turn may move to the background.
    pub(super) fn movable(&self) -> Option<skyhook_base::job::JobId> {
        match self {
            Self::Created { created, .. } => created.movable().then(|| created.job()),
            Self::Settled(_) => None,
        }
    }

    /// The call's result, with the delivery it reports for its commit to
    /// acknowledge. Tool dispatch owns its execution inputs. Erasing this future
    /// separates the driver's Send proof from the nested supervised executor graph.
    fn run(
        self,
    ) -> futures_util::future::BoxFuture<'static, (ToolResult, Option<crate::job::Delivery>)> {
        Box::pin(async move {
            let (executor, call_id, name, created) = match self {
                Self::Settled(result) => return (result, None),
                Self::Created {
                    executor,
                    call_id,
                    name,
                    created,
                } => (executor, call_id, name, created),
            };
            let reported = executor.run_reported(*created, None).await;
            let result = match reported.outcome {
                Ok(result) => ToolResult {
                    call_id,
                    name,
                    result: result.output.value.into(),
                    images: result.output.images,
                    is_error: result.is_error,
                },
                Err(error) => failed_result(call_id, name, &executor, error),
            };
            (result, reported.acknowledges)
        })
    }
}

fn failed_result(
    call_id: String,
    name: String,
    executor: &ToolExecutor,
    error: crate::tool::ToolError,
) -> ToolResult {
    let viewer = executor.diagnostic_viewer();
    let output = crate::tool::executor::failure_response(error, viewer);
    failed_tool_result(call_id, name, output)
}

/// One `error` result per call, in call order, closing each exchange: the
/// failure view of a call that never ran as a job.
pub(super) fn unrun_results<'a>(
    calls: impl Iterator<
        Item = (
            &'a AgentId,
            skyhook_display::session::ModelCallOrigin,
            &'a str,
        ),
    >,
    error: &str,
) -> Vec<(AgentId, SessionEvent)> {
    calls
        .map(|(agent, origin, name)| {
            let message = Message::Tool(unrun_result(origin.call_id, name.into(), error));
            (agent.clone(), SessionEvent::MessageCommitted { message })
        })
        .collect()
}

fn unrun_result(call_id: String, name: String, error: &str) -> ToolResult {
    let failure = skyhook_display::job::JobView::failure(error.into(), None, false);
    let output = crate::tool::ToolOutput::new(failure.into_value());
    failed_tool_result(call_id, name, output)
}

/// A failed call's result, reported by no job.
pub(super) fn failed_tool_result(
    call_id: String,
    name: String,
    output: crate::tool::ToolOutput,
) -> ToolResult {
    ToolResult {
        call_id,
        name,
        result: output.value.into(),
        images: output.images,
        is_error: true,
    }
}

impl SessionRuntime {
    /// Close unanswered calls without dispatch. Render a saved diagnostic for
    /// the agent that made the call, before applying any new root settings.
    pub(super) async fn recover_calls(
        &self,
    ) -> Result<Vec<(AgentId, SessionEvent)>, super::HarnessError> {
        use crate::job::Recovered;
        use skyhook_tools::diagnostic::DiagnosticViewer;
        use std::collections::hash_map::Entry;
        let calls = self.store.read(|state| {
            state
                .requests
                .unanswered()
                .map(|(agent, origin, name)| {
                    let recovered = state.jobs.recover(&origin);
                    (agent.clone(), origin.call_id, name.to_owned(), recovered)
                })
                .collect::<Vec<_>>()
        });
        let mut answers = Vec::with_capacity(calls.len());
        let mut viewers = std::collections::HashMap::new();
        for (agent, call_id, name, recovered) in calls {
            let result = match recovered {
                Recovered::Interrupted => unrun_result(
                    call_id,
                    name,
                    "interrupted while the session was not running",
                ),
                Recovered::Retained(id) => {
                    let job = self.jobs.snapshot(id).await?;
                    let view = job.released_view(skyhook_display::job::Release::Restarted);
                    ToolResult {
                        call_id,
                        name,
                        result: view.into_value().into(),
                        images: Vec::new(),
                        is_error: false,
                    }
                }
                Recovered::Saved(id) => {
                    let job = self.jobs.snapshot(id).await?;
                    let (targets, location) = match viewers.entry(agent.clone()) {
                        Entry::Occupied(entry) => entry.into_mut(),
                        Entry::Vacant(entry) => {
                            let recorded = self.store.contract(&agent).await?.ok_or_else(|| {
                                super::HarnessError::NoRecordedModel(agent.clone())
                            })?;
                            entry.insert((
                                recorded.capabilities.target_view(),
                                recorded.journaled.contract.location,
                            ))
                        }
                    };
                    let viewer = DiagnosticViewer::new(*targets, location);
                    let result = self
                        .jobs
                        .response(&job, viewer)
                        .await
                        .unwrap_or_else(|error| {
                            let view = crate::job::unpresentable_view(&job, viewer, &error);
                            view.into_value()
                        });
                    ToolResult {
                        call_id,
                        name,
                        result: result.into(),
                        images: job.images,
                        is_error: job.state != skyhook_display::job::JobState::Completed,
                    }
                }
            };
            let message = Message::Tool(result);
            answers.push((agent, SessionEvent::MessageCommitted { message }));
        }
        Ok(answers)
    }

    /// Plan a response's calls concurrently, then publish their jobs in call
    /// order in one commit before any runs, so a `wait` among them sees its
    /// siblings as outstanding work from the start. A call that fails planning
    /// settles alone.
    pub(super) async fn create_calls(
        &self,
        agent: &AgentId,
        parent: Option<JobId>,
        calls: Vec<ToolCall>,
        origin: MessageSeq,
        location: &skyhook_tools::target::ExecutionLocation,
        capabilities: &CapabilitySet,
    ) -> Result<Vec<CreatedCall>, super::HarnessError> {
        let executor = &self.tools().await?.executor;
        let (calls, arguments): (Vec<_>, Vec<_>) = calls
            .into_iter()
            .map(|call| {
                let (call_id, name, arguments) = call.into_parts();
                let executor = executor
                    .clone()
                    .with_location(location.clone())
                    .with_capabilities(capabilities.clone())
                    .with_model_origin(skyhook_display::session::ModelCallOrigin {
                        message: origin,
                        call_id: call_id.clone(),
                    });
                ((executor, call_id, name), arguments)
            })
            .unzip();
        let plans = calls
            .iter()
            .zip(arguments)
            .map(|((executor, _, name), arguments)| {
                let arguments = serde_json::Value::Object(arguments);
                let kind = crate::tool::catalog::InvocationKind::Model;
                executor.plan(kind, agent.clone(), name, arguments, parent)
            });
        let planned = futures_util::future::join_all(plans).await;
        let created = executor.publish(planned).await;
        Ok(created
            .into_iter()
            .zip(calls)
            .map(|(created, (executor, call_id, name))| match created {
                Ok(created) => CreatedCall::Created {
                    executor,
                    call_id,
                    name,
                    created: Box::new(created),
                },
                Err(error) => CreatedCall::Settled(failed_result(call_id, name, &executor, error)),
            })
            .collect())
    }

    /// Queue each result as it arrives, so ready siblings can share the core's
    /// sync without waiting for unfinished calls. After the first commit error,
    /// drain both the outstanding commits and the remaining calls without
    /// submitting more results.
    pub(super) async fn drain_calls(
        &self,
        agent: &AgentId,
        created: Vec<CreatedCall>,
    ) -> Result<(), super::HarnessError> {
        use futures_util::StreamExt as _;
        use futures_util::stream::{FuturesOrdered, FuturesUnordered};

        // Bound the work one response can queue ahead of other core commands.
        const IN_FLIGHT: usize = 16;
        let mut calls: FuturesUnordered<_> = created.into_iter().map(CreatedCall::run).collect();
        let mut commits = FuturesOrdered::new();
        let mut committed = Ok(());
        loop {
            tokio::select! {
                // Submit before polling the next call and take replies in submission order.
                biased;
                Some(done) = commits.next() => committed = committed.and(done),
                Some((result, acknowledges)) = calls.next(), if commits.len() < IN_FLIGHT => {
                    if committed.is_ok() {
                        commits.push_back(self.commit_result(agent, result, acknowledges));
                    }
                }
                else => break committed,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::agent::tests::*;
    use crate::tests::bounded;
    use crate::tests::new_id;

    /// Ready siblings can reach the core before the first reply. Even then,
    /// a failed write leaves the earlier result committed and the rest open.
    #[tokio::test]
    async fn ready_results_queue_together_but_commit_individually() {
        use crate::session::tests::{committed, hold_connection, refuse};

        for fails in [false, true] {
            let (_root, _, session) = scripted_session([]).await;
            let (store, agent) = (&session.runtime.store, &session.root);
            let calls = ["first", "second", "third"];
            let items = calls
                .iter()
                .enumerate()
                .map(|(i, id)| tool_call(i as u32, id, "missing", json!({})))
                .collect();
            store
                .append(agent.clone(), committed(Message::Assistant(items)))
                .await
                .unwrap();
            let results = calls.map(|id| {
                CreatedCall::Settled(super::unrun_result(
                    id.into(),
                    "missing".into(),
                    "unavailable",
                ))
            });
            let refused = fails.then(|| {
                refuse(
                    store,
                    "BEFORE INSERT ON tool_result WHEN EXISTS (SELECT 1 FROM tool_result)",
                )
            });
            let held = hold_connection(store);
            let drain = session.runtime.drain_calls(agent, results.into());
            tokio::pin!(drain);
            assert!(futures_util::poll!(drain.as_mut()).is_pending());
            drop(held);
            // Let the core finish everything already queued, without polling the turn.
            assert_eq!(bounded(store.drain()).await.is_err(), fails);
            let open = store.read(|state| state.requests.unanswered().count());
            assert_eq!(open, if fails { 2 } else { 0 });
            let drained = bounded(drain).await;
            if fails {
                assert!(drained.unwrap_err().journal_failed());
            } else {
                drained.unwrap();
            }
            drop(refused);
            assert_eq!(bounded(session.shutdown()).await.is_err(), fails);
            assert_eq!(session.close().await.is_err(), fails);
        }
    }

    /// A call that fails before its job exists has no handle, and its metadata
    /// would only repeat the call.
    #[tokio::test]
    async fn preadmission_failure_history_is_a_failure_without_a_job() {
        let call = tool_call(0, "missing-call", "missing", json!({"name":"unadmitted"}));
        let (_root, requests, session) =
            scripted_session([response(vec![call]), answer("done")]).await;
        assert_eq!(session.prompt("run").await.unwrap(), "done");
        let requests = requests.lock().unwrap();
        let results = last_tool_results(&requests[1]);
        assert!(results[0].is_error);
        let view = results[0].result.as_object().unwrap();
        assert_eq!(view["state"], "failed");
        assert_eq!(view.keys().collect::<Vec<_>>(), ["state", "error"]);
    }

    /// A response's calls are created in one commit: a call that fails planning
    /// leaves its siblings created in call order with contiguous ids, and a
    /// refused commit leaves none of them, never the ones before the refusal.
    #[tokio::test]
    async fn a_responses_jobs_are_created_together_in_call_order() {
        for commits in [true, false] {
            let root = tempfile::tempdir().unwrap();
            let sessions = root.path().join("sessions");
            let requests = Requests::default();
            let exec = json!({"command": "true"});
            let calls = vec![
                tool_call(0, "first", "exec", exec.clone()),
                tool_call(1, "unplanned", "missing", json!({})),
                tool_call(2, "third", "exec", exec),
            ];
            let provider = scripted_provider(&requests, [response(calls), answer("done")]);
            let harness = test_harness(root.path(), &sessions, provider).await;
            let session = harness.new_session(new_id()).await.unwrap();
            let refused = (!commits).then(|| {
                let rule = "BEFORE INSERT ON job WHEN NEW.id = 2";
                crate::session::tests::refuse(&session.runtime.store, rule)
            });
            let mut updates = session.store().published();
            assert_eq!(session.prompt("run").await.is_ok(), commits);
            drop(refused);
            let created = |jobs: Vec<skyhook_display::job::JobEnvelope>| {
                (jobs.into_iter())
                    .map(|job| (job.id.get(), job.spec.origin.clone().unwrap().call_id))
                    .collect::<Vec<_>>()
            };
            if commits {
                use skyhook_display::job::JobState::{Pending, Queued};
                let first = std::iter::from_fn(|| updates.try_recv().ok())
                    .filter_map(|update| match update.event {
                        RuntimeEvent::Job(job) => Some((job.id.get(), job.state)),
                        _ => None,
                    })
                    .take(4)
                    .collect::<Vec<_>>();
                assert_eq!(
                    first,
                    [(1, Queued), (2, Queued), (1, Pending), (2, Pending)]
                );
                let jobs = session.runtime.jobs.list(&session.root).await.unwrap();
                let expected = [(1, "first".to_owned()), (2, "third".to_owned())];
                assert_eq!(created(jobs), expected);
                shutdown_session(session).await;
                let requests = requests.lock().unwrap();
                let results: Vec<_> = last_tool_results(&requests[1])
                    .iter()
                    .map(|r| (r.call_id.as_str(), r.name.as_str(), r.is_error))
                    .collect();
                assert_eq!(
                    results,
                    [
                        ("first", "exec", false),
                        ("unplanned", "missing", true),
                        ("third", "exec", false),
                    ]
                );
                continue;
            }
            let id = session.id();
            assert!(bounded(session.shutdown()).await.is_err());
            assert!(session.close().await.is_err());
            let resumed = harness.resume_session(id).await.unwrap();
            let jobs = resumed.runtime.jobs.list(&resumed.root).await.unwrap();
            assert_eq!(created(jobs), []);
            shutdown_session(resumed).await;
        }
    }
}
