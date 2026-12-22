//! Agent-facing event waiting, separate from saved-output inspection.

use super::{AgentId, JobId, SessionRuntime};

mod delivery;
use crate::{
    job::Waiting,
    session::{CoreState, Key, Wait},
    tool::{ToolContext, ToolError, ToolOutput},
};
pub(super) use delivery::Boundary;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use skyhook_base::failure::{Effects, Operation, Subject};
use std::{num::NonZeroU64, time::Duration};
use tokio::time::Instant;

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct WaitArgs {
    /// Maximum seconds to wait
    #[schemars(extend("default" = DEFAULT_WAIT))]
    pub(super) timeout: Option<NonZeroU64>,
}

const DEFAULT_WAIT: u64 = 1800;

impl WaitArgs {
    fn deadline(self, entered: Instant) -> Result<Instant, ToolError> {
        let seconds = self.timeout.map_or(DEFAULT_WAIT, NonZeroU64::get);
        entered
            .checked_add(Duration::from_secs(seconds))
            .ok_or_else(|| {
                ToolError::invalid_arguments("timeout exceeds the clock's range")
                    .operation(Operation::Validate, Subject::argument(["timeout"]))
                    .effects(Effects::NotStarted)
            })
    }
}

#[derive(Serialize, JsonSchema, Debug, PartialEq)]
#[serde(rename_all = "snake_case")]
pub(super) enum WakeReason {
    Event,
    Timeout,
}

#[derive(Serialize, JsonSchema, Debug, PartialEq)]
pub(super) struct WaitOutput {
    pub(super) reason: WakeReason,
    /// Whole seconds waited
    pub(super) waited_s: u64,
}

/// The result a cancelled wait's error carries, read as its output would be.
#[derive(Serialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
enum Unwoken {
    Cancelled { waited_s: u64 },
}

/// The core can decide before its reply reaches the waiter. Reserve the
/// script's cursor in that decision, but advance it only on receipt: even a
/// timeout during the journal sync must leave the event for another wait.
struct Wake {
    runtime: std::sync::Weak<SessionRuntime>,
    claim: Option<(AgentId, JobId)>,
    reported: bool,
}

impl Drop for Wake {
    fn drop(&mut self) {
        let Some((agent, script)) = self.claim.take() else {
            return;
        };
        let Some(runtime) = self.runtime.upgrade() else {
            return;
        };
        let reported = self.reported;
        runtime.store.enqueue(move |state| {
            let offered = state
                .agents
                .get_mut(&agent)
                .and_then(|facts| facts.window.offered.remove(&script));
            if reported && let Some(floor) = offered {
                state.jobs.shown(script, floor);
            }
        });
    }
}

impl SessionRuntime {
    async fn event(&self, agent: AgentId, caller: JobId, deadline: Instant) -> Option<WakeReason> {
        let keys = [Key::Agent(agent.clone()), Key::Job(caller)];
        let owner = agent.clone();
        let decide = move |state: &CoreState| {
            let Some(facts) = state.agents.get(&owner) else {
                return Some(Waiting::Cancelled);
            };
            let window = &facts.window;
            let waiting = state.jobs.waiting(
                &owner,
                caller,
                window.inputs,
                state.agents.has_input(&owner),
                window.settled(),
            )?;
            match waiting {
                Waiting::Script(script, _) if window.offered.contains_key(&script) => None,
                _ => Some(waiting),
            }
        };
        let runtime = self.this.clone();
        let take = move |state: &mut CoreState, waiting| {
            let claim = match waiting {
                Waiting::Cancelled => return None,
                Waiting::Model => None,
                Waiting::Script(script, floor) => {
                    let facts = state.agents.get_mut(&agent)?;
                    facts.window.offered.insert(script, floor);
                    Some((agent, script))
                }
            };
            Some(Wake {
                runtime,
                claim,
                reported: false,
            })
        };
        // Park before deciding so waits deferring to one another are released.
        let park = move |state: &mut CoreState| state.jobs.park(caller);
        let wait = move |()| Wait::taking(keys, decide, take);
        tokio::select! {
            biased;
            wake = self.store.until_after(park, wait) => wake.ok().flatten().map(|mut wake| {
                wake.reported = true;
                WakeReason::Event
            }),
            () = tokio::time::sleep_until(deadline) => Some(WakeReason::Timeout),
        }
    }

    pub(super) async fn wait_for_event(
        &self,
        context: &ToolContext,
        args: WaitArgs,
    ) -> Result<WaitOutput, ToolError> {
        let entered = Instant::now();
        let deadline = args.deadline(entered)?;
        let (agent, caller) = (context.agent().clone(), context.job());
        if self.agents(|agents| agents.get(&agent).is_none()) {
            return Err(ToolError::failed("calling agent is not active").operation(
                Operation::Lookup,
                Subject::Label(format!("calling agent {agent}")),
            ));
        }
        let reason = self.event(agent, caller, deadline).await;
        let waited_s = entered.elapsed().as_secs();
        match reason {
            Some(reason) => Ok(WaitOutput { reason, waited_s }),
            None => Err(ToolError::cancelled()
                .operation(Operation::Wait, Subject::Job(caller))
                .with_result(ToolOutput::new(serde_json::json!(Unwoken::Cancelled {
                    waited_s
                })))),
        }
    }
}

// Tests run in real time: a paused clock would advance while the session core's
// thread works. A timeout under test fires through `time_out` once nothing else
// can end its wait.
#[cfg(test)]
pub(super) mod tests {
    use std::sync::Arc;

    use serde_json::Value;

    use super::super::*;
    use crate::agent::inbox::Coalescing;
    use crate::agent::tests::*;
    pub(super) use crate::agent::tests::{
        AssistantItem, Script, Step, activity_is, bounded, continue_turn, delegating,
        enqueue_prompts, found, job_found, jobs_found, open_session, rendered, response,
        spawn_prompt, until,
    };
    pub(super) use crate::agent::tests::{Sent, SentPart};
    use crate::{job::JobOutcome, tool::ToolOutput};
    use skyhook_display::job::{JobEnvelope, JobSpec, JobState};

    /// Gated steps, each served to the named model profile's next request.
    pub(in crate::agent) fn tracking_all(
        steps: Vec<(&'static str, Vec<AssistantItem>)>,
    ) -> Arc<Script> {
        let steps = steps
            .into_iter()
            .map(|(model, content)| Step::new(response(content)).model(model).gated());
        Script::new(steps, &Default::default())
    }

    pub(in crate::agent) fn tracking(steps: Vec<(&'static str, AssistantItem)>) -> Arc<Script> {
        tracking_all(steps.into_iter().map(|(m, c)| (m, vec![c])).collect())
    }

    pub(in crate::agent) fn call(id: &str, name: &str, arguments: Value) -> AssistantItem {
        call_at(0, id, name, arguments)
    }

    pub(in crate::agent) fn call_at(
        position: u32,
        id: &str,
        name: &str,
        arguments: Value,
    ) -> AssistantItem {
        AssistantItem::tool_call(id, position, ToolCall::new(id, name, arguments).unwrap())
    }

    pub(in crate::agent) fn answer() -> AssistantItem {
        AssistantItem::text("answer", 0, "done".to_owned())
    }

    /// A session whose "root" and "child" profiles are answered by `tracking`.
    pub(in crate::agent) async fn start(
        tracking: &Arc<Script>,
    ) -> (tempfile::TempDir, Arc<SessionHandle>) {
        start_coalescing(tracking, Coalescing::NONE).await
    }

    pub(super) async fn start_coalescing(
        tracking: &Arc<Script>,
        window: Coalescing,
    ) -> (tempfile::TempDir, Arc<SessionHandle>) {
        let root = tempfile::tempdir().unwrap();
        let config = HarnessConfig {
            coalescing: window,
            ..delegating(root.path(), "wait-test", tracking.clone(), true)
        };
        let harness = Harness::new(config).await.unwrap();
        (root, Arc::new(open_session(&harness).await))
    }

    pub(super) async fn running_job(session: &SessionHandle, owner: &AgentId, tool: &str) -> JobId {
        let tool = tool.to_owned();
        let running =
            move |job: &JobEnvelope| job.spec.tool == tool && job.state == JobState::Running;
        job_found(session, owner, running).await
    }

    /// A wait sets its deadline before parking; advancing time any sooner
    /// would let it count from after the time let pass here.
    async fn parked_wait(session: &SessionHandle, owner: &AgentId, nth: usize) -> JobId {
        jobs_found(session, owner, [], move |state, jobs| {
            let mut waits = jobs.into_iter().filter(|job| job.spec.tool == "wait");
            let id = waits.nth(nth - 1)?.id;
            state.jobs.parked(id).then_some(id)
        })
        .await
    }

    pub(super) async fn time_out(
        session: &SessionHandle,
        owner: &AgentId,
        nth: usize,
        seconds: u64,
    ) {
        parked_wait(session, owner, nth).await;
        crate::tests::elapse(std::time::Duration::from_secs(seconds)).await;
    }

    /// The only non-root agent.
    pub(super) fn only_child(session: &SessionHandle) -> AgentId {
        let agents = session
            .runtime
            .agents(|agents| agents.within(&session.root));
        agents.into_iter().find(|id| *id != session.root).unwrap()
    }

    pub(in crate::agent) async fn complete_background(
        session: &SessionHandle,
        owner: &AgentId,
        value: &str,
    ) -> JobId {
        let jobs = &session.runtime.jobs;
        let spec = JobSpec {
            background: true,
            ..crate::tests::job_spec("wait-fixture")
        };
        let id = jobs.test_running(owner, spec).await.into_test_id();
        let outcome = JobOutcome::Completed(ToolOutput::new(json!({"value":value})).into());
        jobs.finish(id, outcome).await.unwrap();
        id
    }

    pub(super) fn events(request: &ModelRequest) -> Vec<Value> {
        job_entries(request, false)
    }

    pub(super) fn agent_messages(request: &ModelRequest) -> Vec<Value> {
        job_entries(request, true)
    }

    /// Job events across the request's envelopes, as their presented JSON.
    fn job_entries(request: &ModelRequest, messages: bool) -> Vec<Value> {
        let blocks = request.messages().flat_map(|message| match message {
            Sent::User(content) => content.as_slice(),
            _ => &[],
        });
        let entries = blocks.flat_map(|block| match block {
            SentPart::Runtime { text } => {
                (crate::tests::tag_body(&skyhook_display::session::JOB_EVENTS, text))
                    .map(|json| serde_json::from_str::<Vec<Value>>(json).unwrap())
                    .unwrap_or_default()
            }
            _ => Vec::new(),
        });
        entries
            .filter(|entry| (entry["kind"] == "message") == messages)
            .collect()
    }

    pub(super) async fn child_completed(session: &SessionHandle, job: JobId) {
        let snapshot = crate::agent::tests::until(session, job, |job| job.state.is_terminal());
        assert_eq!(snapshot.await.state, JobState::Completed);
    }
    /// A child's completion carries its final reply as the result.
    pub(super) fn assert_child_completion(event: &Value, job: JobId, answer: &str) {
        assert_eq!(event["id"], job.get());
        assert_eq!(event["state"], "completed");
        assert_eq!(event["result"]["reply"], answer, "{event}");
    }

    /// The view call `id` returned in `request`, and whether the call failed.
    pub(in crate::agent) fn call_view(
        request: &ModelRequest,
        id: &str,
    ) -> (bool, skyhook_display::provider::protocol::ToolJson) {
        let results = request.messages().flat_map(|message| match message {
            Sent::Tool(results) => results.as_slice(),
            _ => &[],
        });
        let results = results
            .filter(|result| result.call_id == id)
            .collect::<Vec<_>>();
        assert_eq!(results.len(), 1, "call {id} must have exactly one result");
        (results[0].is_error, results[0].result.clone())
    }

    /// The native result of wait call `id` in `request`, and whether the call failed.
    fn wait_result(request: &ModelRequest, id: &str) -> (bool, Value) {
        let (failed, view) = call_view(request, id);
        (failed, view["result"].clone())
    }

    pub(super) fn assert_reason(request: &ModelRequest, id: &str, reason: &str) {
        let (failed, result) = wait_result(request, id);
        assert!(!failed, "wait failed: {result}");
        assert_eq!(result["reason"], reason, "{result}");
    }

    /// Completions share one request and each carries its saved output.
    fn assert_notifications(notifications: &[Value], expected: &[(JobId, &str)]) {
        assert_eq!(notifications.len(), expected.len());
        for (id, value) in expected {
            let notification = notifications.iter().find(|event| event["id"] == id.get());
            let notification = serde_json::to_string(notification.unwrap()).unwrap();
            assert!(notification.contains(value));
        }
    }

    #[test]
    fn wait_deadlines_default_to_thirty_minutes_but_can_be_longer() {
        let now = tokio::time::Instant::now();
        let deadline = |args| {
            serde_json::from_value::<super::WaitArgs>(args)
                .unwrap()
                .deadline(now)
        };
        for (args, seconds) in [
            (json!({}), 1800),
            (json!({"timeout":null}), 1800),
            (json!({"timeout":7200}), 7200),
        ] {
            assert_eq!(
                deadline(args).unwrap() - now,
                std::time::Duration::from_secs(seconds)
            );
        }
        assert!(deadline(json!({"timeout":u64::MAX})).is_err());
    }

    #[tokio::test]
    async fn waits_ignore_their_own_jobs_and_input_withdrawn_before_they_park() {
        let tracking = tracking(vec![
            ("root", call("first", "wait", json!({"timeout":1}))),
            ("root", call("second", "wait", json!({"timeout":1}))),
            ("root", answer()),
        ]);
        let (_root, session) = start(&tracking).await;
        let turn = spawn_prompt(&session, "start");
        tracking.pass(0).await;
        time_out(&session, &session.root, 1, 1).await;
        assert_reason(&tracking.request(1).await, "first", "timeout");
        let rows = enqueue_prompts(&session, vec![queued("withdrawn-marker")])
            .await
            .unwrap();
        assert!(session.withdraw(rows[0]).await.is_some());
        tracking.release(1);
        time_out(&session, &session.root, 2, 1).await;
        let request = tracking.pass(2).await;
        assert!(!rendered(&request).contains("withdrawn-marker"));
        assert_reason(&request, "second", "timeout");
        assert!(events(&request).is_empty());
        assert_eq!(bounded(turn).await.unwrap().unwrap(), "done");
        session.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn clustered_background_completions_wake_and_inject_saved_output_once() {
        let tracking = tracking(vec![
            ("root", call("waiting", "wait", json!({}))),
            ("root", call("again", "wait", json!({"timeout":1}))),
            ("root", answer()),
        ]);
        let (_root, session) = start_coalescing(&tracking, Coalescing::OPEN).await;
        let root = &session.root;
        let turn = spawn_prompt(&session, "start");
        tracking.pass(0).await;
        running_job(&session, root, "wait").await;
        let first = complete_background(&session, root, "first-output").await;
        let second = complete_background(&session, root, "second-output").await;
        bounded(inbox::release(&session.runtime.store, root)).await;
        let request = tracking.pass(1).await;
        assert_reason(&request, "waiting", "event");
        let notifications = events(&request);
        assert_notifications(
            &notifications,
            &[(first, "first-output"), (second, "second-output")],
        );
        time_out(&session, root, 2, 1).await;
        let next = tracking.pass(2).await;
        assert_reason(&next, "again", "timeout");
        // retained history must not get another copy
        assert_eq!(events(&next), notifications);
        bounded(turn).await.unwrap().unwrap();
        session.shutdown().await.unwrap();
    }

    /// Input and a turn's own tool results go at once, with what is pending, while
    /// a delivery from elsewhere alone waits out its window: at a wait, after a tool
    /// batch, and at an answer, where a direct prompt begins its turn and queued input
    /// joins the one that answered.
    #[tokio::test]
    async fn input_and_tool_results_do_not_wait_out_a_burst_from_elsewhere() {
        let tracking = tracking(vec![
            ("root", call("waiting", "wait", json!({}))),
            ("root", call("update", "todo", json!({"items": []}))),
            ("root", answer()),
            ("root", answer()),
            ("root", answer()),
        ]);
        let (_root, session) = start_coalescing(&tracking, Coalescing::OPEN).await;
        let root = &session.root;
        let turn = spawn_prompt(&session, "start");
        tracking.pass(0).await;
        let wait = running_job(&session, root, "wait").await;
        let job = complete_background(&session, root, "burst-output").await;
        // A parked job alone is insufficient: its event decision could already
        // have resolved while the tool still finishes. Observe both the tool's
        // undecided event wait and its caller's foreground-result wait in the core.
        bounded(async {
            loop {
                let pending = session.runtime.store.read(|state| {
                    state.jobs.parked(wait) && state.waits_reading(&Key::Job(wait)) == 2
                });
                if pending {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await;
        assert!(!tracking.requested_from(1));
        bounded(enqueue_prompts(&session, vec![queued("input-marker")]))
            .await
            .unwrap();
        let request = tracking.pass(1).await;
        assert_reason(&request, "waiting", "event");
        assert_eq!(rendered(&request).matches("input-marker").count(), 1);
        assert_notifications(&events(&request), &[(job, "burst-output")]);
        assert!(!call_view(&tracking.request(2).await, "update").0);
        complete_background(&session, root, "late-output").await;
        let direct = {
            let session = session.clone();
            tokio::spawn(async move { session.prompt("direct-marker").await })
        };
        tracking.release(2);
        let request = tracking.request(3).await;
        assert!(rendered(&request).contains("direct-marker"));
        assert!(rendered(&request).contains("late-output"));
        complete_background(&session, root, "later-output").await;
        bounded(enqueue_prompts(&session, vec![queued("queued-marker")]))
            .await
            .unwrap();
        tracking.release(3);
        let request = tracking.pass(4).await;
        assert!(rendered(&request).contains("queued-marker"));
        assert!(rendered(&request).contains("later-output"));
        let open = |state: &CoreState| !state.agents.get(root).unwrap().window.settled();
        assert!(session.runtime.store.read(open));
        bounded(turn).await.unwrap().unwrap();
        bounded(direct).await.unwrap().unwrap();
        session.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn completion_before_wait_registration_is_not_lost() {
        let tracking = tracking(vec![
            ("root", call("waiting", "wait", json!({}))),
            ("root", answer()),
        ]);
        let (_root, session) = start(&tracking).await;
        let turn = spawn_prompt(&session, "start");
        tracking.request(0).await;
        let job = complete_background(&session, &session.root, "already-ready").await;
        tracking.release(0);
        let next = tracking.pass(1).await;
        assert_reason(&next, "waiting", "event");
        assert_notifications(&events(&next), &[(job, "already-ready")]);
        bounded(turn).await.unwrap().unwrap();
        session.shutdown().await.unwrap();
    }

    fn queued(text: &str) -> Queued {
        Queued {
            text: text.into(),
            ..Default::default()
        }
    }

    /// A foreground call inside a background script does not hold the agent, so a
    /// later `wait` resolves on an event while that call is still running.
    #[tokio::test]
    async fn waits_do_not_defer_to_work_inside_a_background_script() {
        let sleeper = json!({"source":"await tool.exec({command:['sleep','30']});", "bg":true});
        let tracking = tracking(vec![
            ("root", call("bg", "script", sleeper)),
            ("root", call("hold", "wait", json!({"timeout":null}))),
            ("root", answer()),
        ]);
        let (_root, session) = start(&tracking).await;
        let turn = spawn_prompt(&session, "start");
        tracking.pass(0).await;
        let exec = running_job(&session, &session.root, "exec").await;
        tracking.pass(1).await;
        running_job(&session, &session.root, "wait").await;
        bounded(enqueue_prompts(&session, vec![queued("bg-marker")]))
            .await
            .unwrap();
        let request = tracking.request(2).await;
        assert_reason(&request, "hold", "event");
        let state = session.runtime.jobs.snapshot(exec).await.unwrap().state;
        assert_eq!(state, JobState::Running);
        tracking.release(2);
        bounded(turn).await.unwrap().unwrap();
        session.shutdown().await.unwrap();
    }

    /// Two scripts and the model can see the same pending delivery. Within
    /// each script only one wait reports it, even when several decide together
    /// and one is abandoned after the core has already offered it the event.
    #[tokio::test]
    async fn a_script_reports_each_event_once_across_concurrent_waits() {
        use super::WakeReason::{Event, Timeout};
        use skyhook_display::job::JobRole;

        let (_root, session) = start(&tracking(vec![])).await;
        let _quiet = quiet_root(&session);
        let (runtime, root) = (&session.runtime, &session.root);
        let create = async |tool, role, parent| {
            let spec = JobSpec {
                role,
                parent,
                ..crate::tests::job_spec(tool)
            };
            runtime.jobs.test_create(root, spec).await
        };
        let script = create("script", JobRole::Script, None).await;
        let holder = create("script", JobRole::Script, None).await;
        let limit = std::time::Duration::from_secs(60);
        let deadline = tokio::time::Instant::now() + limit;
        let park = |caller| {
            let mut wait = Box::pin(runtime.event(root.clone(), caller, deadline));
            assert!(futures_util::FutureExt::now_or_never(&mut wait).is_none());
            wait
        };
        let mut abandoned = park(create("wait", JobRole::Wait, Some(script)).await);
        let first = park(create("wait", JobRole::Wait, Some(script)).await);
        let mut second = park(create("wait", JobRole::Wait, Some(script)).await);
        let model = park(create("wait", JobRole::Wait, None).await);
        let deliver = async |value: &str| {
            complete_background(&session, root, value).await;
            let agent = root.clone();
            found(&session, [Key::Agent(root.clone())], move |state| {
                state.agents.get(&agent)?.window.settled().then_some(())
            })
            .await;
        };
        deliver("first").await;
        // All waits still defer to the holder. Parking its own wait releases
        // them in one change, without the script having to end.
        assert!(futures_util::poll!(&mut abandoned).is_pending());
        let caller = create("wait", JobRole::Wait, Some(holder)).await;
        let held = runtime.event(root.clone(), caller, deadline);
        assert_eq!(bounded(held).await, Some(Event));
        assert_eq!(bounded(model).await, Some(Event));
        drop(abandoned);
        assert_eq!(bounded(first).await, Some(Event));
        // Behind both the abandoned offer and the next wait's receipt.
        bounded(runtime.store.live(|_| ())).await;
        assert!(futures_util::poll!(&mut second).is_pending());
        // Let the deadline pass with the event already ready. Only the wait
        // offered the event reports it, and the other times out.
        let again = park(create("wait", JobRole::Wait, Some(script)).await);
        deliver("second").await;
        crate::tests::elapse(limit).await;
        assert_eq!(bounded(second).await, Some(Event));
        assert_eq!(bounded(again).await, Some(Timeout));
        bounded(session.shutdown()).await.unwrap();
    }

    /// Waits must not defer to each other: both wake on the same queued input,
    /// which reaches the next request rather than being consumed by the wake, and
    /// leaves nothing for a later wait.
    #[tokio::test]
    async fn concurrent_waits_wake_on_queued_input_without_consuming_it() {
        let wait = |index, id: &str| call_at(index, id, "wait", json!({"timeout":null}));
        let tracking = tracking_all(vec![
            ("root", vec![wait(0, "first"), wait(1, "second")]),
            ("root", vec![call("again", "wait", json!({"timeout":1}))]),
            ("root", vec![answer()]),
        ]);
        let (_root, session) = start(&tracking).await;
        let turn = spawn_prompt(&session, "start");
        tracking.pass(0).await;
        jobs_found(&session, &session.root, [], |state, jobs| {
            let parked = jobs.iter().filter(|job| state.jobs.parked(job.id));
            (parked.count() == 2).then_some(())
        })
        .await;
        let prompt = queued("concurrent-wake-marker");
        bounded(enqueue_prompts(&session, vec![prompt]))
            .await
            .unwrap();
        let request = tracking.request(1).await;
        assert_reason(&request, "first", "event");
        assert_reason(&request, "second", "event");
        assert!(rendered(&request).contains("concurrent-wake-marker"));
        tracking.release(1);
        time_out(&session, &session.root, 3, 1).await;
        assert_reason(&tracking.pass(2).await, "again", "timeout");
        bounded(turn).await.unwrap().unwrap();
        session.shutdown().await.unwrap();
    }

    /// A command, such as a direct prompt, wakes a wait so the turn can end, though
    /// no request of that turn carries it; the request seen, it wakes no later wait,
    /// and it runs once the turn ends.
    #[tokio::test]
    async fn a_command_that_woke_a_wait_does_not_wake_the_next() {
        let tracking = tracking(vec![
            ("root", call("first", "wait", json!({"timeout": 1}))),
            ("root", call("second", "wait", json!({"timeout": 1}))),
            ("root", answer()),
            ("root", answer()),
        ]);
        let (_root, session) = start(&tracking).await;
        let turn = spawn_prompt(&session, "start");
        tracking.pass(0).await;
        parked_wait(&session, &session.root, 1).await;
        let direct = {
            let session = session.clone();
            tokio::spawn(async move { session.prompt("direct-marker").await })
        };
        let first = tracking.pass(1).await;
        assert_reason(&first, "first", "event");
        assert!(!rendered(&first).contains("direct-marker"));
        time_out(&session, &session.root, 2, 1).await;
        assert_reason(&tracking.pass(2).await, "second", "timeout");
        bounded(turn).await.unwrap().unwrap();
        assert!(rendered(&tracking.pass(3).await).contains("direct-marker"));
        bounded(direct).await.unwrap().unwrap();
        session.shutdown().await.unwrap();
    }

    /// Each input reaches one wait in the script and then the next model
    /// request once. An input racing a timeout belongs to that wait or the next.
    #[tokio::test]
    async fn queued_input_does_not_respin_a_script_wait() {
        let source = "const wait = async () => (await tool.wait({timeout:3})).result.reason; \
            return [await wait(), await wait(), await wait(), await wait()];";
        let tracking = tracking(vec![
            ("root", call("run", "script", json!({"source": source}))),
            ("root", answer()),
        ]);
        let (_root, session) = start(&tracking).await;
        let turn = spawn_prompt(&session, "start");
        tracking.pass(0).await;
        let root = &session.root;
        parked_wait(&session, root, 1).await;
        bounded(enqueue_prompts(&session, vec![queued("queued-marker")]))
            .await
            .unwrap();
        time_out(&session, root, 2, 3).await;

        // Submit the input to the core and expire the parked wait before
        // yielding to the script. Its cursor must move only on receipt.
        let third = parked_wait(&session, root, 3).await;
        let owner = root.clone();
        let input =
            queue::Input::prompt("racing-marker".into(), Vec::new(), Selection::default()).unwrap();
        let arrive = session
            .runtime
            .store
            .live(move |state| state.agents.queue(&owner, vec![input]));
        let expire = crate::tests::elapse(std::time::Duration::from_secs(3));
        let (rows, ()) = tokio::join!(biased; bounded(arrive), expire);
        assert_eq!(rows.len(), 1);
        let reported = terminal(&session, third).await.output.unwrap();
        let expected = if reported["reason"] == "event" {
            time_out(&session, root, 4, 3).await;
            json!(["event", "timeout", "event", "timeout"])
        } else {
            json!(["event", "timeout", "timeout", "event"])
        };
        let request = tracking.pass(1).await;
        let (failed, view) = call_view(&request, "run");
        assert!(!failed, "{view}");
        assert_eq!(view["result"]["value"], expected);
        let history = rendered(&request);
        for marker in ["queued-marker", "racing-marker"] {
            assert_eq!(history.matches(marker).count(), 1, "{history}");
        }
        bounded(turn).await.unwrap().unwrap();
        session.shutdown().await.unwrap();
    }

    #[test]
    fn a_delegated_read_defers_input_but_not_a_script_wait_deadline() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let source = r#"
                const wait = async () => (await tool.wait({timeout:5})).unwrap().reason;
                await wait();
                const read = Promise.resolve(tool.read({path:'.'}));
                await Promise.race([read, sleep(0)]);
                const reasons = [await wait(), await wait()];
                (await read).unwrap();
                return reasons;
            "#;
            let script = call("run", "script", json!({"source":source}));
            let served = served_root([response(vec![script]), response(vec![answer()])]).await;
            let session = open_session(&served.harness).await;
            let root = &session.root;
            let turn = spawn_prompt(&session, "start");
            parked_wait(&session, root, 1).await;
            // Hold the sole filesystem thread before letting the script issue its read.
            let (release, held) = tokio::sync::oneshot::channel::<()>();
            let blocker = tokio::task::spawn_blocking(move || held.blocking_recv());
            let limit = std::time::Duration::from_secs(5);
            crate::tests::elapse(limit).await;
            let waiting = parked_wait(&session, root, 2).await;
            bounded(enqueue_prompts(&session, vec![queued("queued-marker")]))
                .await
                .unwrap();
            crate::tests::elapse(limit).await;
            let output = terminal(&session, waiting).await.output.unwrap();
            assert_eq!(output["reason"], "timeout");
            parked_wait(&session, root, 3).await;
            release.send(()).unwrap();
            bounded(blocker).await.unwrap().unwrap();
            bounded(turn).await.unwrap().unwrap();
            let (_, view) = call_view(&served.requests.lock().unwrap()[1], "run");
            assert_eq!(view["result"]["value"], json!(["timeout", "event"]));
            shutdown_session(session).await;
        });
    }

    /// A script's wait times out rather than being woken by the script's own job.
    #[tokio::test]
    async fn script_waits_do_not_self_wake() {
        let (_root, session) = start(&tracking(vec![])).await;
        let source = "return (await tool.wait({timeout:1})).result.reason;";
        let timeout = time_out(&session, &session.root, 1, 1);
        let (output, ()) = tokio::join!(bounded(session.run_script(source)), timeout);
        assert_eq!(output.unwrap().value, json!({"value":"timeout"}));
        session.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn cancelling_an_indefinite_wait_unblocks_the_agent() {
        let tracking = tracking(vec![
            ("root", call("waiting", "wait", json!({}))),
            ("root", answer()),
        ]);
        let (_root, session) = start(&tracking).await;
        let turn = spawn_prompt(&session, "start");
        tracking.pass(0).await;
        let job = running_job(&session, &session.root, "wait").await;
        session.cancel_job(job).await.unwrap();
        let next = tracking.request(1).await;
        let text = rendered(&next);
        assert!(text.contains("cancel"), "{text}");
        let state = session.runtime.jobs.snapshot(job).await.unwrap().state;
        assert_eq!(state, JobState::Cancelled);
        tracking.release(1);
        bounded(turn).await.unwrap().unwrap();
        session.shutdown().await.unwrap();
    }

    /// Interrupting before `agent` runs tools races the guard.
    async fn running_tools(session: &SessionHandle, agent: &AgentId) {
        let tools = |state: &_| matches!(state, skyhook_display::session::AgentActivity::Tools);
        activity_is(session, agent, tools).await;
    }

    #[tokio::test]
    async fn interrupted_wait_reports_how_long_it_waited() {
        let tracking = tracking(vec![
            ("root", call("waiting", "wait", json!({}))),
            ("root", answer()),
        ]);
        let (_root, session) = start(&tracking).await;
        let turn = spawn_prompt(&session, "start");
        tracking.pass(0).await;
        // Nothing can end this wait: the seconds let pass are only waited.
        time_out(&session, &session.root, 1, 2).await;
        running_tools(&session, &session.root).await;
        assert_eq!(bounded(session.interrupt()).await, 1);
        assert!(bounded(turn).await.unwrap().is_err());
        let resumed = tokio::spawn({
            let session = session.clone();
            async move { continue_turn(&session).await }
        });
        let (failed, result) = wait_result(&tracking.request(1).await, "waiting");
        assert!(failed);
        assert_eq!(result["reason"], "cancelled", "{result}");
        assert!(result["waited_s"].as_u64() >= Some(2), "{result}");
        tracking.release(1);
        assert_eq!(bounded(resumed).await.unwrap().unwrap(), "done");
        session.shutdown().await.unwrap();
    }

    /// A model-delegated child is retained while the script blocking the same turn
    /// is cancelled with the wait it blocks on. (A child the script launched would
    /// die with it.)
    #[tokio::test]
    async fn interrupt_cancels_blocking_tools_and_retains_delegated_children() {
        let delegate = json!({"prompt":"work", "model":"wait-test/child", "name":"kid"});
        let blocked = json!({"source":"await tool.wait({timeout:30});"});
        let tracking = tracking_all(vec![
            (
                "root",
                vec![
                    call("kid", "agent", delegate),
                    AssistantItem::tool_call(
                        "blocked",
                        1,
                        ToolCall::new("blocked", "script", blocked).unwrap(),
                    ),
                ],
            ),
            ("child", vec![call("child-hold", "wait", json!({}))]),
            ("root", vec![answer()]),
        ]);
        let (_root, session) = start(&tracking).await;
        let parent = spawn_prompt(&session, "start");
        tracking.pass(0).await;
        let script = running_job(&session, &session.root, "script").await;
        let waiting = running_job(&session, &session.root, "wait").await;
        let delegated = running_job(&session, &session.root, "agent").await;
        tracking.request(1).await;
        let child = only_child(&session);
        tracking.release(1);
        running_job(&session, &child, "wait").await;
        running_tools(&session, &session.root).await;
        assert_eq!(bounded(session.interrupt()).await, 2);
        // Both outcomes are journaled asynchronously; settle before comparing.
        for job in [script, waiting] {
            until(&session, job, |job| job.state == JobState::Cancelled).await;
        }
        until(&session, delegated, |job| {
            job.state == JobState::Interrupted
        })
        .await;
        assert_eq!(turn(&session, &session.root), Turn::Held);
        assert!(!tracking.requested_from(2));

        // Cancelling the child ends the held turn without asking the model again.
        tracking.release(2);
        session.cancel_job(delegated).await.unwrap();
        std::assert_matches!(
            bounded(parent).await.unwrap(),
            Err(HarnessError::Interrupted)
        );
        assert!(!tracking.requested_from(2));

        assert_eq!(bounded(continue_turn(&session)).await.unwrap(), "done");
        let request = tracking.request(2).await;
        for id in ["kid", "blocked"] {
            let (failed, view) = call_view(&request, id);
            assert!(failed, "{view}");
            assert_eq!(view["state"], "cancelled", "{view}");
        }
        session.shutdown().await.unwrap();
    }

    /// Deliveries wait out their window for an idle agent, and for a turn that
    /// answered while they arrived: it goes on for them only once the window releases.
    #[tokio::test]
    async fn idle_agent_batches_background_notifications_without_a_wait_call() {
        let tracking = tracking(vec![("root", answer()); 4]);
        let (_root, session) = start_coalescing(&tracking, Coalescing::OPEN).await;
        let root = &session.root;
        let initial = spawn_prompt(&session, "start");
        tracking.pass(0).await;
        bounded(initial).await.unwrap().unwrap();

        let first = complete_background(&session, root, "idle-first-output").await;
        let second = complete_background(&session, root, "idle-second-output").await;
        // Taken in the change that makes it pending, a delivery would have begun a turn.
        assert_eq!(crate::agent::tests::turn(&session, root), Turn::Idle);
        bounded(inbox::release(&session.runtime.store, root)).await;
        let next = tracking.request(1).await;
        let notifications = events(&next);
        let expected = [(first, "idle-first-output"), (second, "idle-second-output")];
        assert_notifications(&notifications, &expected);

        let barrier = spawn_prompt(&session, "idle-batch-barrier");
        tracking.release(1);
        let final_request = tracking.request(2).await;
        let messages = rendered(&final_request);
        assert!(messages.contains("idle-batch-barrier"));
        // completed output must not be injected twice
        assert_eq!(events(&final_request), notifications);

        let late = complete_background(&session, root, "late-output").await;
        let pending = || crate::agent::tests::pending(&session, root);
        let reading = || {
            let reading = |state: &CoreState| state.waits_reading(&Key::Agent(root.clone()));
            session.runtime.store.read(reading)
        };
        let until = async |done: &dyn Fn() -> bool| {
            bounded(async {
                while !done() {
                    tokio::task::yield_now().await;
                }
            })
            .await;
        };
        // The window task reads the agent while it holds the burst open.
        until(&|| reading() == 1).await;
        tracking.release(2);
        // Waiting out the window, the answered turn reads its agent too; gone on at
        // once, it would take the delivery.
        until(&|| reading() > 1 || !pending()).await;
        assert!(pending());
        bounded(inbox::release(&session.runtime.store, root)).await;
        let late_request = tracking.pass(3).await;
        let late = [(late, "late-output")];
        assert_notifications(&events(&late_request)[notifications.len()..], &late);
        bounded(barrier).await.unwrap().unwrap();
        session.shutdown().await.unwrap();
    }

    /// Previously delivered work and the script's background children leave no
    /// event behind. Every child is held at its provider so none can report yet.
    #[tokio::test]
    async fn delivered_input_and_script_background_children_do_not_wake_wait() {
        let source = "const ids = []; for (let i = 0; i < 8; i++) { \
            const child = await tool.agent({bg:true, name:'child-'+i, \
            model:'wait-test/child', prompt:'work'}); ids.push(child.id); } return ids;";
        let mut steps = vec![("root", call("launch", "script", json!({"source":source})))];
        steps.extend((0..8).map(|_| ("child", answer())));
        steps.extend([
            ("root", call("waiting", "wait", json!({"timeout":1}))),
            ("root", answer()),
        ]);
        let tracking = tracking(steps);
        let (_root, session) = start(&tracking).await;
        let turn = spawn_prompt(&session, "start");
        tracking.request(0).await;
        complete_background(&session, &session.root, "delivered-background-marker").await;
        enqueue_prompts(&session, vec![queued("delivered-input-marker")])
            .await
            .unwrap();
        tracking.release(0);
        for child in 1..=8 {
            tracking.request(child).await;
        }
        let delivered = tracking.pass(9).await;
        assert_eq!(events(&delivered).len(), 1);
        assert_eq!(
            rendered(&delivered)
                .matches("delivered-input-marker")
                .count(),
            1
        );
        let (failed, launched) = call_view(&delivered, "launch");
        assert!(!failed, "{launched}");
        assert_eq!(launched["result"]["value"].as_array().unwrap().len(), 8);
        time_out(&session, &session.root, 1, 1).await;
        let next = tracking.pass(10).await;
        assert_reason(&next, "waiting", "timeout");
        assert_eq!(events(&next), events(&delivered));
        assert!(agent_messages(&next).is_empty());
        assert_eq!(rendered(&next).matches("delivered-input-marker").count(), 1);
        bounded(turn).await.unwrap().unwrap();
        session.shutdown().await.unwrap();
    }

    /// A sibling ending wakes a model wait, with a job or without. It is
    /// the call of this response, even if a live job shares its call id.
    #[tokio::test]
    async fn a_wait_beside_an_ended_sibling_resolves_as_an_event() {
        let beside = |sibling, id: &str| vec![sibling, call_at(1, id, "wait", json!({}))];
        let update = |id: &str| call(id, "todo", json!({"items":[]}));
        let launch = json!({"prompt":"work", "model":"wait-test/child", "bg":true});
        let unknown = call("unknown", "no_such_tool", json!({}));
        let tracking = tracking_all(vec![
            ("root", beside(update("update"), "ran")),
            ("root", beside(unknown, "refused")),
            ("root", vec![call("dup", "agent", launch)]),
            ("child", vec![answer()]),
            ("root", beside(update("dup"), "reused")),
            ("root", vec![answer()]),
        ]);
        let (_root, session) = start(&tracking).await;
        let turn = spawn_prompt(&session, "start");
        tracking.pass(0).await;
        assert_reason(&tracking.pass(1).await, "ran", "event");
        assert_reason(&tracking.pass(2).await, "refused", "event");
        tracking.request(3).await;
        tracking.pass(4).await;
        assert_reason(&tracking.pass(5).await, "reused", "event");
        tracking.release(3);
        drop(turn);
        session.shutdown().await.unwrap();
    }
}
