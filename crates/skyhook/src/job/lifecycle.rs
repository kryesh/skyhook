//! Job creation, state transitions, and terminal result supervision.

use super::*;
use skyhook_base::failure::Failure;
use skyhook_base::failure::{Operation, Subject};
use skyhook_tools::diagnostic::{FailureSite, PartialContext};
use skyhook_worker::fs::spill::SpillError;

/// Proof of a claim on invocation `0`'s finish. Only an outcome applying ends
/// it, never a drop, so its holder runs to the end as a completion owner does.
/// Once a later invocation runs, nothing it holds applies to that one.
pub(super) struct FinishClaim(Run);

impl FinishClaim {
    /// Hold the finish of `run`, which `claimable` just admitted.
    fn hold(state: &mut CoreState, run: Run) -> Self {
        state
            .jobs
            .modify(run.0, |entry, _| entry.live.finishing = true);
        Self(run)
    }
}

pub(super) enum Unclaimed {
    /// Another finish holds the claim; the phase it leaves may still admit this end.
    InFlight,
    /// No such job, a later invocation runs, or its phase admits no such end.
    Ended,
}

impl JobManager {
    /// Create a job for each of `specs`' agents, in one commit, in order, with
    /// contiguous ids: all of them, each with its lease, or none. Each is pending
    /// as it is created, except one created under a cancelled parent: it stays
    /// queued, cancelled with its parent, and its lease only fails.
    pub(crate) async fn create_all(
        &self,
        specs: Vec<(AgentId, JobSpec)>,
    ) -> Result<Vec<JobLease>, JobError> {
        let manager = self.clone();
        let parents: Vec<_> = specs.iter().filter_map(|(_, spec)| spec.parent).collect();
        self.inner
            .store
            .commit_on::<_, JobError>(parents, Command::Start, move |state| {
                let mut created = Vec::with_capacity(specs.len());
                let mut journaled = Vec::with_capacity(2 * specs.len());
                let mut starts = Vec::with_capacity(specs.len());
                for (job, (agent, spec)) in state.jobs.next_ids(specs.len()).zip(specs) {
                    let parent = spec.parent.map(|id| state.job(id)).transpose()?;
                    // Only a busy turn makes calls.
                    if spec.origin.is_some() && !state.agents.busy(&agent) {
                        return Err(JobError::Interrupted);
                    }
                    let cancelled = parent.is_some_and(JobFacts::cancel_requested);
                    created.push((job, spec.parent, cancelled));
                    let next = if !cancelled {
                        Some(JobChange::Advance(JobTransition::Pending).event(job))
                    } else if parent.is_some_and(JobFacts::cancel_recorded)
                        && spec.role == JobRole::Agent
                        && spec.accepts_input
                    {
                        // A crash before its cancelled end must not let `continue`
                        // launch a call that inherited an explicit cancellation.
                        Some(SessionEvent::JobCancelRequested { job })
                    } else {
                        None
                    };
                    let spec = Arc::new(spec);
                    journaled.push((agent.clone(), SessionEvent::JobCreated { job, spec }));
                    if let Some(event) = next {
                        starts.push((agent, event));
                    }
                }
                // Observers see every sibling before the first pending transition.
                journaled.extend(starts);
                // A caller that gives up drops a lease wherever it lands, which
                // cancels its job.
                Ok(Plan::new(journaled, move |state, _| {
                    let lease = |(id, parent, cancelled): (JobId, Option<JobId>, bool)| {
                        let cancellation = manager.token_under(&state.jobs, parent);
                        let input = state
                            .jobs
                            .modify(id, |entry, _| entry.live.start(cancellation.clone(), None))
                            .expect("a newly created job is held");
                        if cancelled {
                            manager.cancel_trees(state, vec![id], CancelScope::Outcome);
                        }
                        let run = Run(id, Invocation::default());
                        JobLease::new(manager.clone(), run, cancellation, input)
                    };
                    created.into_iter().map(lease).collect()
                }))
            })
            .await
    }

    /// A new token under `parent`'s while it can still run and is not cancelled,
    /// or the session root's: a cancellation ends work under it, not what a
    /// restart runs later.
    pub(super) fn token_under(&self, jobs: &Jobs, parent: Option<JobId>) -> CancellationToken {
        let parent = parent.and_then(|parent| jobs.get(parent)?.live.handles.as_ref());
        let parent = parent.filter(|parent| !parent.cancellation.is_cancelled());
        match parent {
            Some(parent) => parent.cancellation.child_token(),
            None => self.inner.supervisor.token(),
        }
    }

    /// A lease's startup transition, with what the invocation it starts launches to
    /// change. Its stage guarantees the order, so the only phase that refuses is a job
    /// finished underneath it.
    pub(super) async fn advance(
        &self,
        id: JobId,
        state: JobTransition,
        changes: Option<Changes>,
    ) -> Result<(), JobError> {
        let change = JobChange::Advance(state);
        let changed = move |state: &CoreState| {
            let entry = state.job(id)?;
            (entry.steps(change.step()).ok()).ok_or(JobError::AlreadyTerminal(id))?;
            let launched = changes.map(|changes| changes.event(id));
            let journaled = std::iter::once(change.event(id)).chain(launched);
            let journaled = journaled.map(|event| (entry.agent.clone(), event));
            Ok(Plan::new(journaled.collect(), |_, _| ()))
        };
        self.inner
            .store
            .commit_on([id], Command::Journal, changed)
            .await
    }

    /// Journal that invocation `run` may change `changes`, unless the journal holds that
    /// of it already; refused once it has ended.
    pub(super) async fn changing(&self, run: Run, changes: Changes) -> Result<(), JobError> {
        let Run(id, invocation) = run;
        let changed = move |state: &CoreState| {
            let entry = state.job(id)?;
            let running = entry.invocation == invocation && entry.end().is_none();
            running.then_some(()).ok_or(JobError::AlreadyTerminal(id))?;
            let held = entry.changing.as_ref().map(|changing| &changing.changes);
            let journaled =
                (held != Some(&changes)).then(|| (entry.agent.clone(), changes.event(id)));
            Ok(Plan::new(journaled.into_iter().collect(), |_, _| ()))
        };
        self.inner
            .store
            .commit_on([id], Command::Journal, changed)
            .await
    }

    /// Publish the outcome of invocation `run` as its completion owner, once no
    /// other finish is in flight. A phase that then admits no such end, or a later
    /// invocation, keeps its outcome. Nothing races the claim it takes: only a
    /// closing session's abort abandons it.
    pub(super) async fn settle(&self, run: Run, outcome: JobOutcome) {
        let end = outcome.end();
        let decide = move |state: &CoreState| match claimable(state, run, end) {
            Err(Unclaimed::InFlight) => None,
            claimable => Some(claimable),
        };
        let take = move |state: &mut CoreState, claimable: Result<(), Unclaimed>| {
            claimable.map(|()| FinishClaim::hold(state, run))
        };
        let claimed = Wait::taking([Key::Job(run.0)], decide, take);
        if let Ok(Ok(claim)) = self.inner.store.until(claimed).await {
            self.publish_claimed(claim, outcome).await;
        }
    }

    /// Publish `outcome` as the finish `claim` holds. One the journal refuses
    /// leaves the job as the journal does.
    pub(super) async fn publish_claimed(&self, claim: FinishClaim, outcome: JobOutcome) {
        let FinishClaim(Run(id, _)) = claim;
        if self.publish(&claim, outcome).await.is_err() {
            let released = move |state: &mut CoreState| {
                state
                    .jobs
                    .modify(id, |entry, _| entry.live.finishing = false);
            };
            self.inner.store.live(released).await;
        }
    }

    /// Journal the finish `claim` holds with `outcome`'s output, and the
    /// acknowledgement of what the job read, refused once a later invocation
    /// runs. An output the session host's spill directory cannot keep fails the job,
    /// with nothing saved; one that cannot be prepared otherwise stops the session.
    ///
    /// A foreground child's completed result saves the replies queued for its
    /// call, and its finish drops them from the queue. The finish applies after
    /// every record before it, so it journals only while the replies queued are
    /// those its prepared output saves; a reply committed since makes it prepare
    /// the output again. Replies after the finish stay queued for delivery.
    async fn publish(&self, claim: &FinishClaim, mut outcome: JobOutcome) -> Result<(), JobError> {
        let FinishClaim(run @ Run(id, _)) = *claim;
        let sources = |replies: Vec<&Queued>| -> Vec<MessageSeq> {
            replies.iter().map(|queued| queued.reply.message).collect()
        };
        loop {
            let end = outcome.end();
            let saved = self.entry(id, |entry| {
                let replies = entry.saved_replies(end)?;
                let carried = replies.iter().map(|queued| queued.child_reply()).collect();
                Some((sources(replies), carried))
            });
            let (saved, attempt, carried, again) = match saved.await? {
                Some((saved, carried)) => (Some(saved), outcome.clone(), carried, Some(outcome)),
                None => (None, outcome, Vec::new(), None),
            };
            let (finish, output) = match self.finished(run, attempt, carried).await? {
                Ok(finished) => finished,
                Err(diagnostic) => {
                    let output = None;
                    outcome = JobOutcome::Failed { diagnostic, output };
                    continue;
                }
            };
            let finished = move |state: &CoreState| {
                let entry = state.jobs.get(id).ok_or(JobError::Unknown(id))?;
                (entry.ends(run, end).then_some(())).ok_or(JobError::AlreadyTerminal(id))?;
                let current = entry.saved_replies(end).map(sources);
                (current == saved).then_some(()).ok_or(JobError::Stale)?;
                let mut journaled = vec![(entry.agent.clone(), finish.event(id))];
                let changed = entry.changed(id, &finish);
                journaled.extend(changed.map(|changed| (entry.agent.clone(), changed)));
                // An ask ending leaves the question it asked answered.
                let unasked = state.jobs.unasked(id);
                journaled.extend(unasked.as_ref().and_then(Unasked::event));
                journaled.extend(Delivery::claims(entry.live.reads.clone(), state));
                let acknowledged = Plan::new(journaled, move |state, _| {
                    state.jobs.unread(id);
                    if let Some(unasked) = unasked {
                        unasked.apply(state);
                    }
                    woken(state, id)
                });
                Ok(acknowledged.saving(output))
            };
            match (
                self.inner.store.commit(Command::Journal, finished).await,
                again,
            ) {
                (Err(JobError::Stale), Some(again)) => outcome = again,
                (published, _) => return published,
            }
        }
    }

    /// The finish that ends invocation `run` with `outcome`, with the output it
    /// saves unless an earlier finish of the run saved one; refused unless that
    /// invocation is current and its phase admits the end. A child's reply saves
    /// `carried` before it. The output is prepared here, off the core: one the session
    /// host's spill directory could not keep is why the run fails instead.
    pub(super) async fn finished(
        &self,
        run: Run,
        outcome: JobOutcome,
        carried: Vec<ChildReply>,
    ) -> Result<Result<(Box<Finished>, Option<Prepared>), PartialDiagnostic>, JobError> {
        let Run(id, invocation) = run;
        let end = outcome.end();
        let inspection = matches!(outcome, JobOutcome::Completed(Completion::Inspection(_)));
        let (output, mut diagnostic) = match outcome {
            JobOutcome::Completed(completion) => (Some(completion.saved(carried)), None),
            JobOutcome::NoResult => (None, None),
            JobOutcome::Failed { diagnostic, output } => (output, Some(diagnostic)),
        };
        // A job that completes without a result left nothing unfinished.
        let capture_complete = output.as_ref().map_or(end == JobEnd::Completed, |output| {
            output.streams == skyhook_tools::output::StreamEnd::Finished
        });
        let has_result = output.is_some();
        let skyhook_tools::output::Output {
            value,
            images,
            captures,
            presented,
            ..
        } = output.unwrap_or_default();
        let output = has_result.then_some(value);
        let (previous, schema, tool) = self
            .entry(id, |entry| {
                let schema = entry
                    .spec
                    .output_schema
                    .clone()
                    .unwrap_or_else(|| Arc::new(Value::Bool(true)));
                let tool = entry.spec.tool.clone();
                (entry.ends(run, end)).then(|| (entry.finished().cloned(), schema, tool))
            })
            .await?
            .ok_or(JobError::AlreadyTerminal(id))?;
        let outcome = (output.as_ref())
            .and_then(|result| skyhook_display::tool::hints::outcome(&tool, result));
        let mut finished = Box::new(Finished {
            end,
            images,
            diagnostic: None,
            outcome,
        });
        let rows = if let Some(previous) = previous {
            // Cancelling an interruption ends resumability, not its published
            // output, which stays as it was saved.
            if let Some(interrupted) = previous.diagnostic {
                diagnostic = diagnostic.map(|d| d.or(interrupted.context.into()));
            }
            finished.images = previous.images;
            finished.outcome = previous.outcome;
            None
        } else {
            let saved = self.run_output(id, invocation);
            // Captures have independent pointer/type metadata. A failed tool need not
            // produce a result, and unfinished JSON captures are not valid result trees.
            let product = crate::session::Product {
                result: output,
                captures_complete: capture_complete,
                inspection,
            };
            let prepare =
                move || output::prepare_completed(&saved, &schema, product, captures, presented);
            let prepared = self.store().reads().hold(prepare).await;
            if let Err(error) = &prepared
                && let Some(spill) = SpillError::of(error)
            {
                let unkept = Failure::at(Operation::Save, Subject::None, spill.fault());
                let unkept = PartialDiagnostic::from(unkept);
                let host = PartialContext::default().at(FailureSite::Host);
                return Ok(Err(unkept.or(host)));
            }
            Some(prepared.map_err(SessionError::Io))
        };
        finished.diagnostic = diagnostic.map(PartialDiagnostic::resolve);
        Ok(Ok((finished, rows)))
    }
}

/// Wake job `id`'s owner if what changed it leaves it something to deliver:
/// the one rule for every change that can make an outcome, a question or a
/// reply pending. A wake only opens its owner's coalescing window.
pub(crate) fn woken(state: &mut CoreState, id: JobId) {
    let pending = (state.jobs.get(id)).filter(|entry| entry.has_pending());
    if let Some(owner) = pending.map(|entry| entry.agent.clone()) {
        state.agents.wake(&owner);
    }
}

/// Whether the finish of `run` with `end` may be claimed now.
fn claimable(state: &CoreState, run: Run, end: JobEnd) -> Result<(), Unclaimed> {
    let entry = state.jobs.get(run.0).ok_or(Unclaimed::Ended)?;
    entry.ends(run, end).then_some(()).ok_or(Unclaimed::Ended)?;
    (!entry.live.finishing)
        .then_some(())
        .ok_or(Unclaimed::InFlight)
}

/// Claim the finish of `run` with `end` before any output is saved, unless
/// another finish holds it.
pub(super) fn claim(
    state: &mut CoreState,
    run: Run,
    end: JobEnd,
) -> Result<FinishClaim, Unclaimed> {
    claimable(state, run, end).map(|()| FinishClaim::hold(state, run))
}

#[cfg(test)]
mod tests {
    use super::*;

    impl JobManager {
        /// Claim the finish of `run` with `end` before any output is saved.
        pub(in crate::job) async fn claim(
            &self,
            run: Run,
            end: JobEnd,
        ) -> Result<FinishClaim, Unclaimed> {
            self.inner
                .store
                .live(move |state| claim(state, run, end))
                .await
        }

        /// Finish a job's current invocation, unless another finish holds its claim.
        pub(crate) async fn finish(&self, id: JobId, outcome: JobOutcome) -> Result<(), JobError> {
            let claim = self.claim(self.run(id).await, outcome.end()).await;
            let claim = claim.map_err(|_| JobError::AlreadyTerminal(id))?;
            self.publish(&claim, outcome).await
        }

        /// Job `id`'s current invocation.
        pub(in crate::job) async fn run(&self, id: JobId) -> Run {
            Run(id, self.entry(id, |entry| entry.invocation).await.unwrap())
        }
    }

    #[tokio::test]
    async fn create_refuses_an_unknown_parent() {
        let (_root, jobs, agent) = super::super::tests::runtime().await;
        let unknown = JobId::new(99).unwrap();
        let spec = JobSpec {
            parent: Some(unknown),
            ..crate::tests::job_spec("invalid-parent")
        };
        assert!(
            matches!(jobs.create(&agent, spec).await, Err(JobError::Unknown(id)) if id == unknown)
        );
    }

    /// A capture that cannot be admitted (invalid UTF-8 or unreadable) is
    /// published as incomplete; it never turns a completed job into a volatile,
    /// unjournaled failure.
    #[tokio::test]
    async fn invalid_or_unreadable_text_captures_still_journal_completion() {
        use skyhook_tools::output::CaptureKind;
        for unreadable in [false, true] {
            let (_root, jobs, agent) = super::super::tests::runtime().await;
            let id = jobs
                .test_create(&agent, crate::tests::job_spec("capture"))
                .await;
            let output = jobs.test_output(id).await;
            let field = "/result/stdout".parse().unwrap();
            let kind = CaptureKind::Text;
            let mut writer =
                crate::job::output::tests::StoredCapture::reserve(&output, &field, kind).unwrap();
            writer.append(b"partial \xff output").unwrap();
            let capture = writer.finish().unwrap();
            if unreadable {
                output.test_delete_capture(&capture);
            }
            let product = ToolOutput::new(serde_json::json!({"exit": {"code": 0}}))
                .with_captures(vec![capture]);
            jobs.test_complete(id, product).await;
            assert_eq!(jobs.snapshot(id).await.unwrap().state, JobState::Completed);
            let journaled = jobs.store().records().into_iter().any(|record| {
                matches!(
                    record.event,
                    SessionEvent::JobFinished { job, state: JobEnd::Completed, .. } if job == id
                )
            });
            assert!(journaled, "unreadable: {unreadable}");
            let replay = jobs.test_replay();
            let replayed = replay.test_snapshot(id).await.unwrap();
            assert_eq!(replayed.state, JobState::Completed);
            assert_eq!(
                replayed.output,
                Some(serde_json::json!({"exit": {"code": 0}}))
            );
        }
    }

    /// A finish prepares its output again once its first preparation is
    /// abandoned, as a stale finish retries: what that one staged does not
    /// stand in the way of the finish it publishes.
    #[tokio::test]
    async fn a_finish_prepared_again_publishes_over_an_abandoned_preparation() {
        let (_root, jobs, agent) = super::super::tests::runtime().await;
        let id = jobs
            .test_create(&agent, crate::tests::job_spec("large"))
            .await;
        let large = serde_json::json!({"text": "x".repeat(64 * 1024)});
        let outcome = || JobOutcome::Completed(crate::tool::ToolOutput::new(large.clone()).into());
        let (_, abandoned) = jobs
            .finished(jobs.run(id).await, outcome(), Vec::new())
            .await
            .unwrap()
            .unwrap();
        assert!(abandoned.is_some_and(|rows| rows.is_ok_and(|rows| !rows.staged.is_empty())));
        jobs.finish(id, outcome()).await.unwrap();
        let replayed = jobs.test_replay().test_snapshot(id).await.unwrap();
        assert_eq!(replayed.output, Some(large));
    }

    /// Racing finishes publish one outcome with its own output: the finish
    /// claim refuses the others before they save anything.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn racing_finishes_keep_the_output_of_the_outcome_that_commits() {
        let (_root, jobs, agent) = super::super::tests::runtime().await;
        let lease = jobs
            .test_running(&agent, crate::tests::job_spec("raced"))
            .await;
        let (id, run) = (lease.id(), jobs.run(lease.id()).await);
        let (_input, _worker) = lease.split();
        let completed = JobOutcome::Completed(ToolOutput::new(serde_json::json!("A")).into());
        let outcomes = [
            completed,
            ToolError::cancelled().into(),
            ToolError::interrupted().into(),
        ];
        let finishes = outcomes.map(|outcome| {
            super::super::supervisor::spawn_completion(jobs.clone(), run, async { outcome })
        });
        for finish in finishes {
            bounded(finish).await.unwrap();
        }
        // Unrequested, the cancellation never supersedes an interruption.
        let published = jobs.test_snapshot(id).await.unwrap();
        let output = match published.state {
            JobState::Completed => Some(serde_json::json!("A")),
            JobState::Cancelled | JobState::Interrupted => None,
            state => panic!("{state:?}"),
        };
        assert_eq!(published.output, output);
    }

    /// A watchdog that fires while an interruption is still saving its output
    /// settles its cancellation once that finish applies, so the drain ends.
    #[tokio::test]
    async fn a_cancellation_behind_an_in_flight_interruption_settles_after_it() {
        let (_root, jobs, agent) = super::super::tests::runtime().await;
        let lease = jobs
            .test_running(&agent, crate::tests::job_spec("interrupted"))
            .await;
        let id = lease.id();
        let (_input, _worker) = lease.split();
        let claim = jobs.claim(jobs.run(id).await, JobEnd::Interrupted).await;
        let claim = claim.unwrap_or_else(|_| panic!("a running job's finish is unclaimed"));
        // The watchdog aborts this past the grace, then settles the cancellation.
        let worker = tokio::spawn(std::future::pending::<()>());
        let (abort, invocation) = (worker.abort_handle(), jobs.run(id).await.1);
        jobs.store()
            .live(move |state| {
                state.jobs.modify(id, |entry, _| {
                    let attached = Attached { invocation, abort };
                    entry.live.handles.as_mut().unwrap().attached = Some(attached);
                })
            })
            .await;
        let (aborted, _) = crate::tests::expire(
            worker,
            async { jobs.cancel(id).await.unwrap() },
            crate::job::cancellation::CANCELLATION_GRACE,
        )
        .await;
        assert!(aborted.unwrap_err().is_cancelled());
        let interrupted = ToolError::interrupted().into();
        jobs.publish(&claim, interrupted).await.unwrap();
        bounded(jobs.cancel_and_drain()).await.unwrap();
        assert_eq!(jobs.snapshot(id).await.unwrap().state, JobState::Cancelled);
    }

    /// A finish bound to an earlier invocation never ends a later one: neither a
    /// settle that waited behind the interruption's claim nor the old worker's
    /// late completion ends the invocation owner input resumed, and no
    /// cancellation but a requested one ends the interruption before it.
    #[tokio::test]
    async fn finishes_of_an_earlier_invocation_leave_the_resumed_one_running() {
        let (_root, jobs, agent) = super::super::tests::runtime().await;
        let spec = JobSpec {
            accepts_input: true,
            role: JobRole::Agent,
            ..crate::tests::job_spec("resumed")
        };
        let lease = jobs.test_running(&agent, spec).await;
        let (id, run) = (lease.id(), jobs.run(lease.id()).await);
        let (_input, _worker) = lease.split();
        let handler: ResumeHandler = Arc::new(|_, input| {
            Box::pin(
                async move { Ok(ToolOutput::new(input.lock().await.recv().await.unwrap()).into()) },
            )
        });
        jobs.test_resume_with(id, handler);
        let stale = || JobOutcome::Completed(ToolOutput::new(serde_json::json!("stale")).into());
        let (release, released) = tokio::sync::oneshot::channel();
        let late = super::super::supervisor::spawn_completion(jobs.clone(), run, async move {
            released.await.unwrap();
            stale()
        });
        let claim = jobs.claim(run, JobEnd::Interrupted).await;
        let claim = claim.unwrap_or_else(|_| panic!("a running job's finish is unclaimed"));
        // Its first claim is queued before the interruption publishes: InFlight.
        let waiting = jobs.settle(run, stale());
        tokio::pin!(waiting);
        assert!(futures_util::poll!(&mut waiting).is_pending());
        let interrupted = ToolError::interrupted().into();
        jobs.publish(&claim, interrupted).await.unwrap();
        let unrequested = jobs.claim(run, JobEnd::Cancelled).await;
        assert!(
            unrequested.is_err(),
            "a worker's cancellation ends its interruption"
        );
        jobs.send(id, serde_json::json!("resume")).await.unwrap();
        bounded(waiting).await;
        release.send(()).unwrap();
        bounded(late).await.unwrap();
        assert_eq!(jobs.snapshot(id).await.unwrap().state, JobState::Running);
        jobs.send(id, serde_json::json!("own")).await.unwrap();
        let own = bounded(jobs.wait(id, true)).await.unwrap();
        assert_eq!(own.state, JobState::Completed);
        assert_eq!(own.output, Some(serde_json::json!("own")));
    }

    // Creation ownership and admission tests.

    use crate::tests::bounded;

    fn count(jobs: &JobManager, matches: impl Fn(&SessionEvent) -> bool) -> usize {
        let records = jobs.store().records();
        records
            .iter()
            .filter(|record| matches(&record.event))
            .count()
    }

    fn creation_count(jobs: &JobManager) -> usize {
        count(jobs, |event| {
            matches!(event, SessionEvent::JobCreated { .. })
        })
    }

    #[tokio::test]
    async fn creation_inherits_concurrent_parent_cancellation() {
        let (_root, jobs, agent) = crate::job::tests::runtime().await;
        let parent = jobs
            .test_create(&agent, crate::tests::job_spec("parent"))
            .await;
        jobs.test_finish(parent, serde_json::json!("done")).await;
        // Cancellation is ordered behind the creation's commit, and reaches it.
        let cancelling = jobs.clone();
        let cancelled = crate::session::tests::on_commit(
            jobs.store(),
            &agent,
            |_| true,
            move || async move { cancelling.cancel(parent).await },
        );
        let cancelled = cancelled.await;
        let spec = JobSpec {
            parent: Some(parent),
            ..crate::tests::job_spec("child")
        };
        let child = jobs.create(&agent, spec).await.unwrap();
        bounded(cancelled).await.unwrap();
        assert!(child.cancellation_token().is_cancelled());
        crate::tests::elapse(crate::job::cancellation::CANCELLATION_GRACE).await;
        let settled = bounded(jobs.wait(child.id(), false)).await;
        assert_eq!(settled.unwrap().state, JobState::Cancelled);
        assert_eq!(creation_count(&jobs), 2);
    }

    /// A parent the session let go of once it finished still parents a new job,
    /// which its ancestry's cancellation reaches: here its own parent's, cancelled
    /// after the parent was let go, and let go of too; and a finished parent's own,
    /// requested before it was claimed.
    #[tokio::test]
    async fn creation_under_a_parent_let_go_inherits_its_ancestry_cancellation() {
        let (_root, jobs, agent) = crate::job::tests::runtime().await;
        let grandparent = jobs
            .test_create(&agent, crate::tests::job_spec("grandparent"))
            .await;
        let spec = JobSpec {
            parent: Some(grandparent),
            ..crate::tests::job_spec("parent")
        };
        let parent = jobs.test_create(&agent, spec).await;
        jobs.test_finish(parent, serde_json::json!("done")).await;
        bounded(jobs.wait(parent, true)).await.unwrap();
        jobs.cancel(grandparent).await.unwrap();
        let cancelled = bounded(jobs.wait(grandparent, true)).await.unwrap();
        assert_eq!(cancelled.state, JobState::Cancelled);
        let let_go = |jobs: &Jobs| jobs.get(parent).is_none() && jobs.get(grandparent).is_none();
        assert!(jobs.facts(let_go), "let go");
        let spec = JobSpec {
            parent: Some(parent),
            ..crate::tests::job_spec("child")
        };
        let child = jobs.create(&agent, spec).await.unwrap();
        assert!(child.cancellation_token().is_cancelled());
        let finished = jobs
            .test_create(&agent, crate::tests::job_spec("finished"))
            .await;
        jobs.test_finish(finished, serde_json::json!("done")).await;
        jobs.cancel(finished).await.unwrap();
        bounded(jobs.wait(finished, true)).await.unwrap();
        let spec = JobSpec {
            parent: Some(finished),
            ..crate::tests::job_spec("child")
        };
        let child = jobs.create(&agent, spec).await.unwrap();
        assert!(child.cancellation_token().is_cancelled());
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Op {
        Create,
        Transition,
        Claim,
        Send,
        RequestInput,
    }

    /// Creates job 1 (except for `Create`) in the state `op` requires, holding
    /// its lease while it is live.
    async fn owned_job(op: Op) -> (tempfile::TempDir, JobManager, AgentId, JobId, Box<dyn Send>) {
        let (root, jobs, agent) = crate::job::tests::runtime().await;
        let id = JobId::new(1).unwrap();
        let spec = JobSpec {
            accepts_input: true,
            role: JobRole::Agent,
            ..crate::tests::job_spec("owned")
        };
        let lease: Box<dyn Send> = match op {
            Op::Create => Box::new(()),
            Op::Transition => Box::new(jobs.test_lease(&agent, spec).await),
            Op::Claim | Op::Send => {
                let handler: ResumeHandler = Arc::new(|value, _| {
                    Box::pin(async move { Ok(ToolOutput::new(value.unwrap()).into()) })
                });
                let (lease, _) = jobs.test_agent(&agent, spec, handler).await;
                assert_eq!(lease.id(), id);
                jobs.test_finish(id, serde_json::json!("previous")).await;
                Box::new(lease)
            }
            Op::RequestInput => Box::new(jobs.test_running(&agent, spec).await),
        };
        (root, jobs, agent, id, lease)
    }

    async fn run(op: Op, jobs: JobManager, agent: AgentId, id: JobId) -> Result<(), JobError> {
        match op {
            Op::Create => jobs
                .create(&agent, crate::tests::job_spec("abandoned"))
                .await
                .map(drop),
            Op::Transition => jobs.advance(id, JobTransition::Running, None).await,
            Op::Claim => jobs.test_claim(id).await,
            Op::Send => jobs.send(id, serde_json::json!("resumed")).await,
            Op::RequestInput => {
                let asked = crate::job::tests::asked_by(id, "after");
                jobs.request_input(id, asked).await
            }
        }
    }

    /// A caller gone once its change is queued leaves that change and the work
    /// it starts whole, live and on replay, and nothing is published before the
    /// change is durable. A creation whose caller is gone settles cancelled.
    #[tokio::test]
    async fn abandoned_callers_keep_their_queued_change_and_what_follows() {
        use Op::*;
        for op in [Create, Transition, Claim, Send, RequestInput] {
            let case = format!("{op:?}");
            let (_root, jobs, agent, id, _lease) = owned_job(op).await;
            let state = async |jobs: &JobManager| jobs.snapshot(id).await.ok().map(|m| m.state);
            let acknowledged = async |jobs: &JobManager| {
                jobs.entry(id, |entry| !entry.unacknowledged())
                    .await
                    .unwrap()
            };
            let before = state(&jobs).await;
            let mut updates = jobs.store().observe().updates;
            let journaled = count(&jobs, |_| true);
            // The held connection parks the change its first poll queues, so the
            // caller is gone before it could hear back.
            let held = crate::session::tests::hold_connection(jobs.store());
            let mut caller = Box::pin(run(op, jobs.clone(), agent, id));
            assert!(futures_util::poll!(&mut caller).is_pending(), "{case}");
            drop(caller);
            assert_eq!(state(&jobs).await, before, "{case}");
            if op == Claim {
                assert!(!acknowledged(&jobs).await);
            }
            drop(held);
            let expected = match op {
                Create => JobState::Cancelled,
                Transition => JobState::Running,
                Claim | Send => JobState::Completed,
                RequestInput => JobState::WaitingInput,
            };
            // The record the abandoned operation journals last, and how many of
            // its kind the job then has.
            let last = |event: &SessionEvent| match event {
                SessionEvent::JobFinished { job, .. } => *job == id && matches!(op, Create | Send),
                SessionEvent::JobClaimed { .. } => op == Claim,
                SessionEvent::JobStateChanged { state, .. } => match state {
                    JobTransition::Running => op == Transition,
                    JobTransition::WaitingInput => op == RequestInput,
                    _ => false,
                },
                _ => false,
            };
            let total = if op == Send { 2 } else { 1 };
            // Counted as published, which the state reflects, not as committed.
            let records = jobs.store().records();
            let mut published = (records.iter())
                .filter(|record| record.sequence.get() <= journaled as u64 && last(&record.event))
                .count();
            bounded(async {
                while published < total {
                    let update = updates.recv().await.unwrap();
                    if let skyhook_display::session::RuntimeEvent::Record(record) = update.event
                        && record.sequence.get() > journaled as u64
                        && last(&record.event)
                    {
                        published += 1;
                    }
                }
            })
            .await;
            assert_eq!(state(&jobs).await, Some(expected), "{case}");
            let replay = jobs.test_replay();
            assert_eq!(state(&replay).await, Some(expected), "{case}");
            assert_eq!(count(&jobs, last), total, "{case}");
            if op == Claim {
                assert!(acknowledged(&jobs).await && acknowledged(&replay).await);
            }
            if op == Create {
                assert_eq!(creation_count(&jobs), 1);
            }
        }
    }
}
