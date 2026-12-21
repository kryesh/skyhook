//! Batches questions and presents them to the host handler or to the agent job a
//! child's parent answers through. Batch membership is core state, never journaled:
//! an ask read back from the journal asks nothing.

use futures_util::{StreamExt, stream::FuturesUnordered};
use std::{
    collections::{HashMap, hash_map::Entry},
    sync::Arc,
};
use tokio::sync::oneshot;

use crate::{
    agent::QuestionHandler,
    job::{AskPhase, Asked, JobError, JobManager},
    session::{CoreState, Key, Wait},
    tool::ToolError,
};
use skyhook_base::failure::{Effects, Operation, Subject};
use skyhook_base::job::JobId;
use skyhook_display::agent::{Question, QuestionHeader, QuestionReply};
use skyhook_display::identity::AgentId;

pub(super) struct QuestionCoordinator {
    jobs: JobManager,
    handler: Option<Arc<dyn QuestionHandler>>,
}

/// The asks one issuer made together: a model response's calls, or a script's.
type BatchKey = (AgentId, Option<JobId>);

/// Each issuer's asks waiting to be presented together.
#[derive(Default)]
pub(super) struct Batches(HashMap<BatchKey, Vec<PendingAsk>>);

struct PendingAsk {
    context: crate::tool::ToolContext,
    question: Question,
    result: oneshot::Sender<Result<serde_json::Value, (Operation, ToolError)>>,
}

impl QuestionCoordinator {
    pub(super) fn new(jobs: JobManager, handler: Option<Arc<dyn QuestionHandler>>) -> Self {
        Self { jobs, handler }
    }

    pub(super) async fn coordinate_question(
        self: &Arc<Self>,
        context: crate::tool::ToolContext,
        question: Question,
    ) -> Result<serde_json::Value, crate::tool::ToolError> {
        let subject = Subject::Label(format!("question {:?}", question.header.as_str()));
        // Enforced before batching or waiting on a job input channel.
        if context.agent().parent().is_none()
            && !context
                .capabilities()
                .contains(&skyhook_display::tool::policy::Capability::Interactive)
        {
            return Err(crate::tool::ToolError::denied(
                "root questions require the interactive capability",
            )
            .operation(Operation::Authorize, subject)
            .effects(Effects::NotStarted));
        }
        let (result, received) = oneshot::channel();
        let key = (context.agent().clone(), context.job_subject().parent);
        if let Some(parent) = key.1 {
            self.jobs.issued(parent).await;
        }
        let ask = PendingAsk {
            context,
            question,
            result,
        };
        let coordinator = self.clone();
        let join = move |state: &mut CoreState| coordinator.join(state, key, ask);
        self.jobs.store().live(join).await;
        received
            .await
            .unwrap_or_else(|_| {
                Err((
                    Operation::Receive,
                    ToolError::failed("question batch stopped"),
                ))
            })
            .map_err(|(operation, error)| error.operation(operation, subject))
    }

    /// Join `ask` to its issuer's open batch, or open one that waits for the issuer's
    /// other live asks yet to join one: a response's calls are all created before any
    /// runs, and a script's issued calls are published before its asks join.
    fn join(self: Arc<Self>, state: &mut CoreState, key: BatchKey, ask: PendingAsk) {
        // A closed session presents nothing: the ask sees its batch stopped.
        if !state.decides() {
            return;
        }
        (state.jobs).advance_ask(ask.context.job(), AskPhase::Batched);
        match state.agents.batches_mut().0.entry(key.clone()) {
            Entry::Occupied(mut batch) => return batch.get_mut().push(ask),
            Entry::Vacant(batch) => batch.insert(vec![ask]),
        };
        let awaited: Vec<_> = state.jobs.unbatched(&key.0, key.1).collect();
        let keys: Vec<_> = awaited.iter().map(|ask| Key::Job(*ask)).collect();
        let ready = move |state: &CoreState| {
            (!awaited.iter().any(|ask| state.jobs.holds_batch(*ask))).then_some(())
        };
        state.stand(Wait::standing(keys, ready, move |state, ()| {
            self.present(state, key)
        }));
    }

    /// Present the open batch at `key`, which no live ask holds back.
    fn present(self: Arc<Self>, state: &mut CoreState, key: BatchKey) {
        let batch = state.agents.batches_mut().0.remove(&key);
        let mut batch = batch.expect("a ready batch is open");
        // An ask dropped after joining has no one left to answer. The rest are
        // presented in the order they were called, whichever ran first.
        batch.retain(|ask| !ask.result.is_closed());
        batch.sort_by_key(|ask| ask.context.job());
        if batch.is_empty() {
            return;
        }
        state.defer(move || {
            let supervisor = self.jobs.supervisor().clone();
            supervisor.spawn(async move { self.present_question_batch(key.0, batch).await });
        });
    }

    async fn present_question_batch(&self, agent: AgentId, batch: Vec<PendingAsk>) {
        let mut asked = Vec::with_capacity(batch.len());
        let mut pending = Vec::with_capacity(batch.len());
        let mut mailboxes = FuturesUnordered::new();
        for PendingAsk {
            context,
            question,
            result,
        } in batch
        {
            let index = pending.len();
            pending.push(Some((question.header.clone(), result)));
            asked.push(Asked {
                ask: context.job(),
                question,
            });
            mailboxes.push(async move { (index, context.receive().await) });
        }
        let handler = self.handler.as_ref().filter(|_| agent.parent().is_none());
        let child = handler.is_none().then_some(&agent);
        let host = match self.jobs.register_questions(child, asked).await {
            Ok(host) => handler.zip(host),
            Err(error) => {
                for (_, send) in pending.into_iter().flatten() {
                    let mut failure = ToolError::from(&error);
                    if handler.is_some() && matches!(error, JobError::DuplicateQuestion(_)) {
                        failure = failure.effects(Effects::NotStarted);
                    }
                    let _ = send.send(Err((Operation::Prepare, failure)));
                }
                return;
            }
        };
        // A mailbox can answer an ask before the host replies. Drop the
        // host prompt once none of its asks still needs an answer.
        let receive = async {
            while let Some((index, result)) = mailboxes.next().await {
                let (_, send) = pending[index].take().expect("one mailbox per ask");
                let _ = send.send(result.map_err(|error| (Operation::Receive, error)));
            }
        };
        let Some((handler, host)) = host else {
            return receive.await;
        };
        let mut reply = tokio::select! {
            () = receive => return,
            reply = handler.ask(agent, host.questions, host.background) => reply,
        };
        for (header, send) in pending.into_iter().flatten() {
            let result = match &mut reply {
                Ok(reply) => host_answer(reply, &header),
                Err(error) => Err(error.to_string()),
            };
            let _ =
                send.send(result.map_err(|error| (Operation::Receive, ToolError::failed(error))));
        }
    }
}

/// The value an ask returns for its part of a host reply.
fn host_answer(
    reply: &mut QuestionReply,
    header: &QuestionHeader,
) -> Result<serde_json::Value, String> {
    let answer = reply
        .remove(header)
        .ok_or_else(|| format!("answer is missing question `{header}`"))?;
    Ok(serde_json::to_value(answer).expect("answers serialize as JSON"))
}

#[cfg(test)]
mod tests {
    use super::host_answer;
    use crate::agent::tests::*;
    use crate::tool::ToolContext;
    use crate::tool::catalog::InvocationKind;
    use serde_json::json;
    use skyhook_display::job::{JobSpec, JobState};
    use std::assert_matches;

    type Batches = Arc<StdMutex<Vec<Vec<Question>>>>;
    type Backgrounds = Arc<StdMutex<Vec<bool>>>;

    #[test]
    fn split_answers_keeps_each_answers_wire_shape_and_reports_missing_ids() {
        use skyhook_display::agent::QuestionAnswer;
        let commented = QuestionAnswer::Commented {
            answer: "Use the default".into(),
            comment: "  Keep the existing settings.\n".into(),
        };
        let reply = [
            ("choice", QuestionAnswer::Text("Continue".into())),
            ("commented", commented),
        ];
        let mut reply = reply
            .map(|(header, answer)| (header.parse().unwrap(), answer))
            .into();
        let headers = ["choice", "commented", "missing"].map(|header| header.parse().unwrap());
        let found = headers.map(|header| host_answer(&mut reply, &header));
        let suggestion =
            json!({"answer": "Use the default", "comment": "  Keep the existing settings.\n"});
        assert_eq!(found[..2], [Ok(json!("Continue")), Ok(suggestion)]);
        assert!(found[2].as_ref().unwrap_err().contains("missing"));
    }

    fn question(header: &str) -> Question {
        crate::tests::question(header)
    }

    fn ask(header: &str, index: u32) -> AssistantItem {
        tool_call(
            index,
            header,
            "ask",
            json!({"header": header, "prompt": "Question?"}),
        )
    }

    fn ask_spec() -> JobSpec {
        JobSpec {
            accepts_input: true,
            role: skyhook_display::job::JobRole::Question,
            ..crate::tests::job_spec("ask")
        }
    }

    /// A running ask job of the root agent and the context its handler receives.
    async fn ask_context(
        session: &SessionHandle,
        workspace: &Path,
        spec: JobSpec,
    ) -> (ToolContext, crate::job::tests::JobWorker) {
        let jobs = &session.runtime.jobs;
        let parent = spec.parent;
        let lease = jobs.test_running(&session.root, spec).await;
        let here = skyhook_tools::target::ExecutionLocation::root(crate::tests::text(workspace));
        let subject = crate::tool::authorization::AuthorizationSubject {
            agent: session.root.clone(),
            job: lease.id(),
            parent,
            capabilities: session.runtime.capabilities.clone(),
            cancellation: lease.cancellation_token(),
        };
        let (input, worker) = lease.split();
        let context = ToolContext::new(subject, here.clone(), here, input, jobs.clone());
        (context, worker)
    }

    async fn hanging_session(root: &tempfile::TempDir) -> SessionHandle {
        let sessions = root.path().join("sessions");
        let harness = test_harness(root.path(), &sessions, Arc::new(HangingProvider)).await;
        open_session(&harness).await
    }

    async fn mode_session(
        root: &Path,
        provider: Arc<dyn Provider>,
        answer: &str,
        cancel: bool,
    ) -> (SessionHandle, Batches, Backgrounds) {
        let (batches, backgrounds) = (Batches::default(), Backgrounds::default());
        let handler = RecordingQuestions {
            batches: batches.clone(),
            backgrounds: backgrounds.clone(),
            answer: answer.into(),
            cancel,
        };
        let harness = Harness::new(HarnessConfig {
            questions: Some(Arc::new(handler)),
            ..test_config(root, &root.join("sessions"), provider, false)
        });
        let harness = harness.await.unwrap();
        (open_session(&harness).await, batches, backgrounds)
    }

    #[tokio::test]
    async fn concurrent_root_questions_are_merged_and_answers_are_split() {
        let root = tempfile::tempdir().unwrap();
        let requests = Requests::default();
        let asks = response(vec![ask("first", 0), ask("second", 1)]);
        let provider = scripted_provider(&requests, [asks, answer("done")]);
        let (session, batches, backgrounds) =
            mode_session(root.path(), provider, "yes", false).await;
        assert_eq!(bounded(session.prompt("ask twice")).await.unwrap(), "done");
        {
            let batches = batches.lock().unwrap();
            assert_eq!(batches.len(), 1);
            // Concurrent asks are presented in the order they were called.
            let ids = batches[0]
                .iter()
                .map(|q| q.header.as_str())
                .collect::<Vec<_>>();
            assert_eq!(ids, ["first", "second"]);
            let requests = requests.lock().unwrap();
            let skyhook_display::provider::protocol::Message::Tool(results) =
                requests[1].messages().last().unwrap()
            else {
                panic!("missing tool results")
            };
            assert_eq!(results[0].result["result"], "yes");
            assert_eq!(results[1].result["result"], "yes");
        }
        assert_eq!(*backgrounds.lock().unwrap(), [false]);

        // A mixed batch, or a foreground batch inside a background script, is
        // irrevocable on dismissal; neither nesting nor launch mode alone is.
        let asks = async |session: &SessionHandle, script_background, ask_background| {
            let source = format!(
                "async function ask(id, bg) {{ try {{ const answer = await tool.ask({{header:id,prompt:'Question?',bg}}); return bg ? {{job:answer.id}} : {{answer:answer.unwrap()}}; }} catch (error) {{ return {{error:String(error)}}; }} }} return await Promise.all([ask('first',false), ask('second',{ask_background})]);"
            );
            let arguments = json!({"source": source, "bg": script_background});
            let script = (session.runtime.executor()).run_model(&session.root, "script", arguments);
            let script = bounded(script).await.unwrap();
            let output = terminal(session, script.job).await.output.unwrap();
            for ask in output["value"].as_array().unwrap() {
                if let Some(job) = ask.get("job") {
                    let job = serde_json::from_value(job.clone()).unwrap();
                    let result = terminal(session, job).await;
                    assert_eq!(result.state, JobState::Failed);
                    assert!(
                        result
                            .rendered_error(&CapabilitySet::default())
                            .unwrap()
                            .contains("question cancelled")
                    );
                } else if script_background || ask_background {
                    let error = ask["error"].as_str().unwrap();
                    assert!(error.contains("question cancelled"));
                } else {
                    assert_eq!(ask["answer"], json!("yes"));
                }
            }
        };
        asks(&session, false, false).await;
        assert_eq!(*backgrounds.lock().unwrap(), [false, false]);
        shutdown_session(session).await;
        let provider = Arc::new(HangingProvider);
        let (session, _, backgrounds) = mode_session(root.path(), provider, "yes", true).await;
        for (script_background, ask_background) in [(false, true), (true, false), (true, true)] {
            asks(&session, script_background, ask_background).await;
        }
        assert_eq!(*backgrounds.lock().unwrap(), [true; 3]);
        shutdown_session(session).await;
    }

    /// A sibling ask holds its batch open until it joins or, like one rejected
    /// before it runs, ends. A later ask from another issuer does not close it, and
    /// one dropped after joining leaves no question behind. Asks a batch presented
    /// hold no later batch back.
    #[tokio::test]
    async fn sibling_asks_hold_the_batch_until_they_join_or_end() {
        let root = tempfile::tempdir().unwrap();
        let provider = Arc::new(HangingProvider);
        let (session, batches, _) = mode_session(root.path(), provider, "yes", false).await;
        let (context, worker) = ask_context(&session, root.path(), ask_spec()).await;
        let sibling = session
            .runtime
            .jobs
            .test_running(&session.root, ask_spec())
            .await;
        let questions = &session.runtime.questions;
        let script = (session.runtime.jobs)
            .test_running(&session.root, crate::tests::job_spec("script"))
            .await;
        let scripted = JobSpec {
            parent: Some(script.id()),
            ..ask_spec()
        };
        let (scripted, scripted_worker) = ask_context(&session, root.path(), scripted).await;
        let scripted = questions.coordinate_question(scripted, question("scripted"));
        assert_eq!(bounded(scripted).await.unwrap(), json!("yes"));
        let store = &session.runtime.store;
        let joined = |ask: JobId| !store.read(move |state| state.jobs.holds_batch(ask));
        let first = context.job();
        let mut asked = Box::pin(questions.coordinate_question(context, question("first")));
        pending_until(&mut asked, async || joined(first)).await;
        let (dropped, dropped_worker) = ask_context(&session, root.path(), ask_spec()).await;
        let second = dropped.job();
        let mut dropped = Box::pin(questions.coordinate_question(dropped, question("dropped")));
        pending_until(&mut dropped, async || joined(second)).await;
        drop(dropped);
        // Its worker stops on the cancellation, as a cooperative one does.
        session.runtime.jobs.cancel(sibling.id()).await.unwrap();
        drop(sibling);
        assert_eq!(bounded(asked).await.unwrap(), json!("yes"));
        let (later, later_worker) = ask_context(&session, root.path(), ask_spec()).await;
        let later = questions.coordinate_question(later, question("later"));
        assert_eq!(bounded(later).await.unwrap(), json!("yes"));
        let presented = batches.lock().unwrap().clone();
        let ids: Vec<Vec<&str>> = (presented.iter())
            .map(|batch| {
                batch
                    .iter()
                    .map(|question| question.header.as_str())
                    .collect()
            })
            .collect();
        assert_eq!(ids, [["scripted"], ["first"], ["later"]]);
        drop((worker, dropped_worker, later_worker));
        drop((scripted_worker, script));
        shutdown_session(session).await;
    }

    /// Closing ends a batch still waiting for a sibling, and an ask after it joins
    /// none, so no pending ask keeps the closed session's store.
    #[tokio::test]
    async fn closing_ends_pending_batches_and_late_asks() {
        let root = tempfile::tempdir().unwrap();
        let provider = Arc::new(HangingProvider);
        let (session, batches, _) = mode_session(root.path(), provider, "yes", false).await;
        let (context, worker) = ask_context(&session, root.path(), ask_spec()).await;
        let sibling = session
            .runtime
            .jobs
            .test_running(&session.root, ask_spec())
            .await;
        let (late, late_worker) = ask_context(&session, root.path(), ask_spec()).await;
        let questions = session.runtime.questions.clone();
        let first = context.job();
        let mut asked = Box::pin(questions.coordinate_question(context, question("first")));
        let store = &session.runtime.store;
        let joined = async || !store.read(move |state| state.jobs.holds_batch(first));
        pending_until(&mut asked, joined).await;
        session.close().await.unwrap();
        let stopped = |error: crate::tool::ToolError| error.to_string().contains("stopped");
        assert!(stopped(bounded(asked).await.unwrap_err()));
        let late = questions.coordinate_question(late, question("late"));
        assert!(stopped(bounded(late).await.unwrap_err()));
        assert!(batches.lock().unwrap().is_empty());
        let kept = crate::session::tests::kept(&session.runtime.store);
        drop((session, questions, worker, sibling, late_worker));
        bounded(async {
            while kept() {
                tokio::task::yield_now().await;
            }
        })
        .await;
    }

    /// A background child's asks from separate calls merge into its owner's
    /// questions; a repeated header fails without changing them.
    #[tokio::test]
    async fn background_child_asks_merge_across_turns() {
        let root = tempfile::tempdir().unwrap();
        let session = hanging_session(&root).await;
        let owner = owner(&session, false).await;
        start_child(&session, 1, Some(owner)).await;
        let (executor, jobs) = (session.runtime.executor(), &session.runtime.jobs);
        let asked = move |state: &CoreState| crate::job::tests::asked(state, owner);
        let waiting_with = async |count: usize| {
            let asked = move |state: &CoreState| asked(state).filter(|ids| ids.len() == count);
            found(&session, [Key::Job(owner)], asked).await
        };
        for (index, id) in ["first", "second", "second"].into_iter().enumerate() {
            let arguments = json!({"header":id, "prompt":"Question?", "bg":true});
            let child = session.root.child(1);
            let result =
                executor.execute_as(InvocationKind::Model, child, "ask", arguments, Some(owner));
            let result = result.await.unwrap();
            assert!(result.background);
            if index == 2 {
                assert_eq!(terminal(&session, result.job).await.state, JobState::Failed);
                assert_eq!(
                    session.runtime.store.read(asked).unwrap(),
                    ["first", "second"]
                );
                continue;
            }
            waiting_with(index + 1).await;
        }
        jobs.cancel(owner).await.unwrap();
        shutdown_session(session).await;
    }

    #[tokio::test]
    async fn noninteractive_children_receive_parent_answers_directly_and_through_scripts() {
        for scripted in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let requests = Requests::default();
            let call = if scripted {
                let source =
                    "return (await tool.ask({header:'child', prompt:'parent question'})).result;";
                tool_call(0, "question", "script", json!({ "source": source }))
            } else {
                ask("child", 0)
            };
            let provider = scripted_provider(&requests, [response(vec![call]), answer("done")]);
            let harness = Harness::new(HarnessConfig {
                max_child_depth: 1,
                questions: None,
                ..test_config(root.path(), &root.path().join("sessions"), provider, false)
            });
            let harness = harness.await.unwrap();
            let session = open_session(&harness).await;
            // The idle root is told about its background child's question and would
            // spend a scripted response on it; this test answers through scripts.
            let root_inbox = quiet_root(&session);
            let launch =
                "return await tool.agent({prompt:'ask parent', name:'worker', depth:0, bg:true});";
            let launched = bounded(session.run_script(launch)).await.unwrap();
            let owner = serde_json::from_value(launched.value["value"]["id"].clone()).unwrap();
            let asked = move |state: &CoreState| crate::job::tests::asked(state, owner);
            let asked = found(&session, [Key::Job(owner)], asked).await;
            assert_eq!(asked, ["child"]);
            let send = "return await tool.control({job:'worker', send:'parent-answer'});";
            bounded(session.run_script(send)).await.unwrap();
            let output = terminal(&session, owner).await.output;
            assert_eq!(output, Some(json!({"reply": "done"})));
            {
                let requests = requests.lock().unwrap();
                let offers_ask = |r: &ModelRequest| r.tools.iter().any(|tool| tool.name == "ask");
                assert!(requests.iter().all(|r| offers_ask(r)));
                let messages = rendered(&requests[1]);
                assert!(messages.contains("parent-answer"));
            }
            drop(root_inbox);
            shutdown_session(session).await;
        }
    }

    /// A child that asks in the background and waits is answered only by a reply
    /// that fits its questions: a parent's misfit fails its own `control` call
    /// and changes nothing, before an interrupt and after the continue that asks
    /// its questions again. The fitting reply wakes the child's wait and reaches
    /// it once, as its asks' results.
    #[tokio::test]
    async fn a_waiting_child_takes_only_answers_that_fit_its_questions() {
        use crate::agent::wait::tests::call_view;
        for interrupted in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let in_background = |index, header: &str| {
                let arguments = json!({"header": header, "prompt": "Question?", "bg": true});
                tool_call(index, header, "ask", arguments)
            };
            let wait = |id: &str| tool_call(2, id, "wait", json!({"timeout": 300}));
            let asks = vec![
                in_background(0, "first"),
                in_background(1, "second"),
                wait("w"),
            ];
            let child = |events| Step::new(events).model("child");
            let mut steps = vec![child(response(asks))];
            if interrupted {
                steps.push(child(response(vec![wait("w2")])));
            }
            let done = steps.len();
            steps.push(child(answer("child done")));
            let launch = json!({"prompt": "ask", "model": "q/child", "bg": true});
            let launch = response(vec![tool_call(0, "kid", "agent", launch)]);
            steps.push(Step::new(launch).model("root"));
            steps.extend((0..8).map(|_| Step::new(answer("root done")).model("root")));
            let script = Script::new(steps, &Requests::default());
            // Each ask job ends on its own once the reply reaches it; the window
            // releases once both have, so the child's wait takes them together.
            let harness = Harness::new(HarnessConfig {
                coalescing: inbox::Coalescing::OPEN,
                questions: None,
                ..delegating(root.path(), "q", script.clone(), false)
            });
            let session = open_session(&harness.await.unwrap()).await;
            let prompted = spawn_prompt(&session, "delegate");
            let job = job_found(&session, &session.root, |job| job.spec.tool == "agent").await;
            let child = session.root.child(1);
            // The child's wait running now: an interrupt cancels the one before.
            let waits = async || {
                let running = |job: &skyhook_display::job::JobEnvelope| {
                    job.spec.tool == "wait" && job.state == JobState::Running
                };
                job_found(&session, &child, running).await
            };
            let asking = async || {
                let both = move |state: &CoreState| {
                    let asked = crate::job::tests::asked(state, job)?;
                    let waiting = crate::job::tests::job_snapshot(state, job)?.state;
                    (asked == ["first", "second"] && waiting == JobState::WaitingInput)
                        .then_some(())
                };
                found(&session, [Key::Job(job)], both).await;
            };
            let control = async |send: serde_json::Value| {
                let script = format!("return await tool.control({{job:{job}, send:{send}}});");
                let sent = bounded(session.run_script(script)).await.unwrap();
                sent.value["value"]["error"].as_str().map(str::to_owned)
            };
            let misfits = [
                (json!("plain"), "keyed by question header"),
                (json!({"other": 1}), "no pending question headers"),
                (
                    json!({"first": ["listed"]}),
                    "the answer to `first` must be",
                ),
            ];
            asking().await;
            let mut waiting = waits().await;
            for (misfit, refusal) in misfits.clone() {
                let refused = control(misfit).await.expect("a misfit fails the call");
                assert!(refused.contains(refusal), "{refused}");
            }
            asking().await;
            if interrupted {
                session.interrupt().await;
                session.runtime.settle_interrupts().await;
                let continued = bounded(continue_turn_with(&session, Selection::default())).await;
                assert_eq!(continued.unwrap().children_resumed, 1);
                asking().await;
                waiting = waits().await;
                let (misfit, refusal) = misfits[0].clone();
                let refused = control(misfit).await.expect("a misfit fails the call");
                assert!(refused.contains(refusal), "{refused}");
            }
            let wait_state = session.runtime.jobs.snapshot(waiting).await.unwrap().state;
            assert_eq!(wait_state, JobState::Running);
            assert_eq!(
                control(json!({"first": "one", "second": "two"})).await,
                None
            );
            for header in ["first", "second"] {
                let ask = job_found(&session, &child, move |job| {
                    job.spec.tool == "ask" && job.spec.arguments["header"] == header
                })
                .await;
                until(&session, ask, |job| job.state.is_terminal()).await;
            }
            bounded(inbox::release(&session.runtime.store, &child)).await;
            let answered = script.request(done).await;
            let id = if interrupted { "w2" } else { "w" };
            let (failed, view) = call_view(&answered, id);
            assert!(!failed && view["result"]["reason"] == "event", "{view}");
            let history = rendered(&answered);
            for text in ["\\\"one\\\"", "\\\"two\\\""] {
                assert_eq!(history.matches(text).count(), 1, "{text}: {history}");
            }
            assert!(!history.contains("Owner input"), "{history}");
            let output = terminal(&session, job).await.output;
            assert_eq!(output, Some(json!({"reply": "child done"})));
            drop(prompted);
            shutdown_session(session).await;
        }
    }

    #[tokio::test]
    async fn question_coordinator_rechecks_root_gate_before_waiting_for_input() {
        let root = tempfile::tempdir().unwrap();
        let (provider, sessions) = (Arc::new(HangingProvider), root.path().join("sessions"));
        let harness = Harness::new(HarnessConfig {
            questions: None,
            ..test_config(root.path(), &sessions, provider, false)
        });
        let harness = harness.await.unwrap();
        let session = open_session(&harness).await;
        let (jobs, questions) = (&session.runtime.jobs, &session.runtime.questions);
        for background in [false, true] {
            let spec = JobSpec {
                background,
                ..ask_spec()
            };
            let (context, _worker) = ask_context(&session, root.path(), spec).await;
            let job = context.job();
            let asked = questions.coordinate_question(context, question("bypass"));
            let error = bounded(asked).await.unwrap_err();
            assert_matches!(
                error.diagnostic().cause,
                skyhook_tools::diagnostic::Cause::Denied(_)
            );
            let state = jobs.snapshot(job).await.unwrap().state;
            assert_ne!(state, JobState::WaitingInput);
            jobs.cancel(job).await.unwrap();
        }
        shutdown_session(session).await;
    }
}
