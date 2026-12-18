//! Snapshot and present durable child messages, job notifications and host events.
use super::SessionRuntime;
use crate::job::{CancellationToken, JobError};
use skyhook_display::session::{HostCursor, HostEvent, MessageSeq};
use skyhook_tools::diagnostic::DiagnosticViewer;

/// Where a delivery is made, which decides whether it presents the host's events.
#[derive(Clone, Copy)]
pub(in crate::agent) enum Boundary<'a> {
    /// A request is about to be made anyway: the host's events join it, read under
    /// the turn's cancellation.
    Request(&'a CancellationToken),
    /// Delivery that may start or continue work: job events alone, so the host's
    /// events never do.
    Jobs,
}

impl SessionRuntime {
    /// Commit the owner's pending events as its next message, after its
    /// `preceding` entries that apply to it, in one transaction. When another read
    /// acknowledged part of what one presented first, present what is pending now
    /// instead; None, committing nothing, once nothing is.
    pub(in crate::agent) async fn deliver_events<'a>(
        &self,
        agent: &skyhook_display::identity::AgentId,
        viewer: impl Into<DiagnosticViewer<'a>> + Copy,
        preceding: &[skyhook_display::session::SessionEvent],
        boundary: Boundary<'_>,
    ) -> Result<Option<MessageSeq>, crate::agent::HarnessError> {
        loop {
            let mut pending = self.jobs.notification(agent, viewer.into()).await;
            if let Boundary::Request(cancellation) = boundary {
                let since = self
                    .store
                    .read(|state| state.agent_states.host_cursor(agent));
                if let Some(event) = self.host_events(agent, since, cancellation).await? {
                    pending.with_host(since, event);
                }
                // Only the root is told of what a person saved.
                let untold = self.store.read(|state| state.agent_states.untold());
                if let Some(untold) = untold.filter(|_| agent.parent().is_none()) {
                    pending.with_edited(untold, self.store.saved(untold).await?);
                }
            }
            match pending.commit(preceding).await {
                Err(JobError::Stale) => {}
                committed => return committed.map_err(Into::into),
            }
        }
    }

    /// What the host has for `agent` after `since`, read unless `cancellation` ends it first.
    async fn host_events(
        &self,
        agent: &skyhook_display::identity::AgentId,
        since: Option<HostCursor>,
        cancellation: &CancellationToken,
    ) -> Result<Option<HostEvent>, crate::agent::HarnessError> {
        let Some(tables) = self.store.extension() else {
            return Ok(None);
        };
        let root = &self.router.root_files(agent);
        let session = crate::agent::HostSession { tables, root };
        tokio::select! {
            biased;
            () = cancellation.cancelled() => Err(crate::agent::HarnessError::Interrupted),
            events = self.harness.extension.events(session, agent, since) => {
                events.map_err(crate::agent::HarnessError::HostEvents)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::*;
    use crate::agent::tests::{
        MessageSeq, ModelRequest, Requests, continue_turn, count, events, json, pending,
        scripted_provider, shutdown_session, until_pending,
    };
    use crate::agent::*;
    use crate::tests::new_id;
    use serde_json::Value;
    use skyhook_display::job::{JobSpec, JobState};
    use skyhook_display::session::{HostCursor, HostEvent};
    use skyhook_display::session::{Message, UserPart};
    use std::path::Path;

    /// Every runtime job-event envelope of the request, as its parsed entries.
    /// `agent_messages`/`events` flatten across envelopes; batching claims need the
    /// envelope grouping, since one envelope is exactly one delivery snapshot.
    fn envelopes(request: &ModelRequest) -> Vec<Vec<serde_json::Value>> {
        let blocks = request.messages().flat_map(|message| match message {
            Sent::User(content) => content.as_slice(),
            _ => &[],
        });
        blocks
            .filter_map(|block| match block {
                SentPart::Runtime { text } => {
                    crate::tests::tag_body(&skyhook_display::session::JOB_EVENTS, text)
                }
                _ => None,
            })
            .map(|events| serde_json::from_str(events).unwrap())
            .collect()
    }

    /// A reply released by shutdown's own cancellation must not start a new turn;
    /// it stays journaled for resume.
    #[tokio::test]
    async fn shutdown_stops_before_a_pending_child_reply_starts_another_turn() {
        const REPLY: &str = "pending-child-reply";
        let launch = json!({"prompt":"child task", "model":"wait-test/child", "bg":true});
        let tracking = tracking_all(vec![
            (
                "root",
                vec![
                    call("delegate", "agent", launch),
                    call_at(1, "hold", "wait", json!({"timeout":1})),
                ],
            ),
            // Never released: the root is parked in `invoke` when shutdown lands.
            ("root", vec![answer()]),
            (
                "child",
                vec![
                    AssistantItem::text("child-reply", 0, REPLY),
                    call_at(1, "child-hold", "wait", json!({})),
                ],
            ),
            // Spare, so the bug fails an assertion rather than panicking the provider.
            ("root", vec![answer()]),
        ]);
        let (_root, session) = start(&tracking).await;
        let turn = spawn_prompt(&session, "start");
        tracking.pass(0).await;
        time_out(&session, &session.root, 1, 1).await;
        tracking.request(1).await;
        tracking.pass(2).await;
        until_pending(&session, &session.root).await;
        let child = only_child(&session);
        bounded(session.shutdown()).await.unwrap();
        assert!(
            !tracking.requested_from(3),
            "stop must not start another turn for a pending reply"
        );
        let records = session.runtime.store.records();
        let authors = records.iter().filter_map(|record| {
            let SessionEvent::MessageCommitted { message } = &record.event else {
                return None;
            };
            serde_json::to_string(message)
                .unwrap()
                .contains(REPLY)
                .then_some(&record.agent)
        });
        assert_eq!(authors.collect::<Vec<_>>(), [&child]);
        assert!(bounded(turn).await.unwrap().is_err());
    }

    /// A script's foreground `tool.agent(...)` returns the child's answer to the
    /// script alone: no reply is left pending for its waits or for the model.
    #[tokio::test]
    async fn script_foreground_child_leaves_no_pending_reply() {
        const FINAL: &str = "readme-first-lines";
        let source = "const answer = await tool.agent({prompt:'read', model:'wait-test/child', name:'read-readme'}); \
            const first = (await tool.wait({timeout:1})).result.reason; \
            const second = (await tool.wait({timeout:1})).result.reason; \
            return [first, second];";
        let tracking = tracking(vec![
            ("root", call("run", "script", json!({"source": source}))),
            ("child", AssistantItem::text("final", 0, FINAL)),
            ("root", answer()),
        ]);
        let (_root, session) = start(&tracking).await;
        let turn = spawn_prompt(&session, "start");
        tracking.pass(0).await;
        tracking.pass(1).await;
        for wait in 1..=2 {
            time_out(&session, &session.root, wait, 1).await;
        }
        let request = tracking.pass(2).await;
        let (failed, view) = call_view(&request, "run");
        assert!(!failed, "{view}");
        assert_eq!(view["result"]["value"], json!(["timeout", "timeout"]));
        assert!(!rendered(&request).contains(FINAL));
        bounded(turn).await.unwrap().unwrap();
        session.shutdown().await.unwrap();
    }

    /// A `wait` beside a foreground child keeps waiting through the child's progress;
    /// the next request carries the progress and the answer in the child's result.
    #[tokio::test]
    async fn outstanding_foreground_work_defers_wait_resolution() {
        const PROGRESS: &str = "foreground-progress";
        const FINAL: &str = "foreground-final";
        let delegate = json!({"prompt":"work", "model":"wait-test/child", "name":"kid"});
        let tracking = tracking_all(vec![
            (
                "root",
                vec![
                    call("kid", "agent", delegate),
                    call_at(1, "waiting", "wait", json!({"timeout":30})),
                ],
            ),
            (
                "child",
                vec![
                    AssistantItem::text("progress", 0, PROGRESS),
                    call_at(1, "child-hold", "wait", json!({"timeout":1})),
                ],
            ),
            ("child", vec![AssistantItem::text("final", 0, FINAL)]),
            ("root", vec![answer()]),
        ]);
        let (_root, session) = start(&tracking).await;
        let turn = spawn_prompt(&session, "start");
        tracking.pass(0).await;
        let wait = running_job(&session, &session.root, "wait").await;
        tracking.pass(1).await;
        // A second after the progress, an undeferred wait would have resolved.
        time_out(&session, &only_child(&session), 1, 1).await;
        tracking.request(2).await;
        let state = session.runtime.jobs.snapshot(wait).await.unwrap().state;
        assert_eq!(
            state,
            JobState::Running,
            "the foreground child still holds the turn"
        );
        tracking.release(2);
        let request = tracking.request(3).await;
        assert_reason(&request, "waiting", "event");
        let history = rendered(&request);
        assert_eq!(history.matches(PROGRESS).count(), 1, "{history}");
        assert!(history.contains(FINAL), "{history}");
        tracking.release(3);
        bounded(turn).await.unwrap().unwrap();
        session.shutdown().await.unwrap();
    }

    const ASK: &str = r#"{"header":"pick", "prompt":"which one?"}"#;

    /// A child that replies, then asks.
    fn asking_child() -> (&'static str, Vec<AssistantItem>) {
        let ask = serde_json::from_str(ASK).unwrap();
        let items = vec![
            AssistantItem::text("before", 0, "reply-before-ask"),
            call_at(1, "q", "ask", ask),
        ];
        ("child", items)
    }

    /// Asserts `view` is what the model's foreground call of job `job` returns
    /// once a child asked and moved it to the background: the child's own call,
    /// waiting for input, or a script's, still running.
    fn assert_moved(view: &serde_json::Value, job: JobId, notice: skyhook_display::job::Notice) {
        let state = match notice {
            skyhook_display::job::Notice::ScriptChildAsked => "running",
            _ => "waiting_input",
        };
        let expected = json!({"id": job.get(), "state": state,
            "presentation": {"notice": notice.as_str()}});
        assert_eq!(*view, expected);
    }

    /// Asserts `event` reports the completion of a script that returned what its
    /// `tool.agent(...)` call resolved with: child job `job` completed with its
    /// final reply, `reply`, and no earlier one. A script reads absent fields as
    /// null.
    fn assert_script_returned(event: &serde_json::Value, job: JobId, reply: &str) {
        let mut value = event["result"]["value"].clone();
        fn present(value: &mut serde_json::Value) {
            if let Some(fields) = value.as_object_mut() {
                fields.retain(|_, field| {
                    present(field);
                    !field.is_null()
                });
            }
        }
        present(&mut value);
        let expected = json!({"id": job.get(), "state": "completed", "result": {"reply": reply}});
        assert_eq!(event["state"], "completed", "{event}");
        assert_eq!(value, expected, "{event}");
    }

    /// What the job events in `request`'s history delivered of job `job`, in
    /// order: each reply's text, a question's id, and any other state.
    fn delivered(request: &ModelRequest, job: JobId) -> Vec<String> {
        let entries = envelopes(request).into_iter().flatten();
        let entry = |entry: serde_json::Value| match entry["kind"].as_str() {
            Some("message") => entry["text"].as_str().unwrap().to_owned(),
            _ if entry["state"] == "waiting_input" => {
                let questions = &entry["presentation"]["question"]["questions"];
                format!("question {}", questions[0]["header"].as_str().unwrap())
            }
            _ => entry["state"].as_str().unwrap().to_owned(),
        };
        let about = |entry: &serde_json::Value| entry["id"] == job.get();
        entries.filter(about).map(entry).collect()
    }

    /// Asserts each of `texts` appears once in `request`'s history.
    fn once(request: &ModelRequest, texts: &[&str]) {
        let history = rendered(request);
        for text in texts {
            assert_eq!(history.matches(text).count(), 1, "{text}: {history}");
        }
    }

    /// The question headers of each waiting delivery of job `job` in `request`'s
    /// history, in order.
    fn asked_batches(request: &ModelRequest, job: JobId) -> Vec<Vec<String>> {
        let entries = envelopes(request).into_iter().flatten();
        let asked =
            entries.filter(|entry| entry["id"] == job.get() && entry["state"] == "waiting_input");
        asked
            .map(|entry| {
                let questions = entry["presentation"]["question"]["questions"]
                    .as_array()
                    .cloned();
                let ids = questions.unwrap_or_default().into_iter();
                ids.map(|question| question["header"].as_str().unwrap().to_owned())
                    .collect()
            })
            .collect()
    }

    /// A child's asks made together reach its direct parent as one batch, after
    /// the reply before them. A keyed answer to one question retires it alone: the
    /// parent is told once of what is left, and each answer reaches the child once.
    /// Answered, the child's later replies and its completion arrive together as
    /// events, and nothing repeats.
    #[tokio::test]
    async fn a_childs_batched_questions_resolve_one_answer_at_a_time() {
        let delegate = json!({"prompt":"work", "model":"wait-test/child"});
        let question = |id: &str| json!({"header": id, "prompt": format!("which {id}?")});
        let tracking = tracking_all(vec![
            ("root", vec![call("kid", "agent", delegate)]),
            (
                "child",
                vec![
                    AssistantItem::text("before", 0, "reply-before-asks"),
                    call_at(1, "q1", "ask", question("first")),
                    call_at(2, "q2", "ask", question("second")),
                ],
            ),
            // Both answer once the test knows the job to send to.
            ("root", vec![answer()]),
            ("root", vec![answer()]),
            (
                "child",
                vec![
                    AssistantItem::text("after", 0, "reply-after-answer"),
                    call_at(1, "go", "script", json!({"source": "return 1;"})),
                ],
            ),
            (
                "child",
                vec![AssistantItem::text("final", 0, "child-final")],
            ),
            ("root", vec![answer()]),
            ("root", vec![answer()]),
        ]);
        let (_root, session) = start(&tracking).await;
        let turn = spawn_prompt(&session, "start");
        tracking.pass(0).await;
        tracking.pass(1).await;
        let job = job_found(&session, &session.root, |job| job.spec.tool == "agent").await;
        // The script's wait wakes once the answered question is retired and the
        // other is asked again.
        let first = format!(
            "await tool.control({{job:{job}, send:{{first:'answer-one'}}}}); \
             return (await tool.wait({{timeout:300}})).result.reason;"
        );
        let second =
            format!("return await tool.control({{job:{job}, send:{{second:'answer-two'}}}});");
        tracking.respond(
            2,
            response(vec![call("one", "script", json!({"source": first}))]),
        );
        tracking.respond(
            3,
            response(vec![call("two", "script", json!({"source": second}))]),
        );
        let asked = tracking.pass(2).await;
        let (failed, view) = call_view(&asked, "kid");
        assert!(!failed, "{view}");
        assert_moved(&view, job, skyhook_display::job::Notice::ChildAsked);
        assert_eq!(
            delivered(&asked, job),
            ["reply-before-asks", "question first"]
        );
        assert_eq!(asked_batches(&asked, job), [["first", "second"]]);
        let left = tracking.pass(3).await;
        let (failed, view) = call_view(&left, "one");
        assert!(!failed, "{view}");
        assert_eq!(
            asked_batches(&left, job),
            [vec!["first", "second"], vec!["second"]]
        );
        let answered = tracking.request(4).await;
        once(&answered, &["answer-one", "answer-two"]);
        // The root's next request is in before the child replies again.
        tracking.request(6).await;
        tracking.release(4);
        tracking.pass(5).await;
        child_completed(&session, job).await;
        tracking.release(6);
        let woken = tracking.pass(7).await;
        let all = [
            "reply-before-asks",
            "question first",
            "question second",
            "reply-after-answer",
            "completed",
        ];
        assert_eq!(delivered(&woken, job), all);
        let completion = events(&woken)
            .into_iter()
            .rfind(|event| event["id"] == job.get());
        assert_child_completion(&completion.unwrap(), job, "child-final");
        once(
            &woken,
            &["reply-before-asks", "reply-after-answer", "child-final"],
        );
        bounded(turn).await.unwrap().unwrap();
        session.shutdown().await.unwrap();
    }

    /// A background script leaves the model waiting for its first delivery;
    /// a foreground script initially holds the model call itself.
    fn script(source: &str, background: bool) -> Vec<AssistantItem> {
        let run = json!({"source": source, "bg": background});
        let mut calls = vec![call("work", "script", run)];
        if background {
            calls.push(call_at(1, "waiting", "wait", json!({"timeout": 300})));
        }
        calls
    }

    /// A foreground script whose `tool.agent(...)` child asks moves to the
    /// background, so the model's script call returns and its next request
    /// delivers the child's replies, then its question; a background script's
    /// call wakes the agent's `wait` for them instead. The script's own call
    /// keeps waiting: answered, it resolves with the child's result, which the
    /// script's completion reports, and nothing repeats.
    #[tokio::test]
    async fn a_foreground_scripts_asking_child_moves_the_script_to_the_background() {
        for background in [false, true] {
            script_asking_child(background).await;
        }
    }

    async fn script_asking_child(background: bool) {
        let source = "return await tool.agent({prompt:'work', model:'wait-test/child'});";
        let tracking = tracking_all(vec![
            ("root", script(source, background)),
            asking_child(),
            ("root", vec![call("again", "wait", json!({"timeout": 300}))]),
            (
                "child",
                vec![AssistantItem::text("final", 0, "child-final")],
            ),
            ("root", vec![answer()]),
        ]);
        let (_root, session) = start(&tracking).await;
        let jobs = &session.runtime.jobs;
        let turn = spawn_prompt(&session, "start");
        tracking.pass(0).await;
        tracking.pass(1).await;
        let asked = tracking.pass(2).await;
        let script = job_found(&session, &session.root, |job| job.spec.tool == "script").await;
        let job = job_found(&session, &session.root, |job| job.spec.tool == "agent").await;
        if background {
            assert_reason(&asked, "waiting", "event");
        } else {
            let (failed, view) = call_view(&asked, "work");
            assert!(!failed, "{view}");
            assert_moved(
                &view,
                script,
                skyhook_display::job::Notice::ScriptChildAsked,
            );
        }
        let before = ["reply-before-ask", "question pick"];
        assert_eq!(delivered(&asked, job), before);
        once(&asked, &["reply-before-ask", "which one?"]);
        jobs.send(job, json!("this one")).await.unwrap();
        tracking.pass(3).await;
        let finished = tracking.request(4).await;
        assert_reason(&finished, "again", "event");
        assert_eq!(delivered(&finished, job), before);
        let returned = events(&finished)
            .into_iter()
            .find(|event| event["id"] == script.get());
        assert_script_returned(&returned.unwrap(), job, "child-final");
        once(
            &finished,
            &["reply-before-ask", "which one?", "child-final"],
        );
        tracking.release(4);
        bounded(turn).await.unwrap().unwrap();
        assert!(!jobs.has_pending(&session.root));
        session.shutdown().await.unwrap();
    }

    fn delegate() -> AssistantItem {
        let worker =
            json!({"prompt":"report", "model":"wait-test/child", "name":"worker", "bg":true});
        call("launch", "agent", worker)
    }

    async fn send(session: &SessionHandle, job: JobId, input: &str) {
        let send = format!("return (await tool.control({{job:{job}, send:{input:?}}})).unwrap();");
        let sent = bounded(session.run_script(send)).await.unwrap();
        assert_eq!(sent.value["value"], Value::Null);
    }

    /// Each request carries the child's progress in source order, once. Only the
    /// final answer belongs in a completion, never in a message as well.
    fn reports(request: &ModelRequest, job: JobId, progress: &[&str], result: Option<&str>) {
        let expected = progress
            .iter()
            .map(|text| json!({"kind":"message", "id":job.get(), "name":"worker", "text":text}));
        assert_eq!(agent_messages(request), expected.collect::<Vec<_>>());
        once(request, progress);
        let completions = events(request);
        if let Some(answer) = result {
            assert_eq!(completions.len(), 1);
            assert_child_completion(&completions[0], job, answer);
            once(request, &[answer]);
        } else {
            assert!(completions.is_empty(), "{completions:?}");
        }
    }

    /// A text-only answer is progress while there is work left, whether the
    /// addendum is queued, pending as an event, or still running when it answers.
    #[tokio::test]
    async fn only_the_last_answer_of_a_working_child_is_its_result() {
        const INPUT: &str = "please add an addendum";
        const FIRST: &str = "child-progress";
        const LAST: &str = "child-addendum";
        enum Work {
            Input,
            Pending,
            Running,
        }
        for work in [Work::Input, Work::Pending, Work::Running] {
            let mut steps = vec![
                ("root", delegate()),
                ("root", call("progress", "wait", json!({}))),
                ("root", call("again", "wait", json!({"timeout":1}))),
                ("root", call("finish", "wait", json!({}))),
                ("root", answer()),
            ];
            if matches!(work, Work::Running) {
                let hold = json!({"source":"return await receive();", "bg":true});
                steps.push(("child", call("work", "script", hold)));
            }
            let first = steps.len();
            let report = AssistantItem::text("report", 0, FIRST);
            steps.push(("child", report.clone()));
            steps.push(("child", AssistantItem::text("final", 0, LAST)));
            let tracking = tracking(steps);
            let (_root, session) = start(&tracking).await;
            let jobs = &session.runtime.jobs;
            let turn = spawn_prompt(&session, "start");
            tracking.pass(0).await;
            tracking.request(1).await;
            let job = running_job(&session, &session.root, "agent").await;
            if matches!(work, Work::Running) {
                tracking.pass(5).await;
            }
            tracking.request(first).await;
            let child = only_child(&session);
            let running = match work {
                Work::Input => {
                    send(&session, job, INPUT).await;
                    None
                }
                Work::Pending => {
                    complete_background(&session, &child, INPUT).await;
                    assert!(pending(&session, &child));
                    None
                }
                Work::Running => {
                    tracking.release(1);
                    running_job(&session, &session.root, "wait").await;
                    Some(running_job(&session, &child, "script").await)
                }
            };
            tracking.release(first);
            if running.is_none() {
                tracking.request(first + 1).await;
                tracking.release(1);
            }
            let progress = tracking.pass(2).await;
            assert_reason(&progress, "progress", "event");
            reports(&progress, job, &[FIRST], None);
            assert_eq!(jobs.snapshot(job).await.unwrap().state, JobState::Running);
            assert!(!turn.is_finished());
            time_out(&session, &session.root, 2, 1).await;
            let again = tracking.request(3).await;
            assert_reason(&again, "again", "timeout");
            reports(&again, job, &[FIRST], None);

            // With live work the owner is waiting for completion before we release
            // the work; otherwise the completion precedes the wait.
            if let Some(script) = running {
                tracking.release(3);
                running_job(&session, &session.root, "wait").await;
                jobs.send(script, json!(INPUT)).await.unwrap();
            }
            let addendum = tracking.pass(first + 1).await;
            once(&addendum, &[INPUT]);
            assert!(addendum.messages().any(|message| matches!(message,
                Sent::Assistant(content) if content == std::slice::from_ref(&report))));
            child_completed(&session, job).await;
            if running.is_none() {
                tracking.release(3);
            }
            let completed = tracking.pass(4).await;
            assert_reason(&completed, "finish", "event");
            reports(&completed, job, &[FIRST], Some(LAST));
            let output = jobs.test_snapshot(job).await.unwrap().output;
            assert_eq!(output, Some(json!({"reply": LAST})));
            bounded(turn).await.unwrap().unwrap();
            session.shutdown().await.unwrap();
        }
    }

    /// Input that reaches a child as its final answer completes the job, before
    /// its owner saw that completion, resumes the child. The answer it superseded
    /// reaches the owner whole, as a reply, ahead of the resumed invocation's
    /// result, and the child sees the input once.
    #[tokio::test]
    async fn input_racing_a_childs_final_answer_leaves_the_answer_for_its_owner() {
        const INPUT: &str = "parent-input-racing-the-answer";
        // Both longer than a text field shows, and than a saved string keeps inline.
        let first = "child-first-answer line\n".repeat(2048);
        let second = "child-answer-to-input line\n".repeat(2048);
        let tracking = tracking(vec![
            ("root", delegate()),
            ("child", AssistantItem::text("first", 0, first.clone())),
            ("root", call("waiting", "wait", json!({}))),
            ("child", AssistantItem::text("second", 0, second.clone())),
            ("root", answer()),
        ]);
        let (_root, session) = start(&tracking).await;
        let runtime = &session.runtime;
        let turn = spawn_prompt(&session, "start");
        tracking.pass(0).await;
        let job = running_job(&session, &session.root, "agent").await;
        // The owner's request is in flight, so nothing delivers the completion.
        tracking.request(2).await;
        tracking.pass(1).await;
        child_completed(&session, job).await;
        send(&session, job, INPUT).await;
        let resumed = tracking.pass(3).await;
        assert_eq!(rendered(&resumed).matches(INPUT).count(), 1);
        let resumed_run = skyhook_display::job::Invocation::nth(1);
        until(&session, job, move |job| {
            job.invocation == resumed_run && job.state == JobState::Completed
        })
        .await;
        tracking.release(2);
        let woken = tracking.pass(4).await;
        assert_reason(&woken, "waiting", "event");
        let replies = agent_messages(&woken);
        assert_eq!(replies.len(), 1, "{replies:?}");
        assert_eq!(replies[0]["text"], first);
        let completions = events(&woken);
        assert_eq!(completions.len(), 1);
        assert_child_completion(&completions[0], job, &second);
        bounded(turn).await.unwrap().unwrap();
        assert!(!runtime.jobs.has_pending(&session.root));
        session.shutdown().await.unwrap();
    }

    /// A script reads a result and supersedes it by sending input. Whether it
    /// returns before or after the resumed child, only the script reports that
    /// first answer. The child reports the second, never the first as a reply.
    #[tokio::test]
    async fn a_superseded_answer_stays_with_the_script_that_read_it() {
        const FIRST: &str = "child-first-answer";
        const SECOND: &str = "child-answer-to-input";
        for background in [false, true] {
            let hold = if background { "await receive();" } else { "" };
            let source = format!(
                "const child = await tool.agent({{prompt:'report', model:'wait-test/child', name:'racer'}}); \
                (await tool.control({{job:child.id, send:'more'}})).unwrap(); \
                {hold} return child.result.reply;"
            );
            let tracking = tracking_all(vec![
                ("root", script(&source, background)),
                ("child", vec![AssistantItem::text("first", 0, FIRST)]),
                ("child", vec![AssistantItem::text("second", 0, SECOND)]),
                ("root", vec![call("again", "wait", json!({"timeout": 300}))]),
                ("root", vec![answer()]),
            ]);
            let (_root, session) = start(&tracking).await;
            let jobs = &session.runtime.jobs;
            let turn = spawn_prompt(&session, "start");
            tracking.pass(0).await;
            let script = running_job(&session, &session.root, "script").await;
            let job = running_job(&session, &session.root, "agent").await;
            tracking.pass(1).await;
            if background {
                tracking.pass(2).await;
                let woken = tracking.pass(3).await;
                assert_reason(&woken, "waiting", "event");
                assert_eq!(delivered(&woken, job), ["completed"]);
                assert!(!rendered(&woken).contains(FIRST));
                jobs.send(script, json!("go")).await.unwrap();
            } else {
                let returned = tracking.request(3).await;
                assert_eq!(call_view(&returned, "work").1["result"]["value"], FIRST);
                tracking.pass(2).await;
                child_completed(&session, job).await;
                tracking.release(3);
            }
            let finished = tracking.pass(4).await;
            assert_reason(&finished, "again", "event");
            assert!(agent_messages(&finished).is_empty());
            let completed = events(&finished);
            assert_eq!(completed.len(), if background { 2 } else { 1 });
            assert_child_completion(&completed[0], job, SECOND);
            if background {
                assert_eq!(completed[1]["id"], script.get());
                assert_eq!(completed[1]["result"]["value"], FIRST);
            }
            once(&finished, &[FIRST, SECOND]);
            bounded(turn).await.unwrap().unwrap();
            assert!(!jobs.has_pending(&session.root));
            session.shutdown().await.unwrap();
        }
    }

    /// An intermediate reply can wake a wait, precede the wait or outlive the
    /// parent's answer. Gate the child's final request until after the next wait
    /// times out: neither progress nor completion may wake the owner twice.
    #[tokio::test]
    async fn intermediate_replies_reach_the_next_parent_request_once() {
        const INPUT: &str = "parent-reply-request";
        const FINAL: &str = "final-child-output";
        enum Parent {
            Waiting,
            AboutToWait,
            Answering,
        }
        for parent in [Parent::Waiting, Parent::AboutToWait, Parent::Answering] {
            let waiting = matches!(parent, Parent::Waiting);
            let answering = matches!(parent, Parent::Answering);
            let first = if answering {
                answer()
            } else {
                call("first", "wait", json!({}))
            };
            let mut steps = vec![
                ("root", vec![delegate()]),
                ("root", vec![first]),
                ("root", vec![call("again", "wait", json!({"timeout":1}))]),
                ("root", vec![call("finish", "wait", json!({}))]),
                ("root", vec![call("last", "wait", json!({"timeout":1}))]),
                ("root", vec![answer()]),
            ];
            // A busy owner can accumulate several replies before its next request.
            let progress = ["progress-a", "progress-b", "progress-c"];
            let progress = if answering {
                &progress[..]
            } else {
                &progress[..1]
            };
            let mut replies = vec![vec![call("ask", "wait", json!({}))]];
            for &text in progress {
                let tool = call_at(1, &format!("tool-{text}"), "todo", json!({}));
                replies.push(vec![AssistantItem::text(text, 0, text), tool]);
            }
            steps.extend(replies.iter().cloned().map(|items| ("child", items)));
            let last = steps.len();
            steps.push(("child", vec![AssistantItem::text("final", 0, FINAL)]));
            let tracking = tracking_all(steps);
            let (_root, session) = start(&tracking).await;
            let turn = spawn_prompt(&session, "start");
            tracking.pass(0).await;
            tracking.request(1).await;
            let job = running_job(&session, &session.root, "agent").await;
            tracking.pass(6).await;
            let child = only_child(&session);
            running_job(&session, &child, "wait").await;
            if waiting {
                tracking.release(1);
                running_job(&session, &session.root, "wait").await;
            }
            send(&session, job, INPUT).await;
            let request = tracking.pass(7).await;
            assert_reason(&request, "ask", "event");
            once(&request, &[INPUT]);
            for step in 8..last {
                tracking.release(step);
            }
            tracking.request(last).await;
            if !waiting {
                tracking.release(1);
            }
            let next = tracking.pass(2).await;
            if !answering {
                assert_reason(&next, "first", "event");
            }
            reports(&next, job, progress, None);
            let state = session.runtime.jobs.snapshot(job).await.unwrap().state;
            assert_eq!(state, JobState::Running);
            let records = session.runtime.store.records();
            let child_records = records.iter().filter(|r| r.agent == child);
            let committed = events!(child_records,
                SessionEvent::MessageCommitted { message: Message::Assistant(items) } => items.clone());
            assert_eq!(committed, replies);

            let probe = if answering { 1 } else { 2 };
            time_out(&session, &session.root, probe, 1).await;
            let again = tracking.request(3).await;
            assert_reason(&again, "again", "timeout");
            reports(&again, job, progress, None);
            tracking.release(last);
            child_completed(&session, job).await;
            tracking.release(3);
            let finished = tracking.pass(4).await;
            assert_reason(&finished, "finish", "event");
            reports(&finished, job, progress, Some(FINAL));
            time_out(&session, &session.root, probe + 2, 1).await;
            let after = tracking.pass(5).await;
            assert_reason(&after, "last", "timeout");
            reports(&after, job, progress, Some(FINAL));
            bounded(turn).await.unwrap().unwrap();
            bounded(session.shutdown()).await.unwrap();
        }
    }

    #[tokio::test]
    async fn progress_and_completion_cross_the_same_no_tool_boundary_once() {
        let tracking = tracking(vec![("root", answer()), ("root", answer())]);
        let (root, session) = start(&tracking).await;
        let runtime = &session.runtime;
        let turn = spawn_prompt(&session, "start");
        tracking.request(0).await;
        complete_background(&session, &session.root, "no-tool-completion").await;
        let (job, child) = fixture_child(&session, root.path()).await;
        fixture_message(&session, job, &child, "no-tool-progress").await;
        tracking.release(0);
        let next = tracking.request(1).await;
        assert_eq!(agent_messages(&next).len(), 1);
        assert_eq!(events(&next).len(), 1);
        // Both entries share one persisted runtime envelope, not separate transactions.
        let records = runtime.store.records();
        let root_records = records.iter().filter(|record| record.agent == session.root);
        let envelopes = count!(root_records, SessionEvent::MessageCommitted { message: Message::User(content) } if content.len() == 1 && content.iter().all(|block| matches!(block, UserPart::JobEvents { .. })));
        assert_eq!(envelopes, 1);
        // the earlier answer must not finish the caller's turn
        assert!(!turn.is_finished());
        assert!(!pending(&session, session.root_agent()));
        tracking.release(1);
        bounded(turn).await.unwrap().unwrap();
        session.shutdown().await.unwrap();
    }

    /// Publish through the same durable source-history path as a real child, without
    /// invoking another provider. The owner stays gated while a test reads its notifications.
    async fn fixture_child(session: &SessionHandle, root: &Path) -> (JobId, AgentId) {
        let runtime = &session.runtime;
        let spec = JobSpec {
            background: true,
            role: skyhook_display::job::JobRole::Agent,
            ..crate::tests::job_spec("agent")
        };
        let id = runtime
            .jobs
            .test_running(&session.root, spec)
            .await
            .into_test_id();
        let child = session.root.child(123);
        let started = crate::session::tests::child_started(
            Some(id),
            skyhook_tools::target::ExecutionLocation::root(crate::tests::text(root)),
        );
        runtime.store.append(child.clone(), started).await.unwrap();
        (id, child)
    }

    async fn fixture_message(
        session: &SessionHandle,
        job: JobId,
        child: &AgentId,
        text: &str,
    ) -> MessageSeq {
        // A turn with a call is progress, which wakes the owner.
        let message = Message::Assistant(vec![
            AssistantItem::text("fixture-reply", 0, text),
            call_at(1, "fixture-call", "todo", json!({"items":[]})),
        ]);
        let jobs = &session.runtime.jobs;
        let committed = jobs.commit_child_message(child, job, message, |_| Vec::new());
        committed.await.unwrap()
    }

    /// A notification that loses to a competing commit is presented again from
    /// what is pending then: a reply another notification delivered drops out.
    #[tokio::test]
    async fn a_stale_notification_is_presented_again_from_what_is_pending_now() {
        let tracking = tracking(vec![("root", answer())]);
        let (root, session) = start(&tracking).await;
        let (runtime, owner) = (&session.runtime, session.root_agent());
        let turn = spawn_prompt(&session, "start");
        tracking.request(0).await;
        let (job, child) = fixture_child(&session, root.path()).await;
        fixture_message(&session, job, &child, "first-reply").await;
        let read = runtime
            .jobs
            .notification(owner, (&runtime.capabilities).into())
            .await;
        fixture_message(&session, job, &child, "second-reply").await;
        let competing = read.commit(&[]);
        // The held connection keeps the competing commit from applying, so the
        // notification reads before it, and its own commit queues behind it.
        let held = crate::session::tests::hold_connection(&runtime.store);
        tokio::pin!(competing);
        assert!(futures_util::poll!(competing.as_mut()).is_pending());
        let deliver = runtime.deliver_events(owner, &runtime.capabilities, &[], Boundary::Jobs);
        tokio::pin!(deliver);
        assert!(futures_util::poll!(deliver.as_mut()).is_pending());
        drop(held);
        let sequence = bounded(deliver)
            .await
            .unwrap()
            .expect("events stay pending");
        bounded(competing).await.unwrap().unwrap();
        assert_eq!(presented(&session, sequence), ["second-reply"]);
        assert!(!pending(&session, owner));
        tracking.release(0);
        bounded(turn).await.unwrap().unwrap();
        session.shutdown().await.unwrap();
    }

    /// The events the notification committed at `sequence` presents.
    fn presented(session: &SessionHandle, sequence: MessageSeq) -> Vec<String> {
        use skyhook_display::session::JobEvent;
        let records = session.runtime.store.records();
        let record = records
            .iter()
            .find(|record| record.sequence == RecordSeq::from(sequence));
        let Some(SessionEvent::MessageCommitted {
            message: Message::User(parts),
        }) = record.map(|record| &record.event)
        else {
            panic!("the notification commits a user message");
        };
        let [UserPart::JobEvents { events }] = parts.as_slice() else {
            panic!("the notification presents job events");
        };
        (events.iter())
            .map(|event| match event {
                JobEvent::Message(reply) => reply.text.clone(),
                JobEvent::Job(view) => format!("{:?}", (view.id, view.state)),
                JobEvent::Host(host) => format!("{:?}", host.through),
                JobEvent::Edited { paths } => format!("{paths:?}"),
            })
            .collect()
    }

    /// A host whose log is `entries`, giving an agent every entry past its cursor as one
    /// event; each read is recorded with the cursor it was asked from, then waits until
    /// the log is `open`.
    struct Log {
        entries: std::sync::Mutex<Vec<i64>>,
        reads: tokio::sync::watch::Sender<Vec<Option<HostCursor>>>,
        open: tokio::sync::watch::Sender<bool>,
    }

    impl Log {
        fn new(entries: &[i64], open: bool) -> Arc<Self> {
            Arc::new(Self {
                entries: std::sync::Mutex::new(entries.to_vec()),
                reads: tokio::sync::watch::Sender::new(Vec::new()),
                open: tokio::sync::watch::Sender::new(open),
            })
        }

        fn push(&self, entry: i64) {
            self.entries.lock().unwrap().push(entry);
        }

        fn reads(&self) -> Vec<Option<HostCursor>> {
            self.reads.borrow().clone()
        }
    }

    impl crate::product::SessionExtension for Log {
        fn events<'a>(
            &'a self,
            _: crate::agent::HostSession<'a>,
            _: &'a AgentId,
            since: Option<HostCursor>,
        ) -> crate::product::HookFuture<'a, Option<HostEvent>> {
            Box::pin(async move {
                self.reads.send_modify(|reads| reads.push(since));
                (self.open.subscribe().wait_for(|open| *open).await).unwrap();
                let entries = self.entries.lock().unwrap();
                let after: Vec<i64> = (entries.iter().copied())
                    .filter(|entry| since.is_none_or(|since| *entry > since.get()))
                    .collect();
                let view = json!({ "entries": after });
                let Some(last) = after.last() else {
                    return Ok(None);
                };
                Ok(Some(HostEvent {
                    through: at(*last),
                    view: view.as_object().unwrap().clone().try_into().unwrap(),
                }))
            })
        }
    }

    fn at(position: i64) -> HostCursor {
        HostCursor::try_from(position).unwrap()
    }

    /// A harness keeping host tables, answered by `provider`, whose host is `log`.
    fn hosted(root: &Path, provider: Arc<Script>, log: &Arc<Log>) -> HarnessConfig {
        HarnessConfig {
            schema: crate::session::tests::TABLES,
            extension: log.clone(),
            ..crate::agent::tests::test_config(root, &root.join("sessions"), provider, false)
        }
    }

    /// The entries of each host event the request presents.
    fn host_entries(request: &ModelRequest) -> Vec<Value> {
        (envelopes(request).into_iter().flatten())
            .filter(|event| event["kind"] == "host")
            .map(|event| event["entries"].clone())
            .collect()
    }

    /// The host is read only as a request is about to be made, and what it has joins that
    /// request once. A host event alone wakes no `wait`, keeps no answered invocation open
    /// and starts no turn: it rides the next request that happens anyway.
    #[tokio::test]
    async fn a_host_event_rides_the_next_request_once_and_starts_nothing() {
        let steps = [
            response(vec![call("hold", "wait", json!({"timeout":1}))]),
            response(vec![answer()]),
            response(vec![answer()]),
            response(vec![answer()]),
        ];
        let tracking = Script::new(
            steps.into_iter().map(|step| Step::new(step).gated()),
            &Default::default(),
        );
        let log = Log::new(&[1], true);
        let root = tempfile::tempdir().unwrap();
        let harness = hosted(root.path(), tracking.clone(), &log);
        let session = open_session(&Harness::new(harness).await.unwrap()).await;
        let turn = spawn_prompt(&session, "start");
        assert_eq!(host_entries(&tracking.request(0).await), [json!([1])]);
        log.push(2);
        tracking.release(0);
        time_out(&session, &session.root, 1, 1).await;
        let after_wait = tracking.request(1).await;
        assert_reason(&after_wait, "hold", "timeout");
        assert_eq!(host_entries(&after_wait), [json!([1]), json!([2])]);
        log.push(3);
        tracking.release(1);
        assert_eq!(bounded(turn).await.unwrap().unwrap(), "done");
        assert!(!tracking.requested_from(2));
        let next = spawn_prompt(&session, "next");
        let request = tracking.pass(2).await;
        assert_eq!(host_entries(&request), [json!([1]), json!([2]), json!([3])]);
        bounded(next).await.unwrap().unwrap();
        let cursors = [None, Some(1), Some(2)].map(|position| position.map(at));
        assert_eq!(log.reads(), cursors);
        session.shutdown().await.unwrap();
    }

    /// The cursor commits with the event it delivers: a retried request and a reopened
    /// session read past it, so nothing is given twice, at the top of its range too.
    #[tokio::test]
    async fn the_host_cursor_survives_retry_and_reopen() {
        use crate::agent::tests::answer;
        let requests = Default::default();
        let failure = skyhook_display::provider::ProviderErrorKind::Protocol.error("not retried");
        let steps = [
            Step::fail(failure),
            Step::new(answer("recovered")),
            Step::new(answer("reopened")),
        ];
        let log = Log::new(&[i64::MAX - 1], true);
        let root = tempfile::tempdir().unwrap();
        let script = Script::new(steps, &requests);
        let harness = Harness::new(hosted(root.path(), script, &log))
            .await
            .unwrap();
        let session = harness.new_session(new_id()).await.unwrap();
        let id = session.id();
        bounded(session.prompt("fails")).await.unwrap_err();
        assert_eq!(bounded(continue_turn(&session)).await.unwrap(), "recovered");
        shutdown_session(session).await;
        log.push(i64::MAX);
        let resumed = harness.resume_session(id).await.unwrap();
        assert_eq!(bounded(resumed.prompt("again")).await.unwrap(), "reopened");
        shutdown_session(resumed).await;
        let cursor = Some(at(i64::MAX - 1));
        assert_eq!(log.reads(), [None, cursor, cursor]);
        let delivered: Vec<_> = (requests.lock().unwrap().iter())
            .map(|served| host_entries(served))
            .collect();
        let (first, second) = (json!([i64::MAX - 1]), json!([i64::MAX]));
        assert_eq!(
            delivered,
            [
                vec![first.clone()],
                vec![first.clone()],
                vec![first, second]
            ]
        );
    }

    /// The files a person saved, each listed once in path order however often it was
    /// saved, ride the root's next request and no later one: what it was told of commits
    /// with that request, so a reopened session tells only what was saved since. What the
    /// host wrote is no person's save, and is never told, live or once reopened.
    #[tokio::test]
    async fn saved_files_ride_the_next_request_once() {
        use crate::agent::tests::{answer, test_config};
        let requests: Requests = Default::default();
        let steps = ["one", "two", "three", "four", "five"].map(answer);
        let root = tempfile::tempdir().unwrap();
        let script = scripted_provider(&requests, steps);
        let config = test_config(root.path(), &root.path().join("sessions"), script, false);
        let harness = Harness::new(config).await.unwrap();
        let session = harness.new_session(new_id()).await.unwrap();
        let path = |name: &str| crate::tests::text(root.path().join(name));
        let save = async |session: &SessionHandle, name: &str| {
            let save = session.save(
                path(name),
                std::io::Cursor::new(name.as_bytes().to_vec()),
                None,
            );
            bounded(save).await.unwrap().unwrap().unwrap()
        };
        save(&session, "b").await;
        save(&session, "a").await;
        save(&session, "b").await;
        assert_eq!(bounded(session.prompt("first")).await.unwrap(), "one");
        let files = session.root_files();
        bounded(files.write(path("host"), b"host".to_vec()))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(bounded(session.prompt("second")).await.unwrap(), "two");
        save(&session, "c").await;
        let id = session.id();
        shutdown_session(session).await;
        let resumed = harness.resume_session(id).await.unwrap();
        assert_eq!(bounded(resumed.prompt("third")).await.unwrap(), "three");
        assert_eq!(bounded(resumed.prompt("fourth")).await.unwrap(), "four");
        let files = resumed.root_files();
        bounded(files.write(path("later"), b"later".to_vec()))
            .await
            .unwrap()
            .unwrap();
        shutdown_session(resumed).await;
        let reopened = harness.resume_session(id).await.unwrap();
        assert_eq!(bounded(reopened.prompt("fifth")).await.unwrap(), "five");
        shutdown_session(reopened).await;
        let told: Vec<Vec<Value>> = (requests.lock().unwrap().iter())
            .map(|request| {
                let events = envelopes(request).into_iter().flatten();
                let edited = events.filter(|event| event["kind"] == "edited");
                edited.map(|event| event["paths"].clone()).collect()
            })
            .collect();
        // Each request holds the history before it, the events told earlier among it.
        let paths = |names: &[&str]| json!(names.iter().map(|name| path(name)).collect::<Vec<_>>());
        let (first, second) = (paths(&["a", "b"]), paths(&["c"]));
        let once = vec![first.clone()];
        let since = vec![first, second];
        assert_eq!(
            told,
            [once.clone(), once, since.clone(), since.clone(), since]
        );
    }

    /// A save the root was not told of neither rides nor holds back a delivery that wakes
    /// it: a child's reply wakes the idle root, whose request then tells it the save. A
    /// child is told nothing of it.
    #[tokio::test]
    async fn an_untold_save_rides_the_request_a_woken_root_makes() {
        let tracking = tracking(vec![("root", answer()), ("root", answer())]);
        let (root, session) = start(&tracking).await;
        let turn = spawn_prompt(&session, "start");
        tracking.request(0).await;
        let (job, child) = fixture_child(&session, root.path()).await;
        tracking.release(0);
        bounded(turn).await.unwrap().unwrap();
        let path = crate::tests::text(root.path().join("saved"));
        let saved = session.save(path.clone(), std::io::Cursor::new(b"saved"), None);
        bounded(saved).await.unwrap().unwrap().unwrap();
        let runtime = &session.runtime;
        let cancellation = crate::job::CancellationToken::new();
        let boundary = super::Boundary::Request(&cancellation);
        let delivered = runtime.deliver_events(&child, &runtime.capabilities, &[], boundary);
        assert!(
            matches!(bounded(delivered).await, Ok(None)),
            "a child was told"
        );
        fixture_message(&session, job, &child, "woken-reply").await;
        let woken = tracking.request(1).await;
        let edited = (envelopes(&woken).into_iter().flatten())
            .filter(|event| event["kind"] == "edited")
            .map(|event| event["paths"].clone());
        assert_eq!(edited.collect::<Vec<_>>(), [json!([path])]);
        tracking.release(1);
        session.shutdown().await.unwrap();
    }

    /// A delivery that tells of saves commits only while no save came after those it read:
    /// one read before a later save is stale, and the one read after it tells of both and
    /// leaves nothing untold.
    #[tokio::test]
    async fn a_save_after_the_saves_a_delivery_read_makes_it_stale() {
        use crate::job::JobError;
        let tracking = tracking(vec![("root", answer())]);
        let (root, session) = start(&tracking).await;
        let (runtime, owner) = (&session.runtime, session.root_agent());
        let turn = spawn_prompt(&session, "start");
        tracking.request(0).await;
        let path = |name: &str| crate::tests::text(root.path().join(name));
        let save = async |name: &str| {
            let saved = session.save(
                path(name),
                std::io::Cursor::new(name.as_bytes().to_vec()),
                None,
            );
            bounded(saved).await.unwrap().unwrap().unwrap()
        };
        let untold = || runtime.store.read(|state| state.agent_states.untold());
        save("a").await;
        let mut read = runtime.jobs.pending_delivery(owner).await;
        read.with_edited(untold().unwrap(), vec![path("a")]);
        save("b").await;
        let stale = read.commit(&[]).await;
        assert!(matches!(stale, Err(JobError::Stale)), "{stale:?}");
        let mut read = runtime.jobs.pending_delivery(owner).await;
        read.with_edited(untold().unwrap(), vec![path("a"), path("b")]);
        read.commit(&[]).await.unwrap().unwrap();
        assert_eq!(untold(), None);
        tracking.release(0);
        bounded(turn).await.unwrap().unwrap();
        session.shutdown().await.unwrap();
    }

    /// An interrupt while the host is read drops the read: nothing commits, and the next
    /// request is given the event from the same cursor.
    #[tokio::test]
    async fn an_interrupt_during_the_host_read_commits_nothing() {
        let requests: Requests = Default::default();
        let steps = [crate::agent::tests::answer("delivered")];
        let log = Log::new(&[1], false);
        let root = tempfile::tempdir().unwrap();
        let script = scripted_provider(&requests, steps);
        let harness = Harness::new(hosted(root.path(), script, &log))
            .await
            .unwrap();
        let session = open_session(&harness).await;
        let interrupt = async {
            let mut reads = log.reads.subscribe();
            bounded(reads.wait_for(|reads| !reads.is_empty()))
                .await
                .unwrap();
            session.interrupt().await
        };
        let (held, interrupted) = tokio::join!(bounded(session.prompt("held")), interrupt);
        held.unwrap_err();
        assert_eq!(interrupted, 1);
        assert!(requests.lock().unwrap().is_empty());
        let root = session.root_agent();
        let cursor = |session: &SessionHandle| {
            (session.runtime.store).read(|state| state.agent_states.host_cursor(root))
        };
        assert_eq!(cursor(&session), None);
        log.open.send_replace(true);
        assert_eq!(bounded(session.prompt("again")).await.unwrap(), "delivered");
        assert_eq!(host_entries(&requests.lock().unwrap()[0]), [json!([1])]);
        assert_eq!(log.reads(), [None, None]);
        assert_eq!(cursor(&session), Some(at(1)));
        session.shutdown().await.unwrap();
    }
}
