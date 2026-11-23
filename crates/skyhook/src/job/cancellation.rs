//! Cancellation propagation, graceful shutdown, and forced aborts.

use super::*;

/// How long a cancelled call may take to stop before it is abandoned.
pub(crate) const CANCELLATION_GRACE: std::time::Duration = std::time::Duration::from_millis(250);

/// How a cancellation's watchdog stopped waiting for it, short of its grace.
enum Watched {
    Settled,
    Abandoned,
}

/// Which jobs a cancellation ends.
#[derive(Clone, Copy)]
pub(crate) enum CancelScope {
    /// Any whose outcome it changes: running work stops, and an interruption
    /// ends cancelled.
    Outcome,
    /// Only work still running. Closing a session leaves an interruption as it
    /// is, resumable when the session reopens; ending it would be new activity.
    Running,
}

impl CancelScope {
    fn covers(self, entry: &JobFacts) -> bool {
        match self {
            Self::Outcome => entry.cancellable(),
            Self::Running => entry.end().is_none(),
        }
    }
}

impl JobManager {
    /// Request cancellation of this job and its descendants. The returned
    /// metadata is a snapshot, not proof that cancellation has completed; a
    /// previously published terminal result is preserved, and the request is
    /// recorded at once of each job in the tree input could restart that has not
    /// ended cancelled, which no continue then restarts, whatever end a running one
    /// publishes afterwards and even if the process stops before the cancellation
    /// settles. A turn an interrupt left held on the job runs on with its result.
    pub async fn cancel(&self, id: JobId) -> Result<JobEnvelope, JobError> {
        let manager = self.clone();
        let cancel = move |state: &CoreState| {
            let entry = state.job(id)?;
            let metadata = entry.envelope(id);
            // Only the last link the holder waits on lets its turn run on.
            let held = entry.child().is_some()
                && entry.live()
                && !views::effectively_background(&state.jobs, id)
                && !state.jobs.waits_on_another_child(&entry.agent, id);
            let holder = held.then(|| entry.agent.clone());
            let jobs = &state.jobs;
            let recorded = (jobs.trees(vec![id]).into_iter())
                .filter_map(|job| Some((job, jobs.get(job)?)))
                .filter(|(_, entry)| entry.records_cancel())
                .map(|(job, entry)| {
                    (
                        entry.agent.clone(),
                        SessionEvent::JobCancelRequested { job },
                    )
                })
                .collect();
            Ok(Plan::new(recorded, move |state, _| {
                manager.cancel_trees(state, vec![id], CancelScope::Outcome);
                if let Some(holder) = holder {
                    state.agents.run_on(&holder);
                }
                metadata
            }))
        };
        self.inner
            .store
            .commit_on([id], Command::Journal, cancel)
            .await
    }

    /// Cancel `roots` and all their descendants, arming the forced-abort watchdog
    /// of the invocation each `scope` covers runs. The watchdog settles whatever
    /// outcome its cancellation still changes, an interruption the cancellation
    /// caused too. Tokens are cancelled once the change applies, in order.
    pub(crate) fn cancel_trees(
        &self,
        state: &mut CoreState,
        roots: Vec<JobId>,
        scope: CancelScope,
    ) {
        let jobs = &mut state.jobs;
        let (mut tokens, mut watched) = (Vec::new(), Vec::new());
        for job in jobs.trees(roots) {
            let cancelled = jobs.modify(job, |entry, _| {
                let watch = scope.covers(entry) && !entry.cancelling();
                let watched = (watch.then_some(entry.invocation)).or(entry.cancel.watched());
                entry.cancel = match entry.cancel {
                    CancelState::Recorded { .. } => CancelState::Recorded { watched },
                    _ => CancelState::Requested { watched },
                };
                let token = entry
                    .live
                    .handles
                    .as_ref()
                    .map(|handles| handles.cancellation.clone());
                // It cancels the invocation running now, not one a later input starts.
                (token, watch.then_some(Run(job, entry.invocation)))
            });
            let Some((token, watch)) = cancelled else {
                continue;
            };
            tokens.extend(token);
            watched.extend(watch);
        }
        let manager = self.clone();
        state.defer(move || {
            tokens.iter().for_each(CancellationToken::cancel);
            for run in watched {
                let jobs = manager.clone();
                // Scheduling the watchdog must not extend the admitted grace period.
                let grace = tokio::time::Instant::now() + CANCELLATION_GRACE;
                // It ends with the cancellation it watches, so a drain does not
                // outwait its grace, and abandons at once an interruption it still
                // changes: the worker that could settle it stopped with it.
                let settled = move |state: &CoreState| match state.jobs.get(run.0) {
                    Some(entry) if entry.cancelling() => entry.end().map(|_| Watched::Abandoned),
                    _ => Some(Watched::Settled),
                };
                manager.inner.supervisor.spawn(async move {
                    let settled = jobs.inner.store.until(Wait::on([Key::Job(run.0)], settled));
                    match tokio::time::timeout_at(grace, settled).await {
                        Err(_) | Ok(Ok(Watched::Abandoned)) => jobs.force_cancel(run).await,
                        Ok(Ok(Watched::Settled) | Err(_)) => {}
                    }
                });
            }
        });
    }

    #[cfg(test)]
    pub(crate) async fn cancel_all(&self, owner: &AgentId, scope: CancelScope) -> usize {
        let (manager, owner) = (self.clone(), owner.clone());
        let cancel = move |state: &mut CoreState| manager.cancel_owned(state, &[owner], scope);
        self.inner.store.live(cancel).await
    }

    /// Cancel the jobs of `owners` that `scope` covers, with their descendants.
    pub(crate) fn cancel_owned(
        &self,
        state: &mut CoreState,
        owners: &[AgentId],
        scope: CancelScope,
    ) -> usize {
        let jobs = &state.jobs;
        let ids = (owners.iter())
            .flat_map(|owner| jobs.cancellable(owner))
            .filter(|(_, entry)| scope.covers(entry))
            .map(|(id, _)| id)
            .collect::<Vec<_>>();
        let count = ids.len();
        self.cancel_trees(state, ids, scope);
        count
    }

    /// Cancel every job still running but child invocations, which closing leaves
    /// resumable, with its descendants: what a script launched ends with it.
    pub(crate) fn cancel_running(&self, state: &mut CoreState) {
        let running = (state.jobs.running())
            .filter(|(_, entry)| entry.child().is_none())
            .map(|(id, _)| id)
            .collect();
        self.cancel_trees(state, running, CancelScope::Running);
    }

    /// Cancel `jobs`, whose calls hold a connection its host is taking back, with their
    /// descendants, as a closing session cancels its running work: they end cancelled,
    /// and nothing records that they were asked to.
    pub(crate) async fn close(&self, jobs: Vec<JobId>) {
        let manager = self.clone();
        let close = move |state: &mut CoreState| {
            manager.cancel_trees(state, jobs, CancelScope::Running);
        };
        self.inner.store.live(close).await;
    }

    /// Cancel what `cancel_running` does and await its persisted terminal outcome,
    /// and that of every cancellation already in flight. Unlike an ordinary
    /// wait, a pending question is not a completion. Repeat to include
    /// descendants created while cancellation propagates.
    pub(crate) async fn cancel_and_drain(&self) -> Result<(), JobError> {
        loop {
            let manager = self.clone();
            let cancelling = self.inner.store.live(move |state| {
                manager.cancel_running(state);
                let jobs = &state.jobs;
                let cancellable = jobs.owners().flat_map(|owner| jobs.cancellable(owner));
                let cancelling = cancellable.filter(|(_, entry)| entry.cancelling());
                cancelling.map(|(id, _)| id).collect::<Vec<_>>()
            });
            let cancelling = cancelling.await;
            if cancelling.is_empty() {
                // Terminal publication may precede supervisor cleanup.
                self.inner.supervisor.drain().await;
                return Ok(());
            }
            let keys: Vec<_> = cancelling.iter().copied().map(Key::Job).collect();
            let settled = move |state: &CoreState| {
                let still = |job: &JobId| state.jobs.get(*job).is_some_and(JobFacts::cancelling);
                (!cancelling.iter().any(still)).then_some(())
            };
            self.inner.store.until(Wait::on(keys, settled)).await?;
        }
    }

    /// Abort `run`'s worker and settle its cancellation, if that changes its outcome.
    pub(super) async fn force_cancel(&self, run: Run) {
        let Run(job, invocation) = run;
        let worker = self.entry(job, |entry| entry.live.handles.as_ref()?.task_abort.clone());
        let worker = worker.await.ok().flatten();
        if let Some((running, task_abort)) = worker
            && running == invocation
        {
            task_abort.abort();
        }
        let cancelled = async { ToolError::cancelled().into() };
        let _ = super::supervisor::spawn_completion(self.clone(), run, cancelled).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::job::tests::{answered, continued, reopen, resumes};
    use crate::tests::{TestRuntime, bounded};
    use crate::tool::catalog::ToolOptions;
    use crate::tool::{ToolError, ToolRegistryBuilder};
    use serde_json::json;
    use skyhook_display::tool::policy::Capability;
    use skyhook_tools::output::CaptureKind;
    use std::assert_matches;
    use std::sync::atomic::AtomicBool;
    use std::sync::atomic::Ordering;
    use tokio::sync::Notify;

    #[derive(Deserialize, JsonSchema)]
    struct NoArgs {}

    fn child(parent: JobId, tool: &str) -> JobSpec {
        JobSpec {
            parent: Some(parent),
            ..crate::tests::job_spec(tool)
        }
    }

    async fn cancelled(jobs: &JobManager, id: JobId) -> JobState {
        bounded(jobs.wait(id, true)).await.unwrap().state
    }

    /// Drive `future` without letting the runtime idle, which would move a paused
    /// clock on to the next timer.
    async fn busy<T>(future: impl Future<Output = T>) -> T {
        let mut future = std::pin::pin!(future);
        std::future::poll_fn(|context| {
            context.waker().wake_by_ref();
            future.as_mut().poll(context)
        })
        .await
    }

    #[tokio::test]
    async fn cancellation_preserves_published_results_and_denials() {
        use skyhook_media::ImageFormat;
        use skyhook_tools::{
            diagnostic::{Cause, FailureSite, PartialContext, RequestEffects},
            output::StreamEnd,
        };
        use skyhook_worker::diagnostic::{Operation, Subject};

        let (_root, jobs, agent) = crate::job::tests::runtime().await;
        let context = PartialContext::new(Operation::Wait, Subject::Process)
            .at(FailureSite::Execution(ExecutionLocation::named(
                "worker".parse().unwrap(),
                "/workspace".into(),
            )))
            .request(RequestEffects::MayHaveExecuted);
        let image = ImageRef {
            file: Some("partial.png".into()),
            format: ImageFormat::Png,
            blob: jobs.store().store_blob(b"image").await.unwrap(),
        };
        let text = "partial output\n".repeat(4096);
        for (error, streams) in [
            (None, StreamEnd::Finished),
            (
                Some(ToolError::denied("permission denied after partial work")),
                StreamEnd::Finished,
            ),
            (Some(ToolError::cancelled()), StreamEnd::Finished),
            (Some(ToolError::interrupted()), StreamEnd::Finished),
            (Some(ToolError::interrupted()), StreamEnd::Cut),
        ] {
            let id = jobs
                .test_create(&agent, crate::tests::job_spec("finished"))
                .await;
            let saved = jobs.output(id).await;
            let stdout = "/result/stdout".parse().unwrap();
            let kind = CaptureKind::Text;
            let mut capture =
                crate::job::output::StoredCapture::reserve(&saved, &stdout, kind).unwrap();
            capture.append(text.as_bytes()).unwrap();
            let mut output = ToolOutput::new(serde_json::json!({"partial": true}))
                .with_captures(vec![capture.finish().unwrap()])
                .with_images(vec![image.clone()]);
            output.streams = streams;
            let outcome = match error {
                Some(error) => error.context(context.clone()).with_result(output).into(),
                None => JobOutcome::Completed(output.into()),
            };
            jobs.finish(id, outcome).await.unwrap();
            let mut expected = jobs.snapshot(id).await.unwrap();
            let document = saved.test_document();
            let fields = saved.test_fields();
            let view = jobs
                .present_output(JobOutputQuery::new(id), &CapabilitySet::default())
                .await
                .unwrap();
            let metadata = jobs.cancel(id).await.unwrap();
            assert_eq!(metadata.state, expected.state);
            // Cancellation ends an interruption's resumability, but only its
            // terminal cause changes; prior context and output remain authoritative.
            if expected.state == JobState::Interrupted {
                expected.state = JobState::Cancelled;
                expected.diagnostic.as_mut().unwrap().cause = Cause::Cancelled;
            }
            // Even a late watchdog must not overwrite output or denial metadata.
            jobs.force_cancel(jobs.run(id).await).await;
            // Replayed after the live reads, which can themselves journal.
            for replay in [false, true] {
                let manager = if replay {
                    jobs.test_replay()
                } else {
                    jobs.clone()
                };
                assert_eq!(manager.snapshot(id).await.unwrap(), expected);
                assert_eq!(
                    manager.snapshot(id).await.unwrap().images,
                    vec![image.clone()]
                );
                let saved = manager.output(id).await;
                assert_eq!(saved.test_document(), document);
                assert_eq!(saved.test_fields(), fields);
                assert_eq!(saved.test_bytes("/result/stdout").unwrap(), text.as_bytes());
                let after = manager
                    .present_output(JobOutputQuery::new(id), &CapabilitySet::default())
                    .await
                    .unwrap();
                assert_eq!(
                    after["presentation"]["captures"],
                    view["presentation"]["captures"]
                );
            }
        }
    }

    /// The drain ends running work and settles cancellations in flight, but
    /// leaves an interruption as it is, journaling nothing for it.
    #[tokio::test]
    async fn cancellation_drain_settles_running_work_and_leaves_interruptions() {
        let (_root, jobs, agent) = crate::job::tests::runtime().await;
        let interrupted = async || {
            let id = jobs
                .test_create(&agent, crate::tests::job_spec("exec"))
                .await;
            jobs.finish(id, ToolError::interrupted().into())
                .await
                .unwrap();
            id
        };
        let (kept, cancelling) = (interrupted().await, interrupted().await);
        jobs.cancel(cancelling).await.unwrap();
        let parent = jobs
            .test_running(&agent, crate::tests::job_spec("script"))
            .await;
        let spec = JobSpec {
            accepts_input: true,
            background: true,
            ..child(parent.id(), "ask")
        };
        let question = jobs.test_running(&agent, spec).await;
        let prompt = crate::job::tests::asked_by(question.id(), "pending");
        jobs.request_input(question.id(), prompt).await.unwrap();
        assert_eq!(
            jobs.snapshot(question.id()).await.unwrap().state,
            JobState::WaitingInput
        );
        let stopped = async {
            parent.cancellation_token().cancelled().await;
            question.cancellation_token().cancelled().await;
            // The store answers once the change that cancelled them armed their watchdogs.
            jobs.store().live(|_| ()).await;
        };
        let drained = crate::tests::expire(jobs.cancel_and_drain(), stopped, CANCELLATION_GRACE);
        drained.await.0.unwrap();
        let records = jobs.store().records();
        let finished = |id| {
            let finished = |record: &&Arc<skyhook_display::session::EventRecord>| matches!(&record.event, SessionEvent::JobFinished { job, .. } if *job == id);
            records.iter().filter(finished).count()
        };
        assert_eq!(
            jobs.snapshot(kept).await.unwrap().state,
            JobState::Interrupted
        );
        assert_eq!(finished(kept), 1);
        for id in [parent.id(), question.id(), cancelling] {
            assert_eq!(jobs.snapshot(id).await.unwrap().state, JobState::Cancelled);
            let expected = if id == cancelling { 2 } else { 1 };
            // Journaled before shutdown returns.
            assert_eq!(finished(id), expected, "job {id:?}");
        }
    }

    /// Cancelling a reopened tree reaches the descendants the stopped process
    /// left interrupted, though nothing runs them any more.
    #[tokio::test]
    async fn cancelling_a_reopened_parent_reaches_descendants_nothing_runs() {
        let TestRuntime {
            root, jobs, agent, ..
        } = TestRuntime::on_disk().await;
        let parent = jobs
            .test_running(&agent, crate::tests::job_spec("script"))
            .await;
        let nested = jobs
            .test_running(&agent, child(parent.id(), "script"))
            .await;
        let leaf = jobs.test_running(&agent, child(nested.id(), "exec")).await;
        let tree = [parent.id(), nested.id(), leaf.id()];
        // Gone the way a process exit leaves them: cancelled, never finalized.
        std::thread::spawn(move || drop((parent, nested, leaf)))
            .join()
            .unwrap();
        let restored = reopen(jobs, root.path()).await;
        restored.cancel(tree[0]).await.unwrap();
        bounded(restored.cancel_and_drain()).await.unwrap();
        for id in tree {
            assert_eq!(
                restored.snapshot(id).await.unwrap().state,
                JobState::Cancelled
            );
        }
    }

    #[tokio::test]
    async fn cancelling_completed_parent_cancels_descendants_and_late_starts() {
        let (root, jobs, agent) = crate::job::tests::runtime().await;
        let parent = jobs
            .test_lease(&agent, crate::tests::job_spec("script"))
            .await;
        crate::session::tests::start_child(jobs.store(), &agent, 1, None, root.path()).await;
        let child_lease = jobs
            .test_lease(&agent.child(1), child(parent.id(), "agent"))
            .await;
        let grandchild = jobs
            .test_lease(&agent.child(1), child(child_lease.id(), "exec"))
            .await;
        jobs.test_finish(parent.id(), serde_json::Value::Null).await;
        jobs.cancel(parent.id()).await.unwrap();
        assert!(child_lease.cancellation_token().is_cancelled());
        assert!(grandchild.cancellation_token().is_cancelled());
        let late = jobs
            .test_lease(&agent, child(grandchild.id(), "late"))
            .await;
        assert!(late.cancellation_token().is_cancelled());
        crate::tests::elapse(CANCELLATION_GRACE).await;
        assert_eq!(cancelled(&jobs, late.id()).await, JobState::Cancelled);
    }

    #[tokio::test]
    async fn uncooperative_and_cooperative_handlers_observe_cancellation() {
        let runtime = TestRuntime::new().await;
        let (agent, jobs) = (&runtime.agent, &runtime.jobs);
        let observed = Arc::new(AtomicBool::new(false));
        let started = Arc::new(Notify::new());
        let mut builder = ToolRegistryBuilder::default();
        let options = || ToolOptions::new(vec![Capability::Exec]).background();
        builder
            .register::<NoArgs>(
                "stubborn",
                "never completes",
                options().result::<String>(),
                crate::tests::serving(|_, _| std::future::pending::<Result<String, ToolError>>()),
            )
            .unwrap()
            .register::<NoArgs>(
                "cooperative",
                "wait for cancellation",
                options().result::<String>(),
                crate::tests::serving::<NoArgs, String, _>({
                    let (observed, started) = (observed.clone(), started.clone());
                    move |context, _: NoArgs| {
                        let (observed, started) = (observed.clone(), started.clone());
                        async move {
                            started.notify_one();
                            context.cancelled().await;
                            observed.store(true, Ordering::Relaxed);
                            Err(ToolError::cancelled())
                        }
                    }
                }),
            )
            .unwrap();
        let executor = runtime.executor(builder);
        // Uncooperative handlers are aborted after the cancellation grace.
        let background = serde_json::json!({crate::tool::catalog::BACKGROUND: true});
        let stubborn = executor
            .run_host(agent, "stubborn", background.clone())
            .await
            .unwrap();
        let (stopped, _) = crate::tests::expire(
            jobs.wait(stubborn.job, true),
            async { jobs.cancel(stubborn.job).await.unwrap() },
            CANCELLATION_GRACE,
        )
        .await;
        assert_eq!(stopped.unwrap().state, JobState::Cancelled);
        let cooperative = executor
            .run_host(agent, "cooperative", background)
            .await
            .unwrap();
        started.notified().await;
        jobs.cancel(cooperative.job).await.unwrap();
        assert_eq!(cancelled(jobs, cooperative.job).await, JobState::Cancelled);
        assert!(observed.load(Ordering::Relaxed));
    }

    /// Work that stops of itself once cancelled is given its grace: short of it,
    /// nothing forces the cancellation, and the work's own outcome stands.
    #[tokio::test]
    async fn cancelled_work_stops_of_itself_within_its_grace() {
        let runtime = TestRuntime::new().await;
        let (agent, jobs) = (&runtime.agent, &runtime.jobs);
        let notify = || Arc::new(Notify::new());
        let (started, stopping, stop) = (notify(), notify(), notify());
        // Closed once the work is dropped, as forcing its cancellation drops it.
        let (alive, mut dropped) = tokio::sync::oneshot::channel::<()>();
        let alive = Arc::new(std::sync::Mutex::new(Some(alive)));
        let mut builder = ToolRegistryBuilder::default();
        let options = ToolOptions::new(vec![Capability::Exec]).background();
        let handler = crate::tests::serving::<NoArgs, String, _>({
            let (started, stopping, stop) = (started.clone(), stopping.clone(), stop.clone());
            move |context, _: NoArgs| {
                let (started, stopping, stop) = (started.clone(), stopping.clone(), stop.clone());
                let alive = alive.lock().unwrap().take();
                async move {
                    let _alive = alive;
                    started.notify_one();
                    context.cancelled().await;
                    stopping.notify_one();
                    stop.notified().await;
                    let output = ToolOutput::new(json!("stopped of itself"));
                    Err(ToolError::cancelled().with_result(output))
                }
            }
        });
        let options = options.result::<String>();
        (builder.register::<NoArgs>("graceful", "stops when cancelled", options, handler)).unwrap();
        let background = json!({crate::tool::catalog::BACKGROUND: true});
        let executor = runtime.executor(builder);
        let job = executor
            .run_host(agent, "graceful", background)
            .await
            .unwrap()
            .job;
        let watching = || {
            jobs.store()
                .read(|state| state.waits_reading(&Key::Job(job)))
        };
        bounded(started.notified()).await;
        let unwatched = watching();
        // Paused, the clock moves only as the test moves it, or once the runtime idles.
        tokio::time::pause();
        busy(jobs.cancel(job)).await.unwrap();
        // Its watchdog parks, and a change queued behind what it did on parking
        // has applied: had that forced the cancellation, the work is gone.
        busy(std::future::poll_fn(|context| {
            let gone = std::pin::Pin::new(&mut dropped).poll(context).is_ready();
            assert!(!gone, "forced at once");
            match watching() > unwatched {
                true => std::task::Poll::Ready(()),
                false => std::task::Poll::Pending,
            }
        }))
        .await;
        busy(jobs.store().live(|_| ())).await;
        busy(stopping.notified()).await;
        tokio::time::advance(CANCELLATION_GRACE - std::time::Duration::from_millis(1)).await;
        let alive = tokio::sync::oneshot::error::TryRecvError::Empty;
        assert_eq!(dropped.try_recv(), Err(alive), "forced within its grace");
        stop.notify_one();
        let ended = busy(jobs.wait(job, true)).await.unwrap();
        tokio::time::resume();
        assert_eq!(ended.state, JobState::Cancelled);
        assert_eq!(ended.output, Some(json!("stopped of itself")));
    }

    /// An interrupt cancelling a script ends the agent running under it and
    /// records no cancellation: the finished ones stay as journaled, so observers,
    /// the core and a reopened session agree, a continue, live or reopened,
    /// restarts the failed one, and input resumes the completed one.
    #[tokio::test]
    async fn an_interrupted_tree_leaves_its_finished_children_restartable() {
        for reopened in [false, true] {
            let TestRuntime {
                root, jobs, agent, ..
            } = TestRuntime::on_disk().await;
            let script = jobs
                .test_running(&agent, crate::tests::job_spec("script"))
                .await;
            let script = script.into_test_id();
            let launch = async || {
                let spec = child(script, "agent");
                jobs.test_agent(&agent, spec, resumes())
                    .await
                    .0
                    .into_test_id()
            };
            let (failed, completed, running) = (launch().await, launch().await, launch().await);
            let error = ToolError::failed("the child's model request failed");
            jobs.finish(failed, error.into()).await.unwrap();
            jobs.test_reply(completed, "done").await;
            let mut observation = jobs.store().observe();
            jobs.cancel_all(&agent, CancelScope::Outcome).await;
            for id in [script, running] {
                assert_eq!(cancelled(&jobs, id).await, JobState::Cancelled);
            }
            while let Ok(update) = observation.updates.try_recv() {
                observation.snapshot.apply(update);
            }
            let shown = observation.snapshot.jobs[&failed].clone();
            assert_eq!(shown, jobs.snapshot(failed).await.unwrap());
            let jobs = match reopened {
                true => reopen(jobs, root.path()).await,
                false => jobs,
            };
            assert_eq!(jobs.snapshot(failed).await.unwrap(), shown);
            assert!(shown.retryable());
            for id in [failed, completed] {
                jobs.test_resume_with(id, resumes());
            }
            assert_eq!(continued(&jobs).await, [failed]);
            jobs.send(completed, json!("again")).await.unwrap();
            for id in [failed, completed] {
                assert_eq!(answered(&jobs, id).await, JobState::Completed);
            }
        }
    }

    /// A cancel by tool call is journaled, so no continue restarts what it
    /// cancelled, live or reopened, but input still resumes each cancelled agent;
    /// not a cancelled script. Resumed, an agent is an ordinary one again: once
    /// interrupted, a continue restarts it, live or reopened.
    #[tokio::test]
    async fn a_cancelled_agent_restarts_only_when_sent_input() {
        for reopened in [false, true] {
            let TestRuntime {
                root, jobs, agent, ..
            } = TestRuntime::on_disk().await;
            let spec = JobSpec {
                accepts_input: true,
                role: JobRole::Script,
                ..crate::tests::job_spec("script")
            };
            let script = jobs.test_running(&agent, spec).await.into_test_id();
            let launch = async |parent| {
                let spec = JobSpec {
                    parent,
                    ..crate::tests::job_spec("agent")
                };
                jobs.test_agent(&agent, spec, resumes())
                    .await
                    .0
                    .into_test_id()
            };
            let (running, failed) = (launch(None).await, launch(None).await);
            let (under, running_under) = (launch(Some(script)).await, launch(Some(script)).await);
            for id in [failed, under] {
                jobs.finish(id, ToolError::failed("failed").into())
                    .await
                    .unwrap();
            }
            for id in [running, failed, script] {
                jobs.cancel(id).await.unwrap();
            }
            for id in [running, script, running_under] {
                assert_eq!(cancelled(&jobs, id).await, JobState::Cancelled);
            }
            let agents = [running, failed, under, running_under];
            let reopening = async |jobs: JobManager| {
                if !reopened {
                    return jobs;
                }
                let jobs = reopen(jobs, root.path()).await;
                for id in agents {
                    jobs.test_resume_with(id, resumes());
                }
                jobs
            };
            let jobs = reopening(jobs).await;
            for id in agents {
                assert!(!jobs.snapshot(id).await.unwrap().retryable());
            }
            assert_eq!(continued(&jobs).await, []);
            assert_matches!(
                jobs.send(script, json!("again")).await,
                Err(JobError::InputUnavailable {
                    reason: InputUnavailableReason::State(JobState::Cancelled),
                    ..
                })
            );
            for id in agents {
                jobs.send(id, json!("again")).await.unwrap();
                jobs.finish(id, ToolError::interrupted().into())
                    .await
                    .unwrap();
            }
            let jobs = reopening(jobs).await;
            assert_eq!(continued(&jobs).await, agents);
            for id in agents {
                assert_eq!(answered(&jobs, id).await, JobState::Completed);
            }
        }
    }

    /// A request to cancel reaches a child whose failure is on its way: claimed
    /// before the request and published after it, the failure stands as published
    /// and no continue restarts the child, live or reopened, while input still
    /// resumes it.
    #[tokio::test]
    async fn a_failure_published_after_its_cancellation_was_requested_is_not_continued() {
        for reopened in [false, true] {
            let TestRuntime {
                root, jobs, agent, ..
            } = TestRuntime::on_disk().await;
            let spec = JobSpec {
                role: JobRole::Script,
                ..crate::tests::job_spec("script")
            };
            let script = jobs.test_running(&agent, spec).await.into_test_id();
            let launched = jobs.test_agent(&agent, child(script, "agent"), resumes());
            let id = launched.await.0.into_test_id();
            let claim = jobs.claim(jobs.run(id).await, JobEnd::Failed).await;
            let claim = claim.ok().expect("nothing else finishes it");
            jobs.cancel(script).await.unwrap();
            let failure = ToolError::failed("the child's model request failed");
            jobs.publish_claimed(claim, failure.into()).await;
            assert_eq!(cancelled(&jobs, script).await, JobState::Cancelled);
            let jobs = match reopened {
                true => {
                    let jobs = reopen(jobs, root.path()).await;
                    jobs.test_resume_with(id, resumes());
                    jobs
                }
                false => jobs,
            };
            let published = jobs.snapshot(id).await.unwrap();
            assert_eq!(published.state, JobState::Failed);
            assert!(!published.retryable());
            assert_eq!(continued(&jobs).await, []);
            jobs.send(id, json!("again")).await.unwrap();
            assert_eq!(answered(&jobs, id).await, JobState::Completed);
        }
    }

    /// A cancel of an agent, running or interrupted, is recorded at once: a process
    /// that stops before the cancellation settles leaves a journal whose reopened
    /// session does not restart the agent on a continue, while input still resumes
    /// it.
    #[tokio::test]
    async fn a_cancelled_agent_stays_cancelled_though_the_process_stops_first() {
        for interrupted in [false, true] {
            let TestRuntime {
                root, jobs, agent, ..
            } = TestRuntime::on_disk().await;
            let spec = crate::tests::job_spec("agent");
            let (lease, child) = jobs.test_agent(&agent, spec, resumes()).await;
            let id = lease.into_test_id();
            if interrupted {
                jobs.finish(id, ToolError::interrupted().into())
                    .await
                    .unwrap();
            }
            let unsettled =
                move |state: &mut CoreState| crate::job::tests::hold_finish(state, &child, true);
            jobs.store().live(unsettled).await;
            jobs.cancel(id).await.unwrap();
            // Everything it runs stops where it stands, as a process exit leaves it.
            jobs.supervisor().stop();
            let jobs = reopen(jobs, root.path()).await;
            let reopened = jobs.snapshot(id).await.unwrap();
            assert_eq!(reopened.state, JobState::Interrupted);
            assert!(!reopened.retryable());
            jobs.test_resume_with(id, resumes());
            assert_eq!(continued(&jobs).await, []);
            jobs.send(id, json!("again")).await.unwrap();
            assert_eq!(answered(&jobs, id).await, JobState::Completed);
        }
    }
}
