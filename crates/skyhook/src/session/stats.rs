//! Per-agent and per-model accounting over a session journal: where tokens went,
//! how model requests ended, what was delegated, and which tools were called. Each
//! is an aggregate the journal's indexes read, bounded in memory however long it is.
use std::{
    collections::{BTreeMap, HashMap},
    fmt::Write as _,
};

use super::{SessionError, db};
use skyhook_display::identity::{AgentId, SessionId};
use skyhook_display::provider::model::ModelRef;
use skyhook_display::session::stats::{
    AgentStats, ModelStats, SessionStats, ToolStats, Totals, time,
};
use skyhook_display::session::{EntryKind, ModelPurpose};

impl super::SessionStore {
    /// Summarise a session `host` made, of `schema`, without taking its lock; a live
    /// owner may keep writing. It reads the whole journal by aggregate, a page of
    /// requests at a time.
    pub async fn stats(
        root: &std::path::Path,
        id: SessionId,
        host: &skyhook_display::identity::HostName,
        schema: super::Schema,
    ) -> Result<SessionStats, SessionError> {
        Self::read_only(root, id, host, schema, move |db| read(db, id)).await
    }

    #[cfg(test)]
    async fn read_stats(&self) -> SessionStats {
        let id = self.id();
        self.snapshot(move |db| Ok(read(db, id)?)).await.unwrap()
    }
}

fn read(db: &crate::db::Db, session: SessionId) -> Result<SessionStats, crate::db::DbError> {
    let rows = db::agent_paths(db, session, db::Scope::All)?;
    let mut starts = db::stats::starts(db)?;
    let mut agents: BTreeMap<AgentId, AgentStats> = BTreeMap::new();
    let mut models: BTreeMap<ModelRef, ModelStats> = BTreeMap::new();
    for (&row, agent) in &rows {
        let Some(start) = starts.remove(&row) else {
            continue;
        };
        let mut stats = AgentStats {
            name: start.name.unwrap_or_else(|| agent.default_name()),
            depth: agent.depth(),
            model: Some(start.model),
            owner_job: start.owner_job,
            started: time(start.started_millis),
            outcome: start.outcome,
            ..AgentStats::default()
        };
        db::stats::each_request(db, agent, |_, request| {
            // The request's context names the profile, not the agent's current selection.
            let model = models.entry(request.profile.name.clone()).or_default();
            model.usage.add(request.usage);
            stats.usage.add(request.usage);
            match request.purpose {
                ModelPurpose::Compaction => stats.compactions.requested += 1,
                ModelPurpose::Agent => {
                    for counts in [&mut stats.requests, &mut model.requests] {
                        counts.count(&request);
                    }
                }
            }
        })?;
        stats.tools = db::stats::calls(db, row)?;
        stats.jobs = db::stats::jobs(db, row)?;
        stats.compactions.completed = db::stats::count(db, row, EntryKind::Compaction)?;
        stats.compactions.failed = db::stats::count(db, row, EntryKind::CompactionFailed)?;
        agents.insert(agent.clone(), stats);
    }
    let parents: Vec<_> = agents.keys().filter_map(AgentId::parent).collect();
    for parent in parents {
        if let Some(stats) = agents.get_mut(&parent) {
            stats.children += 1;
        }
    }
    let mut tools: BTreeMap<String, ToolStats> = BTreeMap::new();
    let mut totals = Totals::default();
    // Parents sort before their children, so a parent's path is known first.
    let mut paths: HashMap<AgentId, String> = HashMap::new();
    for (agent, stats) in &mut agents {
        stats.parent = agent
            .parent()
            .and_then(|parent| paths.get(&parent).cloned());
        stats.path = match &stats.parent {
            None => "/".into(),
            Some(parent) => format!("{}/{}", parent.trim_end_matches('/'), stats.name),
        };
        // Siblings may share a name; the later one carries its child index.
        if paths.values().any(|path| *path == stats.path) {
            let _ = write!(stats.path, "#{}", agent.path().last().unwrap_or(&0));
        }
        paths.insert(agent.clone(), stats.path.clone());
        totals.agents += 1;
        totals.usage.merge(stats.usage);
        totals.requests.add(stats.requests);
        totals.compactions.add(stats.compactions);
        totals.jobs.add(stats.jobs);
        for (name, tool) in &stats.tools {
            tools.entry(name.clone()).or_default().add(*tool);
            totals.tool_calls.add(*tool);
        }
    }
    // Activation and closing date what they settle at the last activity.
    let (started, finished) = db::stats::span(db)?;
    Ok(SessionStats {
        session,
        host: db::host(db)?,
        initial_prompt: db::root_prompt(db)?,
        started: time(started),
        finished: time(finished),
        agents: agents.into_values().collect(),
        models,
        tools,
        totals,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::tests::{self, attempt, requested, usage};
    use crate::tests::TestRuntime;
    use serde_json::json;
    use skyhook_display::job::JobRole;
    use skyhook_display::provider::protocol::Usage;
    use skyhook_display::provider::protocol::UsageTotals;
    use skyhook_display::session::stats::*;
    use skyhook_display::session::*;
    use skyhook_display::{
        job::JobEnd,
        provider::protocol::{AssistantItem, ToolCall, ToolResult},
        session::{
            AttemptRef, CompletedOutcome, Failure, Message, MessageSeq, ModelPurpose, RequestSeq,
            SessionEvent, UserPart,
        },
    };
    use skyhook_tools::target::ExecutionLocation;
    use skyhook_worker::job::JobId;
    use std::assert_matches;

    /// Journal job `index`, a delegation named `worker`, and start the root's child
    /// `index` under it.
    async fn worker(session: &TestRuntime, index: u32) -> AgentId {
        let job = JobId::new(index.into()).unwrap();
        let workspace = session.root.path();
        let spec = skyhook_display::job::JobSpec {
            role: JobRole::Agent,
            name: Some("worker".parse().unwrap()),
            accepts_input: true,
            location: ExecutionLocation::root(crate::tests::text(workspace)),
            ..crate::tests::job_spec("agent")
        };
        let created = SessionEvent::JobCreated {
            job,
            spec: std::sync::Arc::new(spec),
        };
        let (store, root) = (&session.store, &session.agent);
        store.append(root.clone(), created).await.unwrap();
        tests::start_child(store, root, index, Some(job), workspace).await
    }

    fn totals(input: u64, cached: u64, output: u64) -> UsageTotals {
        UsageTotals {
            input_tokens: input,
            cached_input_tokens: cached,
            cache_write_input_tokens: 0,
            output_tokens: output,
        }
    }

    fn context_event(name: &str) -> SessionEvent {
        let mut profile = tests::profile();
        profile.name = format!("test/{name}").parse().unwrap();
        SessionEvent::ModelContext {
            context: crate::tests::model_context(ModelPurpose::Agent, profile),
        }
    }

    fn completed(
        request: RequestSeq,
        attempt: u64,
        message: MessageSeq,
        outcome: CompletedOutcome,
    ) -> SessionEvent {
        SessionEvent::ResponseCompleted {
            attempt: AttemptRef { request, attempt },
            message,
            outcome,
        }
    }

    fn reply(text: &str) -> SessionEvent {
        SessionEvent::MessageCommitted {
            message: Message::Assistant(vec![AssistantItem::text("answer", 0, text)]),
        }
    }

    fn call(id: &str, position: u32, name: &str) -> AssistantItem {
        AssistantItem::tool_call(
            format!("item-{id}"),
            position,
            ToolCall::new(id, name, json!({})).unwrap(),
        )
    }

    fn result(id: &str, name: &str, is_error: bool) -> Message {
        Message::Tool(ToolResult {
            call_id: id.into(),
            name: name.into(),
            result: json!({}),
            images: Vec::new(),
            is_error,
        })
    }

    /// Shutdown interrupts every agent: a final outcome stays, an idle root is done,
    /// and an idle child that never completed was cut short. Same-named siblings
    /// get distinct paths.
    #[tokio::test]
    async fn shutdown_keeps_final_outcomes_and_sibling_paths_stay_distinct() {
        let session = TestRuntime::new().await;
        let (store, root) = (&session.store, &session.agent);
        let append = |agent: &AgentId, event| {
            let (store, agent) = (store.clone(), agent.clone());
            async move { store.append(agent, event).await.unwrap().sequence }
        };
        let first = worker(&session, 1).await;
        let second = worker(&session, 2).await;
        let context = append(root, context_event("big")).await;
        // The root's turn continues through a response that called tools, and a
        // failure is its final outcome.
        let request = append(root, requested(context)).await.request();
        append(root, attempt(request, 1)).await;
        let message = append(
            root,
            SessionEvent::MessageCommitted {
                message: Message::Assistant(vec![call("a", 0, "read")]),
            },
        )
        .await
        .message();
        let tool_use = completed(request, 1, message, CompletedOutcome::ToolUse);
        append(root, tool_use).await;
        let mid_turn = store.read_stats().await;
        append(
            root,
            SessionEvent::AgentFailed {
                failure: Failure::Other("boom".into()),
            },
        )
        .await;
        // The first child answered but was never completed; the second completed.
        let child_context = append(&first, context_event("big")).await;
        let request = append(&first, requested(child_context)).await.request();
        append(&first, attempt(request, 1)).await;
        let message = append(&first, reply("answered")).await.message();
        append(
            &first,
            completed(request, 1, message, CompletedOutcome::Answer),
        )
        .await;
        append(&second, SessionEvent::AgentCompleted).await;
        for agent in [&first, &second, root] {
            append(agent, SessionEvent::AgentInterrupted).await;
        }
        let stats = store.read_stats().await;
        let outcome = |index: usize| stats.agents[index].outcome.clone();
        let boom = FailureReport::from(Failure::Other("boom".into()));
        assert_matches!(outcome(0), AgentOutcome::Failed { failure, .. } if failure == boom);
        assert_matches!(outcome(1), AgentOutcome::Interrupted { .. });
        assert_matches!(outcome(2), AgentOutcome::Completed { .. });
        assert!(
            stats
                .agents
                .iter()
                .all(|agent| agent.outcome.finished_at().is_some())
        );
        assert_eq!(mid_turn.agents[0].outcome, AgentOutcome::Running);
        assert_eq!(stats.agents[1].path, "/worker");
        assert_eq!(stats.agents[2].path, "/worker#2");
        assert_eq!(stats.agents[0].tools["read"].unanswered, 1);
    }

    #[tokio::test]
    async fn journal_is_summarised_per_agent_model_and_tool() {
        let session = TestRuntime::new().await;
        let (store, root) = (&session.store, &session.agent);
        let append = |agent: &AgentId, event| {
            let (store, agent) = (store.clone(), agent.clone());
            async move { store.append(agent, event).await.unwrap().sequence }
        };
        append(
            root,
            SessionEvent::MessageCommitted {
                message: Message::User(vec![UserPart::Text {
                    text: "survey the\n  repo".into(),
                }]),
            },
        )
        .await;
        let context = append(root, context_event("big")).await;
        let request = append(root, requested(context)).await.request();
        append(root, attempt(request, 1)).await;
        append(
            root,
            SessionEvent::ModelFailed {
                attempt: AttemptRef {
                    request,
                    attempt: 1,
                },
                failure: skyhook_display::session::AttemptFailure::Final(Failure::Other(
                    "flaky".into(),
                )),
            },
        )
        .await;
        append(root, attempt(request, 2)).await;
        let message = append(
            root,
            SessionEvent::MessageCommitted {
                message: Message::Assistant(vec![call("a", 0, "read"), call("b", 1, "exec")]),
            },
        )
        .await
        .message();
        append(
            root,
            completed(request, 2, message, CompletedOutcome::ToolUse),
        )
        .await;
        append(
            root,
            SessionEvent::Usage {
                request,
                usage: usage(100, 40, 7),
            },
        )
        .await;
        append(
            root,
            SessionEvent::MessageCommitted {
                message: result("a", "read", true),
            },
        )
        .await;
        let job = JobId::new(1).unwrap();
        let child = worker(&session, 1).await;
        let child_context = append(&child, context_event("big")).await;
        let open = append(&child, requested(child_context)).await.request();
        append(&child, attempt(open, 1)).await;
        append(
            &child,
            SessionEvent::ModelAttemptInterrupted(AttemptRef {
                request: open,
                attempt: 1,
            }),
        )
        .await;
        append(
            &child,
            SessionEvent::Usage {
                request: open,
                // Unreported counts add nothing to the totals.
                usage: Usage {
                    input_tokens: Some(5),
                    output_tokens: Some(1),
                    ..Usage::default()
                },
            },
        )
        .await;
        // A completed child is retained: a shutdown-time interruption does not
        // change its outcome, but its next request makes it running again.
        append(&child, SessionEvent::AgentCompleted).await;
        append(&child, SessionEvent::AgentInterrupted).await;
        let retained = store.read_stats().await;
        let completed_at = match retained.agents[1].outcome {
            AgentOutcome::Completed { at } => at,
            ref outcome => panic!("retained child reported {outcome:?}"),
        };
        append(&child, requested(child_context)).await;
        let resumed = store.read_stats().await;
        assert_eq!(resumed.agents[1].outcome, AgentOutcome::Running);
        append(&child, SessionEvent::AgentInterrupted).await;
        append(
            root,
            SessionEvent::JobFinished {
                job,
                state: JobEnd::Interrupted,
                diagnostic: None,
                images: Vec::new(),
            },
        )
        .await;
        let open_call = store.read_stats().await;
        let exec = open_call.agents[0].tools["exec"];
        assert_eq!((exec.calls, exec.errors, exec.unanswered), (1, 0, 1));
        // Its next request follows a result for every call.
        append(
            root,
            SessionEvent::MessageCommitted {
                message: result("b", "exec", false),
            },
        )
        .await;
        // The root never completes: once a response ends its turn, the shutdown
        // interruption reports it as done.
        let ended = append(root, requested(context)).await.request();
        append(root, attempt(ended, 1)).await;
        let message = append(root, reply("done")).await.message();
        append(root, completed(ended, 1, message, CompletedOutcome::Answer)).await;
        append(root, SessionEvent::AgentInterrupted).await;

        let stats = store.read_stats().await;
        assert_eq!(stats.initial_prompt.as_deref(), Some("survey the\n  repo"));
        assert_eq!(stats.agents.len(), 2);
        let (root_stats, child_stats) = (&stats.agents[0], &stats.agents[1]);
        assert_eq!(
            (root_stats.path.as_str(), root_stats.name.as_str()),
            ("/", "root")
        );
        assert_eq!(
            (child_stats.path.as_str(), child_stats.name.as_str()),
            ("/worker", "worker")
        );
        assert_eq!(child_stats.parent.as_deref(), Some("/"));
        assert_eq!((root_stats.depth, child_stats.depth), (0, 1));
        assert_eq!(child_stats.owner_job, Some(job));
        assert_eq!(root_stats.children, 1);
        let (current, big): (ModelRef, ModelRef) =
            ("test/test".parse().unwrap(), "test/big".parse().unwrap());
        assert_eq!(root_stats.model.as_ref(), Some(&current));
        assert_matches!(root_stats.outcome, AgentOutcome::Completed { .. });
        assert_matches!(
            child_stats.outcome,
            AgentOutcome::Interrupted { at } if at >= completed_at
        );
        assert!(child_stats.started >= stats.started && stats.finished >= root_stats.started);
        assert_eq!(
            root_stats.requests,
            RequestStats {
                requested: 2,
                completed: 2,
                failed: 0,
                interrupted: 0,
                attempts: 3,
            }
        );
        // Both child requests were cut short: one mid-attempt, one before any attempt.
        assert_eq!(
            (
                child_stats.requests.requested,
                child_stats.requests.interrupted
            ),
            (2, 2)
        );
        assert_eq!(stats.models[&big].requests.requested, 4);
        assert_eq!(root_stats.usage, totals(100, 40, 7));
        assert_eq!(root_stats.jobs.agents, 1);
        let read = root_stats.tools["read"];
        let exec = root_stats.tools["exec"];
        assert_eq!((read.calls, read.errors, read.unanswered), (1, 1, 0));
        assert_eq!((exec.calls, exec.errors, exec.unanswered), (1, 0, 0));
        // The request's context names the profile, not the agent's current selection.
        assert_eq!(stats.models.keys().collect::<Vec<_>>(), [&big]);
        assert_eq!(stats.models[&big].usage, totals(105, 40, 8));
        assert_eq!(stats.models[&big].requests.completed, 2);
        assert_eq!(stats.models[&big].requests.attempts, 4);
        assert_eq!(stats.totals.usage, totals(105, 40, 8));
        assert_eq!(stats.totals.tool_calls.calls, 2);
        assert_eq!(stats.tools.len(), 2);
        assert_eq!(stats.totals.agents, 2);
        let json = serde_json::to_value(&stats).unwrap();
        assert_eq!(json["agents"][1]["outcome"]["state"], "interrupted");
        assert_eq!(json["agents"][0]["tools"]["read"]["errors"], 1);
    }
}
