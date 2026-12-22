//! Session accounting from the current-state rows, bounded by the agents, models
//! and tools being reported rather than the number of requests.

use std::collections::{BTreeMap, HashMap, HashSet, hash_map::Entry};
use std::fmt::Write as _;
use std::ops::ControlFlow::Continue;

use serde::{Deserialize, Serialize};

use super::{
    agent_state::{PROFILED, outcome_at},
    decode::{job_at, model_ref, parsed},
    requests::usage_at,
    *,
};
use skyhook_display::identity::{AgentId, HostName, SessionId};
use skyhook_display::job::JobRole;
use skyhook_display::provider::{
    model::{Effort, ModelRef},
    protocol::{UsageTotals, WireModel},
};
use skyhook_display::session::{EntryKind, ModelPurpose, requests::PhaseKind, stats::*};

// Start at the calls: scanning the journal for commits visits every other event too.
// A call in a request tail is not a committed call.
const CALLS: &str = "FROM tool_call c CROSS JOIN assistant_item i ON i.id = c.item \
    CROSS JOIN message_commit mc ON mc.message = i.message \
    CROSS JOIN entry e ON e.seq = mc.entry AND e.kind = ?1";

const REQUESTS: &str = "FROM request_state s JOIN model_request r ON r.entry = s.request \
    JOIN model_context c ON c.entry = r.context";

fn times(db: &Db) -> DbResult<(i64, i64)> {
    // Activation and closing date what they settle at the last activity.
    let times = db.query_row(
        "SELECT coalesce((SELECT created_millis FROM entry ORDER BY seq LIMIT 1), 0), \
             coalesce(max(created_millis), 0) FROM entry",
        Vec::new(),
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    Ok(times.unwrap_or_default())
}

pub(in crate::session) fn listing(
    db: &Db,
    session: SessionId,
    host: HostName,
) -> DbResult<StatsRow> {
    let (started, finished) = times(db)?;
    let (requested, completed, tool_calls) = db
        .query_row(
            format!(
                "SELECT count(*), count(*) FILTER (WHERE s.phase = ?2), \
                     (SELECT count(*) {CALLS}) \
                 {REQUESTS} WHERE c.purpose = ?3"
            ),
            params![
                EntryKind::MessageCommitted,
                PhaseKind::Completed,
                ModelPurpose::Agent
            ],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?
        .unwrap_or_default();
    let mut usage = UsageTotals::default();
    let mut agents = 0;
    db.scan(
        "SELECT input_tokens, cached_input_tokens, cache_write_input_tokens, output_tokens, agent \
         FROM agent_state",
        Vec::new(),
        |row| {
            agents += 1;
            let counts = usage_at(row, 0)?;
            // Agent usage includes compactions and retries. A stored count at the
            // signed limit may have lost tokens: sum that agent's requests as the
            // full report does, saturating at u64::MAX instead.
            let tokens = [
                counts.input_tokens,
                counts.cached_input_tokens,
                counts.cache_write_input_tokens,
                counts.output_tokens,
            ];
            if tokens.contains(&Some(i64::MAX as u64)) {
                db.scan(
                    "SELECT input_tokens, cached_input_tokens, cache_write_input_tokens, \
                         output_tokens FROM request_state WHERE agent = ?1",
                    params![row.get::<i64>(4)?],
                    |request| {
                        usage.add(usage_at(request, 0)?);
                        DbResult::Ok(Continue(()))
                    },
                )?;
            } else {
                usage.add(counts);
            }
            DbResult::Ok(Continue(()))
        },
    )?;
    Ok(StatsRow {
        session,
        host,
        prompt: root_prompt(db)?.map(|p| skyhook_display::words::brief(&p, 60)),
        started: time(started),
        finished: time(finished),
        agents,
        requested,
        completed,
        tool_calls,
        usage,
    })
}

pub(in crate::session) fn read(db: &Db, session: SessionId) -> DbResult<SessionStats> {
    let ids = agent_paths(db, session, Scope::All)?;
    let mut rows = agents(db, &ids)?;
    let models = requests(db, &mut rows)?;
    let mut tools: BTreeMap<String, ToolStats> = BTreeMap::new();
    let mut totals = Totals::default();
    // Parents sort before their children. The later of two same-named siblings
    // carries its child index, including in the paths of its descendants.
    let mut ordered: Vec<_> = ids.into_iter().collect();
    ordered.sort_unstable_by(|a, b| a.1.cmp(&b.1));
    let mut agents: BTreeMap<AgentId, AgentStats> = BTreeMap::new();
    let mut paths = HashSet::new();
    for (row, id) in ordered {
        let Some(mut stats) = rows.remove(&row) else {
            continue;
        };
        if let Some(parent) = id.parent().and_then(|p| agents.get_mut(&p)) {
            parent.children += 1;
            stats.parent = Some(parent.path.clone());
            stats.path = format!("{}/{}", parent.path.trim_end_matches('/'), stats.name);
            if !paths.insert(stats.path.clone()) {
                let _ = write!(stats.path, "#{}", id.path().last().unwrap_or(&0));
            }
        } else {
            stats.path = "/".into();
        }
        totals.agents += 1;
        totals.usage.merge(stats.usage);
        totals.requests.add(stats.requests);
        totals.compactions.add(stats.compactions);
        totals.jobs.add(stats.jobs);
        for (name, tool) in &stats.tools {
            tools.entry(name.clone()).or_default().add(*tool);
            totals.tool_calls.add(*tool);
        }
        agents.insert(id, stats);
    }
    let (started, finished) = times(db)?;
    Ok(SessionStats {
        session,
        host: host(db, session)?,
        initial_prompt: root_prompt(db)?,
        started: time(started),
        finished: time(finished),
        agents: agents.into_values().collect(),
        models,
        tools,
        totals,
    })
}

fn agents(db: &Db, ids: &HashMap<i64, AgentId>) -> DbResult<HashMap<i64, AgentStats>> {
    let mut agents = HashMap::with_capacity(ids.len());
    db.scan(
        format!(
            "SELECT a.id, e.created_millis, m.provider, m.name, a.owner_job, j.name, \
               s.outcome, f.failure, f.provider, f.detail, x.created_millis, \
               (SELECT count(*) FROM entry WHERE agent = a.id AND kind = ?2), \
               (SELECT count(*) FROM entry WHERE agent = a.id AND kind = ?3) \
             FROM agent_state s JOIN agent a ON a.id = s.agent \
             JOIN entry e ON e.agent = a.id AND e.kind = ?1 \
             JOIN model_profile p ON p.id = {PROFILED} JOIN model m ON m.id = p.model \
             LEFT JOIN job j ON j.id = a.owner_job \
             LEFT JOIN entry x ON x.seq = s.outcome_entry \
             LEFT JOIN failure f ON f.entry = s.outcome_entry"
        ),
        params![
            EntryKind::AgentStarted,
            EntryKind::Compaction,
            EntryKind::CompactionFailed
        ],
        |row| {
            let key = row.get::<i64>(0)?;
            let id = &ids[&key];
            let outcome = match outcome_at(row, 6)? {
                Some(outcome) => AgentOutcome::of(outcome, row.get(10)?),
                None => AgentOutcome::Running,
            };
            agents.insert(
                key,
                AgentStats {
                    started: time(row.get(1)?),
                    model: Some(model_ref(&row.get::<String>(2)?, &row.get::<String>(3)?)?),
                    owner_job: job_at(row, 4)?,
                    name: row
                        .get::<Option<String>>(5)?
                        .unwrap_or_else(|| id.default_name()),
                    depth: id.depth(),
                    outcome,
                    compactions: CompactionStats {
                        requested: 0,
                        completed: row.get(11)?,
                        failed: row.get(12)?,
                    },
                    ..AgentStats::default()
                },
            );
            DbResult::Ok(Continue(()))
        },
    )?;
    db.scan(
        format!(
            "SELECT e.agent, c.name, count(*), coalesce(sum(r.is_error), 0), count(*) - count(r.message) \
             {CALLS} LEFT JOIN tool_result r ON r.call = c.item GROUP BY e.agent, c.name"
        ),
        params![EntryKind::MessageCommitted],
        |row| {
            if let Some(agent) = agents.get_mut(&row.get::<i64>(0)?) {
                let tool = ToolStats {
                    calls: row.get(2)?,
                    errors: row.get(3)?,
                    unanswered: row.get(4)?,
                };
                agent.tools.insert(row.get(1)?, tool);
            }
            DbResult::Ok(Continue(()))
        },
    )?;
    db.scan(
        "SELECT agent, role, count(*) FROM job GROUP BY agent, role",
        Vec::new(),
        |row| {
            if let Some(agent) = agents.get_mut(&row.get::<i64>(0)?) {
                *match enum_column(row, 1)? {
                    JobRole::Tool | JobRole::Wait => &mut agent.jobs.tools,
                    JobRole::Agent => &mut agent.jobs.agents,
                    JobRole::Script => &mut agent.jobs.scripts,
                    JobRole::Question => &mut agent.jobs.questions,
                } += row.get::<u64>(2)?;
            }
            DbResult::Ok(Continue(()))
        },
    )?;
    Ok(agents)
}

/// The context names the request's historical profile; usage includes all attempts
/// and compactions, while only agent-purpose requests count toward request outcomes.
fn requests(
    db: &Db,
    agents: &mut HashMap<i64, AgentStats>,
) -> DbResult<BTreeMap<ModelRef, ModelStats>> {
    let mut models = HashMap::new();
    db.scan(
        format!(
            "SELECT s.agent, c.purpose, s.phase, s.attempts, s.input_tokens, s.cached_input_tokens, \
                 s.cache_write_input_tokens, s.output_tokens, p.model \
             {REQUESTS} JOIN model_profile p ON p.id = c.profile"
        ),
        Vec::new(),
        |row| {
            let Some(agent) = agents.get_mut(&row.get::<i64>(0)?) else {
                return Ok(Continue(()));
            };
            // Resolve the name once per model, not on every request using it.
            let (_, model) = match models.entry(row.get::<i64>(8)?) {
                Entry::Occupied(m) => m.into_mut(),
                Entry::Vacant(m) => {
                    let Some(name) = db.query_row(
                        "SELECT provider, name FROM model WHERE id = ?1",
                        params![*m.key()],
                        |row| model_ref(row.get_str(0)?, row.get_str(1)?),
                    )?
                    else {
                        return Ok(Continue(()));
                    };
                    m.insert((name, ModelStats::default()))
                }
            };
            let usage = usage_at(row, 4)?;
            agent.usage.add(usage);
            model.usage.add(usage);
            match enum_column(row, 1)? {
                ModelPurpose::Compaction => agent.compactions.requested += 1,
                ModelPurpose::Agent => {
                    let counts = RequestStats::of(enum_column(row, 2)?, row.get(3)?);
                    agent.requests.add(counts);
                    model.requests.add(counts);
                }
            }
            DbResult::Ok(Continue(()))
        },
    )?;
    Ok(models.into_values().collect())
}

/// A model at one reasoning effort, with the agents that ran on it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelUse {
    /// The name its provider was asked for.
    pub model: WireModel,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<Effort>,
    /// An agent that changed models counts under each it made a request of.
    pub agents: u64,
}

/// Each model the session's agents made requests of, the one of the most agents first.
pub fn models(db: &Db) -> DbResult<Vec<ModelUse>> {
    db.query(
        "SELECT p.served, p.reasoning, count(DISTINCT s.agent) AS agents \
         FROM request_state s JOIN model_request r ON r.entry = s.request \
         JOIN model_context c ON c.entry = r.context AND c.purpose = ?1 \
         JOIN model_profile p ON p.id = c.profile \
         GROUP BY p.served, p.reasoning ORDER BY agents DESC, p.served, p.reasoning",
        params![ModelPurpose::Agent],
        |row| {
            Ok(ModelUse {
                model: parsed(row.get(0)?)?,
                reasoning: optional_enum_column(row, 1)?,
                agents: row.get(2)?,
            })
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{
        db::tests::Fixture,
        tests::{attempt, child_started, committed, profile, requested, text_message, usage},
    };
    use serde_json::json;
    use skyhook_base::job::JobId;
    use skyhook_display::{
        job::{JobEnd, JobSpec},
        provider::protocol::{AssistantItem, ToolCall, ToolResult, Usage, UsageTotals},
        session::{
            AttemptFailure, AttemptRef, CompletedOutcome, Failure, FailureReport, Message,
            SessionEvent,
        },
    };
    use skyhook_tools::target::ExecutionLocation;
    use std::assert_matches;

    impl Fixture {
        fn stats(&self) -> SessionStats {
            let stats = read(&self.db, self.records[0].agent.session()).unwrap();
            let row = listing(&self.db, stats.session, stats.host.clone()).unwrap();
            assert_eq!(row.started, stats.started);
            assert_eq!(row.finished, stats.finished);
            assert_eq!(row.agents, stats.totals.agents);
            assert_eq!(row.completed, stats.totals.requests.completed);
            assert_eq!(row.requested, stats.totals.requests.requested);
            assert_eq!(row.tool_calls, stats.totals.tool_calls.calls);
            assert_eq!(row.usage, stats.totals.usage);
            stats
        }

        fn worker(&mut self, root: &AgentId, index: u32) -> AgentId {
            let job = JobId::new(index.into()).unwrap();
            let location = ExecutionLocation::root("/w".into());
            let spec = JobSpec {
                role: JobRole::Agent,
                name: Some("worker".parse().unwrap()),
                accepts_input: true,
                location: location.clone(),
                ..crate::tests::job_spec("agent")
            };
            self.one(root.clone(), SessionEvent::job_created(job, spec.into()));
            let child = root.child(index);
            self.one(child.clone(), child_started(Some(job), location));
            child
        }

        fn begin(&mut self, agent: &AgentId, context: RecordSeq) -> AttemptRef {
            let request = self.one(agent.clone(), requested(context)).request();
            self.one(agent.clone(), attempt(request, 1));
            AttemptRef {
                request,
                attempt: 1,
            }
        }

        fn respond(&mut self, agent: &AgentId, attempt: AttemptRef, tools: &[&str]) {
            let (items, outcome) = if tools.is_empty() {
                (
                    vec![AssistantItem::text("answer", 0, "done")],
                    CompletedOutcome::Answer,
                )
            } else {
                let items = tools
                    .iter()
                    .enumerate()
                    .map(|(position, &name)| {
                        let call = ToolCall::new(name, name, json!({})).unwrap();
                        AssistantItem::tool_call(format!("item-{name}"), position as u32, call)
                    })
                    .collect();
                (items, CompletedOutcome::ToolUse)
            };
            let message = self
                .one(agent.clone(), committed(Message::Assistant(items)))
                .message();
            self.one(
                agent.clone(),
                SessionEvent::ResponseCompleted {
                    attempt,
                    message,
                    outcome,
                    reasoning: Vec::new(),
                },
            );
        }
    }

    fn context(model: &str) -> SessionEvent {
        let mut profile = profile();
        profile.name = model.parse().unwrap();
        SessionEvent::ModelContext {
            context: crate::tests::model_context(ModelPurpose::Agent, profile),
        }
    }

    fn result(name: &str, is_error: bool) -> SessionEvent {
        committed(Message::Tool(ToolResult {
            call_id: name.into(),
            name: name.into(),
            result: json!({}).into(),
            images: Vec::new(),
            is_error,
        }))
    }

    #[test]
    fn listing_previews_the_prompt_and_counts_compaction_usage_but_not_calls() {
        let mut f = Fixture::new();
        let root = f.start("/w");
        let prefix = "é".repeat(58);
        let text = format!("  {prefix}\n   \0more");
        f.one(root.clone(), committed(text_message(&text)));
        let compact = f.one(
            root.clone(),
            SessionEvent::ModelContext {
                context: crate::tests::model_context(ModelPurpose::Compaction, profile()),
            },
        );
        let request = f.begin(&root, compact);
        f.one(
            root.clone(),
            SessionEvent::usage(request.request, Usage::prompted(i64::MAX as u64, 3, 2, 1))
                .unwrap(),
        );
        f.one(root.clone(), SessionEvent::ModelAttemptInterrupted(request));
        let ctx = f.one(root.clone(), context("test/small"));
        let agent = f.begin(&root, ctx);
        f.one(
            root.clone(),
            SessionEvent::usage(agent.request, usage(1, 0, 0)).unwrap(),
        );

        let row = listing(&f.db, root.session(), crate::session::tests::host()).unwrap();
        assert_eq!(row.prompt.unwrap(), format!("{prefix} \0…"));
        assert_eq!((row.completed, row.requested), (0, 1));
        assert_eq!(row.usage.input_tokens, (i64::MAX as u64) + 1);
        assert_eq!(row.usage.cache_write_input_tokens, 2);
    }

    #[test]
    fn shutdown_keeps_final_outcomes_and_sibling_paths_stay_distinct() {
        let mut f = Fixture::new();
        let root = f.start("/w");
        let first = f.worker(&root, 1);
        let second = f.worker(&root, 2);
        // The root failed mid-turn, after calling a tool.
        let ctx = f.one(root.clone(), context("test/big"));
        let request = f.begin(&root, ctx);
        f.respond(&root, request, &["read"]);
        let used = SessionEvent::usage(request.request, usage(100, 40, 7)).unwrap();
        f.one(root.clone(), used);
        assert_eq!(f.stats().agents[0].outcome, AgentOutcome::Running);
        let failure = Failure::Other("boom".into());
        let boom = FailureReport::from(failure.clone());
        f.one(root.clone(), SessionEvent::AgentFailed { failure });
        // The first child answered but was never completed; the second completed.
        let ctx = f.one(first.clone(), context("test/small"));
        let request = f.begin(&first, ctx);
        f.respond(&first, request, &[]);
        f.one(second.clone(), SessionEvent::AgentCompleted);
        for agent in [first, second, root] {
            f.one(agent, SessionEvent::AgentInterrupted);
        }
        let stats = f.stats();
        let outcome = |index: usize| stats.agents[index].outcome.clone();
        assert_matches!(outcome(0), AgentOutcome::Failed { failure, .. } if failure == boom);
        assert_matches!(outcome(1), AgentOutcome::Interrupted { .. });
        assert_matches!(outcome(2), AgentOutcome::Completed { .. });
        for agent in &stats.agents {
            assert!(agent.outcome.finished_at().is_some());
        }
        assert_eq!(stats.agents[1].path, "/worker");
        assert_eq!(stats.agents[2].path, "/worker#2");
        assert_eq!(stats.agents[0].tools["read"].unanswered, 1);
        for (index, model) in [(0, "test/big"), (1, "test/small")] {
            let model = model.parse::<ModelRef>().unwrap();
            assert_eq!(stats.models[&model].requests, stats.agents[index].requests);
            assert_eq!(stats.models[&model].usage, stats.agents[index].usage);
        }
    }

    /// Agents are counted once however many requests they made, under the name their provider was
    /// asked for, and only for the requests of their own turns.
    #[test]
    fn models_are_counted_by_the_agents_that_ran_on_them() {
        let mut f = Fixture::new();
        assert_eq!(models(&f.db).unwrap(), []);
        let of = |purpose, model: &str, reasoning| {
            let mut profile = profile();
            profile.profile.model = model.parse().unwrap();
            profile.profile.reasoning = reasoning;
            SessionEvent::ModelContext {
                context: crate::tests::model_context(purpose, profile),
            }
        };
        let root = f.start("/w");
        let workers = [f.worker(&root, 1), f.worker(&root, 2)];
        for agent in &workers {
            let big = of(ModelPurpose::Agent, "big", Some(Effort::High));
            let context = f.one(agent.clone(), big);
            f.begin(agent, context);
            f.begin(agent, context);
        }
        for (purpose, model) in [
            (ModelPurpose::Compaction, "summary"),
            (ModelPurpose::Agent, "big"),
        ] {
            let context = f.one(root.clone(), of(purpose, model, None));
            f.begin(&root, context);
        }
        let ran = |reasoning, agents| ModelUse {
            model: "big".parse().unwrap(),
            reasoning,
            agents,
        };
        let expected = [ran(Some(Effort::High), 2), ran(None, 1)];
        assert_eq!(models(&f.db).unwrap(), expected);
    }

    #[test]
    fn journal_is_summarised_per_agent_model_and_tool() {
        let mut f = Fixture::new();
        let root = f.start("/w");
        let prompt = "survey\0the\n  repo";
        f.one(root.clone(), committed(text_message(prompt)));
        let ctx = f.one(root.clone(), context("test/big"));
        let first = f.begin(&root, ctx);
        let failure = AttemptFailure::Final(Failure::Other("flaky".into()));
        f.one(
            root.clone(),
            SessionEvent::ModelFailed {
                attempt: first,
                failure,
            },
        );
        assert_eq!(f.stats().totals.requests.failed, 1);
        let request = first.request;
        f.one(root.clone(), attempt(request, 2));
        let retry = AttemptRef {
            request,
            attempt: 2,
        };
        f.respond(&root, retry, &["read", "exec"]);
        let used = usage(100, 40, 7);
        f.one(root.clone(), SessionEvent::usage(request, used).unwrap());
        f.one(root.clone(), result("read", true));
        let job = JobId::new(1).unwrap();
        let child = f.worker(&root, 1);
        let child_context = f.one(child.clone(), context("test/big"));
        let open = f.begin(&child, child_context);
        f.one(child.clone(), SessionEvent::ModelAttemptInterrupted(open));
        let reported = Usage {
            input_tokens: Some(5),
            output_tokens: Some(1),
            ..Usage::default()
        };
        f.one(
            child.clone(),
            SessionEvent::usage(open.request, reported).unwrap(),
        );
        // An interruption retains a completed child until its next request.
        f.one(child.clone(), SessionEvent::AgentCompleted);
        f.one(child.clone(), SessionEvent::AgentInterrupted);
        let completed_at = match f.stats().agents[1].outcome {
            AgentOutcome::Completed { at } => at,
            ref outcome => panic!("retained child reported {outcome:?}"),
        };
        // A call in a request's tail isn't a committed call by the child.
        let mut next = requested(child_context);
        let SessionEvent::ModelRequested { tail, .. } = &mut next else {
            unreachable!()
        };
        let call = ToolCall::new("example", "read", json!({})).unwrap();
        tail.push(Message::Assistant(vec![AssistantItem::tool_call(
            "example", 0, call,
        )]));
        f.one(child.clone(), next);
        assert_eq!(f.stats().agents[1].outcome, AgentOutcome::Running);
        f.one(child, SessionEvent::AgentInterrupted);
        f.one(
            root.clone(),
            SessionEvent::JobFinished {
                job,
                state: JobEnd::Interrupted,
                diagnostic: None,
                images: Vec::new(),
                outcome: None,
            },
        );
        let exec = f.stats().agents[0].tools["exec"];
        assert_eq!((exec.calls, exec.errors, exec.unanswered), (1, 0, 1));
        f.one(root.clone(), result("exec", false));
        // The idle root is done when shutdown interrupts it.
        let ended = f.begin(&root, ctx);
        f.respond(&root, ended, &[]);
        f.one(root, SessionEvent::AgentInterrupted);
        let stats = f.stats();
        assert_eq!(stats.initial_prompt.as_deref(), Some(prompt));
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
        let big: ModelRef = "test/big".parse().unwrap();
        assert_eq!(root_stats.model, Some(profile().name));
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
        assert_eq!(child_stats.requests.requested, 2);
        assert_eq!(child_stats.requests.interrupted, 2);
        assert_eq!(stats.totals.requests.requested, 4);
        let mut total = UsageTotals::default();
        total.add(used);
        assert_eq!(root_stats.usage, total);
        total.add(reported);
        assert_eq!(child_stats.usage.input_tokens, 5);
        assert_eq!(root_stats.jobs.agents, 1);
        let read = root_stats.tools["read"];
        let exec = root_stats.tools["exec"];
        assert_eq!((read.calls, read.errors, read.unanswered), (1, 1, 0));
        assert_eq!((exec.calls, exec.errors, exec.unanswered), (1, 0, 0));
        // The request's context names the profile, not the agent's current selection.
        assert_eq!(stats.models.keys().collect::<Vec<_>>(), [&big]);
        assert_eq!(stats.models[&big].usage, total);
        assert_eq!(stats.models[&big].requests, stats.totals.requests);
        assert_eq!(stats.totals.requests.completed, 2);
        assert_eq!(stats.totals.requests.attempts, 4);
        assert_eq!(stats.totals.usage, total);
        assert_eq!(stats.totals.tool_calls.calls, 2);
        assert_eq!(stats.tools.len(), 2);
        assert_eq!(stats.totals.agents, 2);
        let json = serde_json::to_value(&stats).unwrap();
        assert_eq!(json["agents"][1]["outcome"]["state"], "interrupted");
        assert_eq!(json["agents"][0]["tools"]["read"]["errors"], 1);
    }
}
