//! Moving a turn's blocked foreground calls to the background, so a call that runs
//! long gives way to what arrives for its agent, and none holds it indefinitely.

use std::time::Duration;

use tokio::time::Instant;

use super::SessionRuntime;
use crate::session::{Key, Wait};
use skyhook_base::job::JobId;
use skyhook_display::identity::AgentId;
use skyhook_display::job::MoveTrigger;

/// How long a turn's foreground calls hold their agent. The notices a moved call
/// returns name these durations.
#[derive(Clone, Copy, Debug)]
pub(super) struct Limits {
    /// Until then, what arrives waits for the calls; after it, it moves them.
    pub(super) event_after: Duration,
    /// Then every call moves but a child agent's, whose child reports on its own.
    pub(super) limit: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            event_after: Duration::from_secs(30),
            limit: Duration::from_secs(3 * 60),
        }
    }
}

impl SessionRuntime {
    /// Move `calls`, the movable foreground calls of `agent`'s response that began at
    /// `began`, to the background together once they have run `event_after` and an
    /// outcome, a question or input is pending for the agent, or once they have run the
    /// limit. Ends once none blocks the agent; the turn drops it once its calls return.
    pub(super) async fn move_blocked(&self, agent: &AgentId, calls: Vec<JobId>, began: Instant) {
        if calls.is_empty() {
            return;
        }
        let Limits { event_after, limit } = self.harness.foreground;
        // The limit counts from when every call has started: one that waits to start, as
        // for its approval, waits for a person, and has not run. When is read as the change
        // that starts the last one applies, not when this is next polled.
        let started = {
            let calls = calls.clone();
            Wait::on([Key::Agent(agent.clone())], move |state| {
                (!calls.iter().any(|job| state.jobs.unstarted(*job))).then(Instant::now)
            })
        };
        let limited = async {
            match self.store.until(started).await {
                Ok(started) => tokio::time::sleep_until(began.max(started) + limit).await,
                Err(_) => std::future::pending().await,
            }
        };
        tokio::pin!(limited);
        let mut limit = true;
        loop {
            let pending = {
                let (agent, calls) = (agent.clone(), calls.clone());
                Wait::on([Key::Agent(agent.clone())], move |state| {
                    if !calls.iter().any(|job| state.jobs.blocks(*job)) {
                        return Some(false);
                    }
                    let input = state.agents.has_input(&agent);
                    (input || state.jobs.notified(&agent)).then_some(true)
                })
            };
            let pending = async {
                tokio::time::sleep_until(began + event_after).await;
                self.store.until(pending).await
            };
            let trigger = tokio::select! {
                pending = pending => match pending {
                    Ok(true) => MoveTrigger::Event,
                    _ => return,
                },
                () = &mut limited, if limit => MoveTrigger::Limit,
            };
            if self.jobs.move_calls(calls.clone(), trigger).await.is_err()
                || trigger == MoveTrigger::Event
            {
                return;
            }
            limit = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use serde_json::{Value, json};

    use super::*;
    use crate::agent::{
        Harness, HarnessConfig, SessionHandle,
        tests::{
            Script, bounded, delegating, enqueue_prompts, jobs_found, open_session, spawn_prompt,
        },
        wait::tests::{answer, call_at, call_view, tracking_all},
    };
    use skyhook_display::{
        Queued,
        job::{JobState, Notice},
        provider::protocol::ModelRequest,
    };

    const SLEEP: fn() -> Value = || json!({"command": ["sleep", "30"]});

    /// A session whose "root" and "child" profiles `tracking` answers, under `limits`.
    async fn start(tracking: &Arc<Script>, limits: Limits) -> (tempfile::TempDir, SessionHandle) {
        let root = tempfile::tempdir().unwrap();
        let config = HarnessConfig {
            coalescing: super::super::inbox::Coalescing::NONE,
            foreground: limits,
            ..delegating(root.path(), "wait-test", tracking.clone(), true)
        };
        let harness = Harness::new(config).await.unwrap();
        let session = open_session(&harness).await;
        (root, session)
    }

    /// Call `id`'s view in `request`: its state and notice.
    fn moved(request: &ModelRequest, id: &str) -> (Value, Value) {
        let (failed, view) = call_view(request, id);
        assert!(!failed, "{view}");
        (
            view["state"].clone(),
            view["presentation"]["notice"].clone(),
        )
    }

    /// Input arriving once the response's calls have run long enough moves them all to
    /// the background together, and the next request carries the input.
    #[tokio::test]
    async fn an_event_moves_every_blocked_call_together() {
        let limits = Limits {
            event_after: Duration::ZERO,
            limit: Duration::from_secs(3600),
        };
        let tracking = tracking_all(vec![
            (
                "root",
                vec![
                    call_at(0, "a", "exec", SLEEP()),
                    call_at(1, "b", "exec", SLEEP()),
                ],
            ),
            ("root", vec![answer()]),
        ]);
        let (_root, session) = start(&tracking, limits).await;
        let turn = spawn_prompt(&session, "start");
        tracking.pass(0).await;
        let root = session.root.clone();
        jobs_found(&session, &root, [], |_, jobs| {
            let running = jobs.iter().filter(|job| job.state == JobState::Running);
            (running.count() == 2).then_some(())
        })
        .await;
        let steer = Queued {
            text: "steer".into(),
            ..Default::default()
        };
        bounded(enqueue_prompts(&session, vec![steer]))
            .await
            .unwrap();
        let request = tracking.request(1).await;
        let notice = json!(Notice::MovedOnEvent.to_string());
        for id in ["a", "b"] {
            assert_eq!(
                moved(&request, id),
                (json!("running"), notice.clone()),
                "{id}"
            );
        }
        assert!(format!("{request:?}").contains("steer"));
        tracking.release(1);
        bounded(turn).await.unwrap().unwrap();
        session.shutdown().await.unwrap();
    }

    /// A background job's outcome moves a blocked call too.
    #[tokio::test]
    async fn a_background_outcome_moves_a_blocked_call() {
        let limits = Limits {
            event_after: Duration::ZERO,
            limit: Duration::from_secs(3600),
        };
        let quick = json!({"command": ["true"], "bg": true});
        let tracking = tracking_all(vec![
            (
                "root",
                vec![
                    call_at(0, "a", "exec", SLEEP()),
                    call_at(1, "quick", "exec", quick),
                ],
            ),
            ("root", vec![answer()]),
        ]);
        let (_root, session) = start(&tracking, limits).await;
        let turn = spawn_prompt(&session, "start");
        tracking.pass(0).await;
        let request = tracking.request(1).await;
        let notice = json!(Notice::MovedOnEvent.to_string());
        assert_eq!(moved(&request, "a"), (json!("running"), notice));
        tracking.release(1);
        bounded(turn).await.unwrap().unwrap();
        session.shutdown().await.unwrap();
    }

    /// At the limit a call moves with nothing pending, but a child agent's call beside
    /// it keeps the agent until its child answers.
    #[tokio::test]
    async fn the_limit_moves_all_but_a_child_agents_call() {
        let limits = Limits {
            event_after: Duration::ZERO,
            limit: Duration::from_secs(60),
        };
        let child = json!({"prompt": "child task", "model": "wait-test/child"});
        let tracking = tracking_all(vec![
            (
                "root",
                vec![
                    call_at(0, "a", "exec", SLEEP()),
                    call_at(1, "kid", "agent", child),
                ],
            ),
            ("child", vec![answer()]),
            ("root", vec![answer()]),
        ]);
        let (_root, session) = start(&tracking, limits).await;
        let turn = spawn_prompt(&session, "start");
        tracking.pass(0).await;
        let root = session.root.clone();
        jobs_found(&session, &root, [], |_, jobs| {
            let running = jobs.iter().filter(|job| job.state == JobState::Running);
            (running.count() == 2).then_some(())
        })
        .await;
        // The limit passes only once both calls run, never while one still starts.
        crate::tests::elapse(limits.limit).await;
        let kid = jobs_found(&session, &root, [], |_, jobs| {
            jobs.iter()
                .find(|job| job.spec.tool == "exec" && job.moved == Some(MoveTrigger::Limit))?;
            Some(jobs.iter().find(|job| job.spec.tool == "agent")?.moved)
        })
        .await;
        assert_eq!(kid, None);
        tracking.pass(1).await;
        let request = tracking.request(2).await;
        let at_limit = json!(Notice::MovedAtLimit.to_string());
        assert_eq!(moved(&request, "a"), (json!("running"), at_limit));
        assert_eq!(
            call_view(&request, "kid").1["presentation"]["notice"],
            Value::Null
        );
        tracking.release(2);
        bounded(turn).await.unwrap().unwrap();
        session.shutdown().await.unwrap();
    }

    /// A call waiting for its approval has not run: past the limit it stays in the
    /// foreground, nothing moves it and the model is asked nothing. Approved, it moves
    /// once it has run the limit from its start, as a running call.
    #[tokio::test]
    async fn the_limit_counts_from_when_an_approved_call_starts() {
        let limits = Limits {
            event_after: Duration::ZERO,
            limit: Duration::from_secs(60),
        };
        let tracking = tracking_all(vec![
            ("root", vec![call_at(0, "a", "exec", SLEEP())]),
            ("root", vec![answer()]),
        ]);
        let (asked, mut asking) = tokio::sync::mpsc::unbounded_channel();
        let root = tempfile::tempdir().unwrap();
        let config = HarnessConfig {
            coalescing: super::super::inbox::Coalescing::NONE,
            foreground: limits,
            policy: Arc::new(crate::tests::PromptingPolicy(asked)),
            ..delegating(root.path(), "wait-test", tracking.clone(), true)
        };
        let harness = Harness::new(config).await.unwrap();
        let session = open_session(&harness).await;
        let turn = spawn_prompt(&session, "start");
        tracking.pass(0).await;
        let (_, approve) = bounded(asking.recv()).await.unwrap();
        crate::tests::elapse(limits.limit).await;
        approve.send(()).unwrap();
        let root = session.root.clone();
        let started = jobs_found(&session, &root, [], |_, jobs| {
            let job = jobs.iter().find(|job| job.state == JobState::Running)?;
            Some(job.moved)
        })
        .await;
        assert_eq!(started, None);
        assert!(!tracking.requested_from(1));
        crate::tests::elapse(limits.limit).await;
        let request = tracking.request(1).await;
        let at_limit = json!(Notice::MovedAtLimit.to_string());
        assert_eq!(moved(&request, "a"), (json!("running"), at_limit));
        tracking.release(1);
        bounded(turn).await.unwrap().unwrap();
        session.shutdown().await.unwrap();
    }
}
