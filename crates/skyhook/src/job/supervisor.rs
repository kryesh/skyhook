//! Consuming startup obligations and one completion owner for every worker.

use std::{future::Future, marker::PhantomData};

use tokio::{
    sync::oneshot,
    task::{AbortHandle, JoinHandle},
};

use super::{Attached, CancellationToken, Changes, JobError, JobId, JobManager, JobOutcome, Run};
use crate::tool::ToolError;
use skyhook_display::job::JobTransition;

/// The stages a job lease passes through before its worker starts.
pub mod stage {
    /// A new lease, before checking for cancellation inherited or since requested.
    pub struct Created;
    /// Pending approval; running comes next.
    pub struct Pending;
    /// Approved and running; a worker may be attached.
    pub struct Running;
}

/// A fresh job's start-or-fail obligation, typed by how far its startup has
/// progressed. Dropping it cancels the job and leaves finalization to the manager.
#[must_use = "a job lease must be started or failed"]
pub struct JobLease<S = stage::Created> {
    input: super::Mailbox,
    worker: JobWorker,
    stage: PhantomData<S>,
}

impl<S> JobLease<S> {
    pub fn id(&self) -> JobId {
        self.worker.run.0
    }

    /// The lease of invocation `run`, at stage `S`: a new job's first, or a
    /// restarted one's.
    pub(super) fn new(
        jobs: JobManager,
        run: Run,
        cancellation: CancellationToken,
        input: super::Mailbox,
    ) -> Self {
        Self {
            input,
            worker: JobWorker::new(jobs, run, cancellation),
            stage: PhantomData,
        }
    }

    pub(crate) fn cancellation_token(&self) -> CancellationToken {
        self.worker.owned().1.clone()
    }

    pub(crate) async fn fail(self, outcome: JobOutcome) {
        self.worker.fail(outcome).await;
    }

    pub(crate) async fn cancel_before_start(self) -> JobId {
        let job = self.id();
        self.fail(ToolError::cancelled_before_start().into()).await;
        job
    }

    fn into_stage<N>(self) -> JobLease<N> {
        JobLease {
            input: self.input,
            worker: self.worker,
            stage: PhantomData,
        }
    }

    /// Journal the next startup transition, with what the invocation it starts may
    /// change; a job cancelled meanwhile is terminal.
    async fn advance<N>(
        self,
        transition: JobTransition,
        changes: Option<Changes>,
    ) -> Result<JobLease<N>, JobError> {
        let jobs = &self.worker.owned().0;
        jobs.advance(self.id(), transition, changes).await?;
        Ok(self.into_stage())
    }
}

impl JobLease<stage::Created> {
    /// Take the pending job for approval, or settle it if already cancelled.
    /// Creation journaled the pending transition unless it inherited cancellation.
    pub async fn pending(self) -> Result<JobLease<stage::Pending>, JobError> {
        if self.worker.owned().1.is_cancelled() {
            return Err(JobError::AlreadyTerminal(self.cancel_before_start().await));
        }
        Ok(self.into_stage())
    }
}

impl JobLease<stage::Pending> {
    /// Running, its invocation launched to change `changes`, journaled together.
    pub(crate) async fn run(
        self,
        changes: Option<Changes>,
    ) -> Result<JobLease<stage::Running>, JobError> {
        self.advance(JobTransition::Running, changes).await
    }
}

impl JobLease<stage::Running> {
    /// Pending again before the work starts.
    pub(crate) async fn reapprove(self) -> Result<JobLease<stage::Pending>, JobError> {
        self.advance(JobTransition::Pending, None).await
    }

    /// Journal that its invocation may change `changes` instead of what it was
    /// journaled launching to change, where they differ: as its target resolved the
    /// paths it ran with as it spelled them. None leaves what was journaled.
    pub(crate) async fn changing(self, changes: Option<Changes>) -> Result<Self, JobError> {
        let Some(changes) = changes else {
            return Ok(self);
        };
        self.worker
            .owned()
            .0
            .changing(self.worker.run, changes)
            .await?;
        Ok(self)
    }

    /// The job's input mailbox and the authority to run its worker.
    pub(crate) fn split(self) -> (super::Mailbox, JobWorker) {
        (self.input, self.worker)
    }
}

/// The only authority to supervise and finalize this invocation. Consuming it
/// hands completion to the caller; dropping it first cancels the job.
pub(crate) struct JobWorker {
    run: Run,
    /// Present until completion is handed on by `into_owned` or cancelled by `Drop`.
    owned: Option<(JobManager, CancellationToken)>,
}

impl JobWorker {
    pub(super) fn new(jobs: JobManager, run: Run, cancellation: CancellationToken) -> Self {
        Self {
            run,
            owned: Some((jobs, cancellation)),
        }
    }

    fn owned(&self) -> &(JobManager, CancellationToken) {
        self.owned
            .as_ref()
            .expect("a worker owns its job until completion is handed on")
    }

    fn into_owned(mut self) -> (JobManager, CancellationToken) {
        self.owned
            .take()
            .expect("a worker owns its job until completion is handed on")
    }

    pub(crate) async fn fail(self, outcome: JobOutcome) {
        let run = self.run;
        let (jobs, _) = self.into_owned();
        // The caller may disappear at the next await, but completion may not.
        let _ = spawn_completion(jobs, run, async move { outcome }).await;
    }

    /// Start invocation `run`'s worker, attached to it in core order: refused
    /// once that invocation has ended or a later one runs, and then the worker
    /// never starts its body. The finish that commits aborts what its invocation
    /// attached, so in either order no worker outlives its invocation.
    pub(crate) fn launch<F>(self, future: F, panic_message: &'static str)
    where
        F: Future<Output: Into<JobOutcome> + Send> + Send + 'static,
    {
        let run @ Run(id, invocation) = self.run;
        let (jobs, _) = self.into_owned();
        let (attach, attached) = oneshot::channel();
        let worker = WorkerGuard(jobs.inner.supervisor.spawn(async move {
            attached.await.ok()?;
            Some(future.await)
        }));
        let abort = worker.abort_handle();
        // A refused attach drops `attach`, ending the worker before its body.
        jobs.inner.store.enqueue(move |state| {
            let attached = state.jobs.modify(id, |entry, _| {
                let running = entry.invocation == invocation && entry.end().is_none();
                let handles = entry.live.handles.as_mut().filter(|_| running)?;
                handles.attached = Some(Attached { invocation, abort });
                Some(())
            });
            if attached.flatten().is_some() {
                let _ = attach.send(());
            }
        });
        // No suspension point between relinquishing the permit and supervising.
        spawn_completion(jobs, run, async move {
            match worker.join().await.map(Option::flatten) {
                Ok(Some(outcome)) => outcome.into(),
                Ok(None) => ToolError::cancelled().into(),
                Err(error) if error.is_cancelled() => ToolError::cancelled().into(),
                Err(_) => ToolError::failed(panic_message).into(),
            }
        });
    }
}

impl Drop for JobWorker {
    fn drop(&mut self) {
        let Some((jobs, cancellation)) = self.owned.take() else {
            return;
        };
        cancellation.cancel();
        // Outside a running runtime only cancellation is possible; replay recovers.
        if tokio::runtime::Handle::try_current().is_ok() {
            spawn_completion(jobs, self.run, async { ToolError::cancelled().into() });
        }
    }
}

/// Spawn the manager-owned completion task of an invocation.
pub(super) fn spawn_completion(
    jobs: JobManager,
    run: Run,
    outcome: impl Future<Output = JobOutcome> + Send + 'static,
) -> JoinHandle<Option<()>> {
    jobs.clone()
        .inner
        .supervisor
        .spawn(async move { jobs.settle(run, outcome.await).await })
}

/// Every task a session runs, under one root token: workers and their
/// completions, cancellation watchdogs and agent loops. Cancelling the root
/// stops them all.
#[derive(Clone)]
pub(crate) struct Supervisor {
    tasks: tokio_util::task::TaskTracker,
    root: CancellationToken,
}

impl Supervisor {
    pub(crate) fn new(root: CancellationToken) -> Self {
        let tasks = tokio_util::task::TaskTracker::new();
        Self { tasks, root }
    }

    /// Run `task` until it ends, or until the root's cancellation drops it where
    /// it stands, as a crash would.
    pub(crate) fn spawn<T: Send + 'static>(
        &self,
        task: impl Future<Output = T> + Send + 'static,
    ) -> JoinHandle<Option<T>> {
        self.tasks
            .spawn(self.root.clone().run_until_cancelled_owned(task))
    }

    /// Run blocking `task` on `runtime` to its end, which draining waits for.
    pub(crate) fn spawn_blocking(
        &self,
        task: impl FnOnce() + Send + 'static,
        runtime: &tokio::runtime::Handle,
    ) -> JoinHandle<()> {
        self.tasks.spawn_blocking_on(task, runtime)
    }

    /// A token the root's cancellation cancels.
    pub(crate) fn token(&self) -> CancellationToken {
        self.root.child_token()
    }

    pub(crate) fn stop(&self) {
        self.root.cancel();
    }

    /// Wait for every task spawned so far, and those they spawn, to end.
    pub(crate) async fn drain(&self) {
        self.tasks.close();
        self.tasks.wait().await;
        self.tasks.reopen();
    }
}

/// Aborts a spawned worker if startup fails or is cancelled before supervision.
struct WorkerGuard<T>(JoinHandle<T>);

impl<T> WorkerGuard<T> {
    fn abort_handle(&self) -> AbortHandle {
        self.0.abort_handle()
    }

    async fn join(mut self) -> Result<T, tokio::task::JoinError> {
        (&mut self.0).await
    }
}

impl<T> Drop for WorkerGuard<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        job::{JobError, JobId, JobManager},
        tool::ToolOutput,
    };
    use skyhook_display::job::JobState;
    use skyhook_display::tool::policy::CapabilitySet;

    impl<S> JobLease<S> {
        /// Fixtures that only need the job's id hand it an idle owner: cancellation
        /// finalizes it, and finishing it from outside releases the owner.
        pub(crate) fn into_test_id(self) -> JobId {
            let run = self.worker.run;
            let (jobs, cancellation) = self.worker.into_owned();
            jobs.clone().inner.supervisor.spawn(async move {
                let finished = move |state: &crate::session::CoreState| {
                    let entry = state.jobs.get(run.0);
                    (entry.is_none_or(|entry| entry.end().is_some())).then_some(())
                };
                let finished = (jobs.inner.store).until(crate::session::Wait::on(
                    [crate::session::Key::Job(run.0)],
                    finished,
                ));
                tokio::select! {
                    () = cancellation.cancelled() => {
                        jobs.settle(run, ToolError::cancelled().into()).await;
                    }
                    _ = finished => {}
                }
            });
            run.0
        }
    }

    impl JobLease<stage::Created> {
        /// Approve and run, for fixtures that start work without a policy.
        pub(crate) async fn test_run(self) -> JobLease<stage::Running> {
            self.pending().await.unwrap().run(None).await.unwrap()
        }
    }

    async fn leased(tool: &str) -> (tempfile::TempDir, JobManager, JobLease, JobId) {
        let (root, jobs, agent) = crate::job::tests::runtime().await;
        let lease = jobs
            .create(&agent, crate::tests::job_spec(tool))
            .await
            .unwrap();
        let id = lease.id();
        (root, jobs, lease, id)
    }

    async fn state(jobs: &JobManager, id: JobId) -> JobState {
        jobs.snapshot(id).await.unwrap().state
    }

    /// Every startup obligation is consumed exactly once: abandonment at any
    /// stage cancels, explicit failure and supervised panics fail, and a job
    /// can neither advance once finished nor keep a worker running, whichever
    /// of its finish and its worker's attachment comes first.
    #[tokio::test]
    async fn startup_obligations_settle_through_the_drained_owner() {
        for (tool, expected, error) in [
            ("cancelled", JobState::Cancelled, None),
            ("abandoned", JobState::Cancelled, None),
            ("abandoned-running", JobState::Cancelled, None),
            ("rejected", JobState::Failed, Some("startup rejected")),
            ("panic", JobState::Failed, Some("tool handler panicked")),
            ("terminal", JobState::Completed, None),
            ("terminal-running", JobState::Completed, None),
            ("finished-running", JobState::Completed, None),
        ] {
            let (_root, jobs, lease, id) = leased(tool).await;
            let cancellation = lease.cancellation_token();
            match tool {
                "cancelled" => {
                    cancellation.cancel();
                    let pending = lease.pending().await;
                    assert!(matches!(pending, Err(JobError::AlreadyTerminal(job)) if job == id));
                }
                "abandoned" => drop(lease),
                "abandoned-running" => drop(lease.test_run().await),
                "rejected" => {
                    lease
                        .fail(ToolError::failed("startup rejected").into())
                        .await
                }
                "panic" => {
                    let (_input, worker) = lease.test_run().await.split();
                    worker.launch(
                        async { panic!("handler panic") as JobOutcome },
                        "tool handler panicked",
                    );
                }
                "terminal" => {
                    let lease = lease.pending().await.unwrap();
                    jobs.test_finish(id, serde_json::json!(42)).await;
                    // A startup step never restarts what finished underneath it.
                    let running = lease.run(None).await;
                    assert!(matches!(running, Err(JobError::AlreadyTerminal(_))));
                }
                "terminal-running" => {
                    let (_input, worker) = lease.test_run().await.split();
                    jobs.test_finish(id, serde_json::json!(42)).await;
                    worker.launch(
                        std::future::pending::<JobOutcome>(),
                        "tool handler panicked",
                    );
                }
                _ => {
                    let (_input, worker) = lease.test_run().await.split();
                    worker.launch(
                        std::future::pending::<JobOutcome>(),
                        "tool handler panicked",
                    );
                    jobs.test_finish(id, serde_json::json!(42)).await;
                }
            }
            crate::tests::bounded(jobs.supervisor().drain()).await;
            let result = jobs.snapshot(id).await.unwrap();
            assert_eq!(result.state, expected, "{tool}");
            if let Some(error) = error {
                assert!(
                    result
                        .rendered_error(&CapabilitySet::default())
                        .is_some_and(|message| message.contains(error))
                );
            }
            if tool == "cancelled" {
                let diagnostic = result.diagnostic.as_ref().unwrap();
                assert_eq!(
                    diagnostic.context.effects,
                    skyhook_base::failure::Effects::NotStarted
                );
            }
            if tool == "rejected" {
                assert!(!cancellation.is_cancelled());
            }
            if tool == "panic" {
                let diagnostic = result.diagnostic.as_ref().unwrap();
                let execute = skyhook_base::failure::Operation::Execute;
                assert_eq!(diagnostic.context.operation, execute);
            }
            if tool.starts_with("abandoned") {
                assert_eq!(state(&jobs.test_replay(), id).await, expected);
            }
        }
    }

    #[tokio::test]
    async fn supervisor_drain_waits_for_worker_and_finalization() {
        let (_root, jobs, lease, id) = leased("supervised").await;
        let (_input, worker) = lease.test_run().await.split();
        let (release, released) = oneshot::channel();
        let work = async move {
            released.await.unwrap();
            Ok(ToolOutput::new(serde_json::json!({"done": true})))
        };
        worker.launch(work, "tool handler panicked");
        let drain = jobs.supervisor().drain();
        tokio::pin!(drain);
        assert!(futures_util::poll!(&mut drain).is_pending());
        release.send(()).unwrap();
        crate::tests::bounded(drain).await;
        assert_eq!(state(&jobs, id).await, JobState::Completed);
    }
}
