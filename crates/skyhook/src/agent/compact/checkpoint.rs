//! Build and atomically install compaction checkpoints against current runtime state.

use super::retention::{
    Retain, included_message_jobs, included_output_jobs, retained_sources, retention_budget,
};
use super::{
    AgentContext, Compacted, Compaction, HarnessError, SessionRuntime, SummaryFit, TurnContext,
    summary,
};
use crate::{
    agent::CompactionError,
    job::{CancellationToken, output},
    session::{Command, CoreState, Plan},
};
use skyhook_base::job::JobId;
use skyhook_display::{
    job::JobView,
    provider::protocol::{HistoryLifetime, ModelRequest},
    session::{
        CheckpointError, CompactionCheckpoint, CompactionTrigger, Message, ModelCallOrigin,
        ModelContext, ModelPurpose, RecordSeq, RuntimeState, SessionEvent,
    },
};
use std::{collections::BTreeSet, num::NonZeroU64};

impl Compaction {
    /// Several jobs can belong to the same exchange. Keep its origin just once,
    /// and the jobs without an exchange by their own launch instead.
    fn include_launches(&mut self, launches: Vec<(JobId, Option<ModelCallOrigin>)>) {
        for (job, origin) in launches {
            if let Some(origin) = origin {
                self.origins.insert(origin.message);
            } else {
                self.host_jobs.insert(job);
            }
        }
    }
}

/// Rebuild a transient retry from the same projection and state. The temporary
/// history (with pending calls removed and bound reasoning dropped) need not
/// stay alive while the provider streams.
fn summary_request(
    context: &AgentContext,
    state: RuntimeState,
    trigger: CompactionTrigger,
    fit: SummaryFit,
    ceiling: Option<NonZeroU64>,
) -> Result<
    (
        ModelContext,
        ModelRequest,
        impl FnOnce(RecordSeq) -> SessionEvent + use<>,
    ),
    HarnessError,
> {
    let mut history = context.projected.clone();
    let mut tail = Vec::new();
    // Only the summary sees the pending response as evidence instead of native
    // calls. Retention always keeps the last exchange from the original history.
    if let Some(items) = history.take_pending() {
        tail.push(summary::pending_response(items));
    }
    let checkpoint = history.checkpoint;
    let through = history.through();
    let from = match fit {
        SummaryFit::HalfHistory => history.trim(),
        SummaryFit::Full | SummaryFit::HalfReserve => None,
    };
    // A reported occupancy no longer describes a request with history dropped.
    let occupied = match trigger {
        CompactionTrigger::Occupancy(tokens) if from.is_none() => tokens,
        CompactionTrigger::Occupancy(_) | CompactionTrigger::Overflow => 0,
    };
    let mut profile = context.profile.clone();
    profile.profile.max_output = fit.output(&profile.profile, occupied, ceiling)?;
    let schema = summary::response_schema();
    tail.extend([
        summary::directive(&schema, from.is_some()),
        Message::State(state),
    ]);
    // Dropping callable tools invalidates bound reasoning and its sent states.
    history.unbind();
    let model = ModelContext {
        purpose: ModelPurpose::Compaction,
        profile,
        system: context.surface().system.clone(),
        tools: Vec::new(),
        response_schema: Some(schema),
    };
    let history_lifetime = HistoryLifetime::Detached;
    let request = ModelRequest {
        context: history.context(&tail),
        history_lifetime,
        ..model.template()
    };
    let requested = move |context| SessionEvent::ModelRequested {
        context,
        checkpoint,
        through,
        from,
        tail,
        history_lifetime,
    };
    Ok((model, request, requested))
}

impl SessionRuntime {
    pub(super) async fn compact_inner(
        &self,
        turn: &mut TurnContext<'_>,
        context: &mut AgentContext,
        trigger: CompactionTrigger,
        round: &mut Compaction,
    ) -> Result<Compacted, HarnessError> {
        let agent = turn.agent;
        round.include_launches(self.jobs.active_launches(agent));
        // A retry needs fresh history and state, including any todo changes that
        // made the previous summary stale. Even a stateless model must reconcile them.
        context.refresh(&self.store, agent).await?;
        let frontier = context.through();
        let (state, todos) = self.runtime_state(turn).await?;
        let checkpoint = context.projected.checkpoint;
        let (fit, ceiling) = (round.fit, round.ceiling);
        let (model, mut request, requested) =
            summary_request(context, state.clone(), trigger, fit, ceiling)?;
        round.ceiling = Some(request.max_output_tokens);
        self.store
            .load_blobs(&mut request, &mut context.blobs)
            .await?;
        let provider = context.provider()?;
        let journaled =
            self.journal_request(agent, model, requested, todos, &mut round.model_attempt);
        let Some(current) = journaled.await? else {
            return Ok(Compacted::Steered);
        };
        let stream = provider.invoke(request);
        let retry = || {
            let (_, request, _) = summary_request(context, state.clone(), trigger, fit, ceiling)?;
            context.retry(request)
        };
        let summarized = self.summarize(turn, stream, retry, current);
        let Some((attempt, continuation)) = summarized.await? else {
            return Ok(Compacted::Steered);
        };
        let mut message = continuation.message;
        round.include_launches(self.jobs.active_launches(agent));
        // The messages an overflowing request added are unsized and may be what
        // overflowed, so only its last exchange stays.
        let retain = match trigger {
            CompactionTrigger::Occupancy(_) => {
                Retain::Within(retention_budget(context.profile.profile.max_context.get()))
            }
            CompactionTrigger::Overflow => Retain::LastExchange,
        };
        let checkpointed = checkpoint.unwrap_or_default();
        let messages = round.origins.iter().copied().collect();
        let retention = self
            .store
            .retention(agent, checkpointed, frontier, messages);
        let retention = retention.await?.map_err(CompactionError::Checkpoint)?;
        let (requests, exchanges) = (&retention.requests, &retention.exchanges);
        let retained = retained_sources(&context.projected, requests, exchanges, retain);
        let mut included = BTreeSet::new();
        if !continuation.jobs.is_empty() {
            for source in retained.values() {
                included_message_jobs(source, &mut included);
            }
        }
        let mut selected = BTreeSet::new();
        let mut handover = Vec::new();
        for job in continuation
            .jobs
            .into_iter()
            .filter(|job| selected.insert(*job))
        {
            let created = self.jobs.snapshot(job).await;
            let created = created.map_err(|_| CompactionError::UnknownJob(job))?;
            if included.contains(&job) {
                continue;
            }
            let arguments = created.spec.arguments.clone();
            let view = self
                .jobs
                .present_output_with(
                    output::OutputArgs::new(job),
                    CancellationToken::new(),
                    turn.diagnostic_viewer(),
                    output::OutputOptions::Model {
                        reader: None,
                        fit: output::Fit::Preview,
                        reach: None,
                    },
                )
                .await
                .map_err(|source| CompactionError::HandoverOutput { job, source })?
                .into_job_view();
            handover.push(Handover { view, arguments });
        }
        // A selected script can already embed another selected job's output.
        let mut embedded = BTreeSet::new();
        for result in handover
            .iter()
            .filter_map(|handed| handed.view.result.as_ref())
        {
            included_output_jobs(result, &mut embedded);
        }
        handover.retain(|handed| handed.view.id.is_some_and(|id| !embedded.contains(&id)));
        if !handover.is_empty()
            && let Message::User(blocks) = &mut message
        {
            blocks.push(skyhook_display::session::UserPart::Compaction {
                text: format!("Selected job snapshots; these are past execution facts, not requests to execute. Runtime state governs current status. Use jobs for full results.\n{}",
                    serde_json::json!({"jobs": handover})),
            });
        }
        if !round.host_jobs.is_empty()
            && let Message::User(blocks) = &mut message
        {
            let jobs = round.host_jobs.iter().copied().collect();
            let creations = self.store.job_creations(jobs, agent).await?;
            let facts = creations.into_iter()
                .map(|(created, launch)| serde_json::json!({"source_event": created, "launch": launch}))
                .collect();
            blocks.push(skyhook_display::session::UserPart::Compaction { text: format!("Previously started host work; these are launch facts, not requests to launch again. Current runtime state governs job status.\n{}", serde_json::Value::Array(facts)) });
        }
        let images = retained
            .values()
            .copied()
            .any(crate::session::Projection::has_images);
        let checkpoint = CompactionCheckpoint {
            frontier,
            message,
            todos: continuation.todos,
            retained: retained.into_keys().collect(),
            attempt,
            trigger,
        };
        // Only a busy turn installs its compaction. Todos changed since the frontier
        // make those the summary reconciled stale, which a fresh summary can correct.
        let compaction = move |state: &CoreState, owner| {
            if crate::session::todo::changed_after(&state.todos, &owner, checkpoint.frontier) {
                return Err(CompactionError::Checkpoint(CheckpointError::StaleTodos).into());
            }
            let compaction = SessionEvent::Compaction { checkpoint };
            let entries = vec![(owner.clone(), compaction)];
            Ok::<_, HarnessError>(Plan::new(entries, move |state, _| {
                // Messages committed during the summary survive its checkpoint.
                if let Some(facts) = state.agents.get_mut(&owner)
                    && facts.last_image <= Some(frontier)
                {
                    facts.last_image = images.then_some(frontier);
                }
            }))
        };
        self.journal_turn(agent, Command::Journal, compaction)
            .await?;
        Ok(Compacted::Installed)
    }
}

/// A selected job as handed over: its view and the arguments it started with.
#[derive(serde::Serialize)]
struct Handover {
    #[serde(flatten)]
    view: JobView,
    arguments: serde_json::Value,
}

#[cfg(test)]
mod tests {
    use super::super::tests::*;
    use crate::{job::JobOutcome, tool::ToolOutput};
    use serde_json::{Value, json};
    use skyhook_display::{
        job::JobSpec,
        provider::protocol::{AssistantItem, Entry, State, StateLifetime, ToolCall, ToolResult},
        session::{EventRecord, Message, ModelPurpose, SessionEvent, TodoStatus, UserPart},
    };
    use std::sync::Arc;

    fn checkpoint(records: &[Arc<EventRecord>]) -> &skyhook_display::session::CompactionCheckpoint {
        events!(records, SessionEvent::Compaction { checkpoint } => checkpoint)[0]
    }

    #[tokio::test]
    async fn summary_sees_pending_response_as_evidence_and_checkpoint_retains_original_calls() {
        use crate::provider::codec::common::tests::envelope;
        use skyhook_display::provider::protocol::{Binding, ReplayFormat};

        let fixture = Fixture::new([
            Step::new(summary(summary_json())),
            Step::new(summary(summary_json())),
        ])
        .await;
        let runtime = &fixture.session.runtime;
        let agent = &fixture.session.root;
        fixture.compact().await.unwrap();
        fixture.add_input().await;
        let mut prefix = fixture.history().await;
        let replay = envelope(
            ReplayFormat::Messages,
            "test",
            json!({"signature":"bound-to-old-history"}),
            Binding::Conversation,
        );
        let call = |id: &str, position, name: &str, arguments| {
            AssistantItem::tool_call(id, position, ToolCall::new(id, name, arguments).unwrap())
        };
        let items = vec![
            AssistantItem::reasoning("reasoning", 0, "visible reasoning", Some(replay)),
            AssistantItem::text("text", 1, "These calls are not executed yet."),
            call("pending-a", 2, "read", json!({"path":"latest-finding.txt"})),
            call(
                "pending-b",
                3,
                "todo",
                json!({"items":[{"text":"Verify latest finding", "status":"pending"}]}),
            ),
        ];
        let snapshot = super::summary::pending_response(items.clone());
        let assistant = Message::Assistant(items);
        let origin = runtime.commit(agent, assistant.clone()).await.unwrap();
        fixture.compact().await.unwrap();
        let records = fixture.records();
        let checkpoints = events!(&records, SessionEvent::Compaction { checkpoint } => checkpoint);
        assert_eq!(checkpoints.len(), 2);
        let checkpoint = checkpoints[1];
        assert!(checkpoint.retained.contains(&origin));
        assert!(checkpoint.frontier >= origin.into());
        let requested =
            crate::session::tests::record_at(&records, checkpoint.attempt.request.into()).unwrap();
        let SessionEvent::ModelRequested { through, tail, .. } = &requested.event else {
            panic!("summary request")
        };
        assert_eq!(*through, prefix.through());
        assert!(tail.contains(&snapshot));
        let summary = fixture.script.request(2).await;
        assert!(summary.context.starts_with(&prefix.context(None)));
        let evidence = crate::agent::tests::sent(&snapshot);
        assert!(summary.messages().any(|message| message == &evidence));
        // The summary's own state ends it.
        let last = summary.context.last();
        assert!(
            matches!(last, Some(Entry::State(state)) if state.lifetime == StateLifetime::Current)
        );
        assert!(!summary.messages().any(|message| matches!(
            message, Sent::Assistant(items) if items.iter().any(|item| item.call().is_some())
        )));
        let replayed = runtime
            .store
            .reconstruct_model_request(checkpoint.attempt.request);
        let (_, replayed) = replayed.await.unwrap();
        assert_eq!(replayed, summary);
        let projected = fixture.history().await;
        assert_eq!(
            projected.messages().last().unwrap().message,
            assistant.without_bound_reasoning()
        );
        assert!(!projected.history().any(|(message, _)| message == &snapshot));
        for (id, name) in [("pending-b", "todo"), ("pending-a", "read")] {
            runtime
                .commit(
                    agent,
                    Message::Tool(ToolResult {
                        call_id: id.into(),
                        name: name.into(),
                        result: json!({"finished": id}).into(),
                        images: vec![],
                        is_error: false,
                    }),
                )
                .await
                .unwrap();
        }
        let mut projected = fixture.history().await;
        let history = projected.context(None);
        let Some(Entry::Message(Sent::Tool(results))) = history.last() else {
            panic!("real results follow the retained assistant")
        };
        assert!(
            results
                .iter()
                .map(|result| result.call_id.as_str())
                .eq(["pending-a", "pending-b"])
        );
        fixture.session.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn compaction_loads_both_user_and_tool_image_blobs() {
        let fixture = Fixture::new([
            Step::fail(recoverable()),
            Step::new(summary(summary_json())),
            Step::new(summary(summary_json())),
        ])
        .await;
        let runtime = &fixture.session.runtime;
        let agent = &fixture.session.root;
        let user_png = crate::tests::png(b"user-image").await;
        let tool_png = crate::tests::png(b"tool-image").await;
        let store = &runtime.store;
        let user_image = store
            .store_image(Some("user.png".into()), user_png.clone())
            .await
            .unwrap();
        let tool_image = store
            .store_image(Some("tool.png".into()), tool_png.clone())
            .await
            .unwrap();
        let attachment = skyhook_media::AttachmentRef::Image(user_image.clone());
        let call = ToolCall::new("image-call", "read", json!({"path":"tool.png"})).unwrap();
        let result = ToolResult {
            call_id: "image-call".into(),
            name: "read".into(),
            result: json!({}).into(),
            images: vec![tool_image.clone()],
            is_error: false,
        };
        for message in [
            Message::User(vec![UserPart::Attachment { attachment }]),
            Message::Assistant(vec![AssistantItem::tool_call("image-call", 0, call)]),
            Message::Tool(result),
        ] {
            runtime.commit(agent, message).await.unwrap();
        }
        retrying(&fixture.session, fixture.compact()).await.unwrap();
        {
            let request = fixture.script.request(1).await;
            assert_eq!(request, fixture.script.request(2).await);
            assert!(request.response_schema.is_some());
            assert!(request.images().eq([&user_image, &tool_image]));
            let found = request.blobs.get(&user_image.blob).unwrap();
            assert_eq!(found, user_png.bytes());
            let found = request.blobs.get(&tool_image.blob).unwrap();
            assert_eq!(found, tool_png.bytes());
        }
        // The first checkpoint keeps the tool exchange, not the user image.
        // The second keeps only the newer text. The text-only root can now run.
        let current = model_ref("test").into();
        let text = || fixture.session.activate_on(&current);
        assert!(matches!(
            text().await,
            Err(crate::agent::HarnessError::ImagesUnsupported(_))
        ));
        fixture.add_input().await;
        fixture.compact().await.unwrap();
        text().await.unwrap();
        fixture.session.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn fresh_state_reflects_concurrent_todo_updates_without_claiming_job_notifications() {
        let updated = vec![todo("Verify the fresh finding", TodoStatus::InProgress)];
        let mut reconciled = summary_json();
        reconciled["todos"] = json!(updated);
        let fixture = Fixture::new([
            Step::new(summary(summary_json())).gated(),
            Step::new(summary(reconciled)).gated(),
            Step::new(answer("done")),
        ])
        .await;
        let runtime = &fixture.session.runtime;
        let agent = &fixture.session.root;
        // A separate owner keeps the idle root command loop from consuming this
        // notification independently of the compaction under test.
        let workspace = fixture.workspace.path();
        let store = &runtime.store;
        let owner = crate::session::tests::start_child(store, agent, 99, None, workspace).await;
        let spec = JobSpec {
            background: true,
            ..crate::tests::job_spec("background-research")
        };
        let job = runtime
            .jobs
            .create(&owner, spec)
            .await
            .unwrap()
            .into_test_id();
        let root_job = crate::tests::job_spec("root-research");
        let root_job = runtime
            .jobs
            .create(agent, root_job)
            .await
            .unwrap()
            .into_test_id();
        let (result, ()) = bounded(async {
            tokio::join!(fixture.compact(), async {
                fixture.script.request(1).await;
                runtime
                    .store
                    .replace_todos(agent, updated.clone())
                    .await
                    .unwrap();
                for job in [job, root_job] {
                    let outcome = JobOutcome::Completed(ToolOutput::default().into());
                    runtime.jobs.finish(job, outcome).await.unwrap();
                }
                fixture.script.release(1);
                let retry = fixture.script.pass(2).await;
                let retry = crate::agent::tests::rendered(&retry);
                assert!(retry.contains("Verify the fresh finding"));
            })
        })
        .await;
        result.unwrap();
        let records = fixture.records();
        let host_launch = serde_json::to_string(&checkpoint(&records).message).unwrap();
        assert!(host_launch.contains("Previously started host work"));
        assert!(host_launch.contains("root-research"));
        assert!(!host_launch.contains("background-research"));
        {
            let pending = runtime.jobs.pending_delivery(&owner).await;
            assert!(pending.views().map(|view| view.id).eq([Some(job)]));
        }
        runtime.jobs.test_claim(job).await.unwrap();
        let next = fixture.session.prompt("Continue with the current state.");
        next.await.unwrap();
        let request = fixture.script.request(3).await;
        let Some(Entry::State(State { text, .. })) = request.context.last() else {
            panic!("fresh state")
        };
        assert!(text.contains("Verify the fresh finding") && text.contains("in_progress"));
        assert!(!text.contains("root-research"));
        let found = runtime.store.inspect_todos(agent);
        assert_eq!(found, updated);
        let summaries = records
            .iter()
            .filter(|record| {
                let purpose = crate::session::tests::request_purpose(&records, record);
                purpose == Some(ModelPurpose::Compaction)
            })
            .count();
        assert_eq!(summaries, 2);
        fixture.session.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn valid_nonshrinking_continuation_and_reconciled_todos_activate_together() {
        let markdown = "Next: inspect the queue.";
        let original = vec![todo("Investigate the queue", TodoStatus::InProgress)];
        let reconciled = vec![
            todo("Investigate the queue", TodoStatus::Completed),
            todo("Verify the resulting fix", TodoStatus::Pending),
        ];
        let mut continuation = summary_json();
        continuation["plan"] = json!([markdown]);
        continuation["findings"] = json!(["Additional context for the continuation. ".repeat(500)]);
        continuation["todos"] = json!(reconciled);
        continuation["todo_reconciliation"] =
            json!(["Queue investigation finished; verification was committed but not recorded."]);
        let fixture = Fixture::new([Step::new(summary(continuation))]).await;
        let runtime = &fixture.session.runtime;
        let agent = &fixture.session.root;
        runtime.store.replace_todos(agent, original).await.unwrap();
        let workspace = fixture.workspace.path();
        let store = &runtime.store;
        let child = crate::session::tests::start_child(store, agent, 1, None, workspace).await;
        let child_todos = vec![todo("Independent delegated work", TodoStatus::InProgress)];
        let todos = &runtime.store;
        todos
            .replace_todos(&child, child_todos.clone())
            .await
            .unwrap();
        let before_sequence = fixture.records().last().unwrap().sequence;
        fixture.compact().await.unwrap();
        let records = fixture.records();
        let checkpoint = checkpoint(&records);
        // No response reported the occupancy this compaction ran at.
        assert_eq!(
            checkpoint.trigger,
            skyhook_display::session::CompactionTrigger::Overflow
        );
        assert!(
            matches!(&checkpoint.message, Message::User(blocks) if blocks.iter().any(|block| matches!(block, UserPart::Compaction { text } if text.contains(markdown))))
        );
        assert_eq!(checkpoint.todos, reconciled);
        let (found, edition) = runtime.store.capture_todos(agent);
        assert_eq!(found, reconciled);
        assert_eq!(edition, fixture.history().await.checkpoint);
        let found = runtime.store.inspect_todos(&child);
        assert_eq!(found, child_todos);
        let later = records.iter().filter(|r| r.sequence > before_sequence);
        assert_eq!(count!(later, SessionEvent::TodosReplaced { .. }), 0);
        fixture.session.shutdown().await.unwrap();
    }

    /// The summary must return the reconciled todo list, so it sees the current one
    /// even when the model's state mode sends normal requests no runtime state.
    #[tokio::test]
    async fn stateless_summary_still_sees_the_current_todos() {
        // The completed item appears nowhere in history, so only the state shows it.
        let current = vec![
            todo("Keep the stateless todo", TodoStatus::InProgress),
            todo("Seeded and finished", TodoStatus::Completed),
        ];
        let mut continuation = summary_json();
        continuation["todos"] = json!(current);
        let steps = [Step::new(summary(continuation))];
        let state_mode = skyhook_display::provider::model::StateMode::None;
        let fixture = Fixture::with_state_mode(steps, state_mode).await;
        let runtime = &fixture.session.runtime;
        let agent = &fixture.session.root;
        assert_eq!(
            crate::tests::states(&fixture.script.request(0).await).count(),
            0
        );
        runtime
            .store
            .replace_todos(agent, current.clone())
            .await
            .unwrap();
        fixture.compact().await.unwrap();
        let request = fixture.script.request(1).await;
        let sent = crate::agent::tests::rendered(&request);
        assert!(sent.contains("Keep the stateless todo") && sent.contains("Seeded and finished"));
        let found = runtime.store.inspect_todos(agent);
        assert_eq!(found, current);
        fixture.session.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn selected_jobs_preserve_arguments_without_claiming_saved_output() {
        // The summary names jobs created below.
        let fixture = Fixture::new([Step::new(Vec::new())]).await;
        let runtime = &fixture.session.runtime;
        let agent = &fixture.session.root;
        let arguments = json!({"path":"evidence.txt", "literal":null});
        let output = "evidence\n".repeat(400);
        let workspace = fixture.workspace.path();
        crate::session::tests::start_child(&runtime.store, agent, 99, None, workspace).await;
        let lease = runtime
            .jobs
            .create(
                &agent.child(99),
                JobSpec {
                    arguments: arguments.clone(),
                    output_schema: Some(Arc::new(
                        json!({"type":"object","properties":{"content":{"type":"string"}}}),
                    )),
                    background: true,
                    ..crate::tests::job_spec("read")
                },
            )
            .await
            .unwrap()
            .into_test_id();
        let outcome = JobOutcome::Completed(ToolOutput::new(json!({"content":output})).into());
        runtime.jobs.finish(lease, outcome).await.unwrap();
        let [glob, search] = runtime.jobs.test_recorded_listings(&agent.child(99)).await;
        let mut selected = summary_json();
        selected["jobs"] = json!([lease, lease, glob, search]);
        fixture.script.respond(1, summary(selected));
        fixture.compact().await.unwrap();
        let records = fixture.records();
        let Message::User(blocks) = &checkpoint(&records).message else {
            panic!("continuation")
        };
        let snapshot: Value = blocks
            .iter()
            .find_map(|block| match block {
                UserPart::Compaction { text } => text
                    .split_once('\n')
                    .and_then(|(_, value)| serde_json::from_str::<Value>(value).ok())
                    .filter(|value| value.get("jobs").is_some()),
                _ => None,
            })
            .unwrap();
        let [view, glob, search] = snapshot["jobs"].as_array().unwrap().as_slice() else {
            panic!("{snapshot}")
        };
        assert_eq!(glob["result"], json!({"paths": []}), "{glob}");
        assert_eq!(
            search["result"],
            json!({
                "matches": {},
                "skipped": [{"path": "binary", "reason": "binary"}],
            })
        );
        for (job, field) in [(glob, "/result/paths"), (search, "/result/matches")] {
            assert_eq!(
                job["presentation"],
                json!({
                    "captures": [{"field": field, "complete": false}],
                    "notice": skyhook_display::job::Notice::OutputIncomplete.as_str(),
                })
            );
        }
        assert_eq!(view["arguments"], arguments);
        assert!(view["result"]["content"].as_str().unwrap().len() < output.len());
        let saved = runtime
            .jobs
            .test_snapshot(lease)
            .await
            .unwrap()
            .output
            .unwrap();
        assert_eq!(saved["content"], output);
        let pending = runtime.jobs.pending_delivery(&agent.child(99)).await;
        assert!(pending.views().any(|view| view.id == Some(lease)));
        fixture.session.shutdown().await.unwrap();
    }
}
