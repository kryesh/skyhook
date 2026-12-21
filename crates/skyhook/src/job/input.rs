//! Mailbox delivery and retained resumption.

use super::*;

/// Shared by the contexts of one invocation. The job can take over its
/// mailbox on abandonment without keeping a finished handler listening.
pub(crate) type Mailbox = Arc<tokio::sync::Mutex<mpsc::Receiver<Value>>>;

impl JobManager {
    pub(crate) fn named_child(&self, owner: &AgentId, name: JobName) -> Result<JobId, JobError> {
        self.facts(|jobs| jobs.named(owner, &name))
            .ok_or(JobError::UnknownChild(name))
    }

    /// Planning checks the name without reserving it. Installation checks again
    /// in the commit that starts the child.
    pub(crate) fn check_child_name(&self, owner: &AgentId, name: &JobName) -> Result<(), JobError> {
        self.facts(|jobs| jobs.check_child_name(owner, name))
    }

    /// The child agent job `id` installed, if any.
    pub(crate) async fn child_agent(&self, id: JobId) -> Option<AgentId> {
        self.entry(id, |entry| entry.child()?.agent.clone())
            .await
            .ok()
            .flatten()
    }

    /// Give agent job `job`, which a child's loop answers through, what it runs
    /// with, if nothing has run it since it was held.
    pub(crate) fn hold_handles(&self, state: &mut CoreState, job: JobId) {
        let Some(entry) = state.jobs.get(job) else {
            return;
        };
        if entry.live.handles.is_none() {
            let cancellation = self.token_under(&state.jobs, entry.spec.parent);
            state
                .jobs
                .modify(job, |entry, _| entry.live.start(cancellation, None));
        }
    }

    /// What runs job `id`, which `entry` holds, again, as the session's restarter
    /// builds it, with the token it runs under.
    fn resume_of(
        &self,
        state: &CoreState,
        id: JobId,
        entry: &JobFacts,
    ) -> Option<(Resume, CancellationToken)> {
        let restart = entry.restart()?;
        let restarter = self.inner.restarter.get()?.upgrade()?;
        // Never reuse the cancelled token of an earlier invocation.
        let cancellation = match &entry.live.handles {
            Some(handles) if !handles.cancellation.is_cancelled() => handles.cancellation.clone(),
            _ => self.token_under(&state.jobs, entry.spec.parent),
        };
        let restarting = Restarting {
            job: id,
            owner: entry.agent.clone(),
            parent: entry.spec.parent,
            location: entry.spec.location.clone(),
            cancellation: cancellation.clone(),
            restart,
        };
        Some((restarter.resume(restarting)?, cancellation))
    }

    /// Accept input into the current mailbox or start a retained resumption.
    /// While the job asks, input answers its questions, refused whole when it
    /// does not fit them, and restarts it with none of its own when it ended
    /// resumably. Success does not confirm that the worker has consumed or acted
    /// on it.
    pub async fn send(&self, id: JobId, value: Value) -> Result<(), JobError> {
        let mut value = value;
        loop {
            let resumable = self.entry(id, |entry| {
                if !entry.spec.accepts_input {
                    return Err(JobError::InputUnsupported(id));
                }
                if !entry.resumable_end()
                    && !matches!(entry.phase, Phase::Running | Phase::WaitingInput)
                {
                    return Err(JobError::InputUnavailable {
                        job: id,
                        reason: InputUnavailableReason::State(entry.state()),
                    });
                }
                Ok(entry.resumable_end())
            });
            let resumable = resumable.await??;
            // Each decides in the commit that acts on it, and hands back what
            // the other takes.
            let taken = match resumable {
                true => self.resume(id, value).await?,
                false => self.answer(id, value).await?,
            };
            match taken {
                None => return Ok(()),
                Some(Unrouted::Moved(pending)) => {
                    value = pending;
                    continue;
                }
                Some(Unrouted::Full(pending, inputs)) => {
                    value = pending;
                    // Wait for room without answering, so a reply abandoned
                    // meanwhile leaves its questions unanswered.
                    for input in inputs {
                        drop(input.reserve().await);
                    }
                    continue;
                }
                Some(Unrouted::Unasked(unasked)) => value = unasked,
            }
            // Input makes a running job its ended script issued report to its owner,
            // who sent it, before the input is taken.
            if self.facts(|jobs| jobs.released(id).is_some()) {
                let release = move |state: &CoreState| {
                    Ok::<_, JobError>(Plan::journal(state.jobs.released(id).into_iter().collect()))
                };
                self.inner
                    .store
                    .commit_on([id], Command::Journal, release)
                    .await?;
            }
            // Accepted under the core's read lock, so the handler's close, a core
            // live command, orders with it and its drain sees every accepted input,
            // and so does a question asked since the job was found asking none.
            let send = self.entry(id, |entry| {
                let sender = &entry.live.handles.as_ref()?.input;
                if entry.asking().is_some() {
                    return Some(Err(value));
                }
                let sent = sender
                    .try_send(value)
                    .map_err(|error| (sender.clone(), error));
                Some(Ok(sent))
            });
            match send.await?.ok_or(JobError::InputClosed(id))? {
                Err(unasked) => value = unasked,
                Ok(Ok(())) => return Ok(()),
                Ok(Err((sender, mpsc::error::TrySendError::Full(pending)))) => {
                    value = pending;
                    // Wait for room, carrying no permit across the close boundary.
                    let _ = sender.reserve().await;
                }
                Ok(Err((sender, mpsc::error::TrySendError::Closed(pending)))) => {
                    value = pending;
                    // Child request handlers close their mailbox before finalizing.
                    // A rejected send retries against the next lifecycle, never losing input.
                    let moved = move |state: &CoreState| {
                        let entry = match state.jobs.lookup(id) {
                            Lookup::Held(entry) => entry,
                            // Let go since the wait last decided, so as it was then.
                            Lookup::Unheld(()) => return None,
                            Lookup::Unknown => return Some(Err(JobError::Unknown(id))),
                        };
                        let current = entry.live.handles.as_ref().map(|handles| &handles.input);
                        let moved = current.is_none_or(|current| !current.same_channel(&sender));
                        match entry.restart() {
                            None => Some(Err(JobError::InputClosed(id))),
                            Some(_) if entry.end().is_some() || moved => Some(Ok(())),
                            Some(_) => None,
                        }
                    };
                    let moved = Wait::on([Key::Job(id)], moved);
                    self.inner.store.until(moved).await??;
                }
            }
        }
    }

    /// End the running agent invocations `scope` selects interrupted now, rather
    /// than once their turns unwind: resumable where the child is installed, as
    /// a crash would leave them. Each finish is claimed here, so nothing its
    /// worker reports meanwhile ends it otherwise; one already finishing keeps
    /// its own outcome. An invocation yet to begin gives up the work that would
    /// begin it. What a script launched ends with the script instead.
    /// A call that installed no child is asked for again, retaining its unread
    /// input while the session stays open.
    pub(crate) fn conclude(&self, state: &mut CoreState, scope: Concluding<'_>) {
        let (jobs, agents) = (&state.jobs, &state.agents);
        let candidates: Vec<_> = match scope {
            Concluding::Every => jobs.running().map(|(id, _)| id).collect(),
            Concluding::Released(links) => links.iter().map(|(link, _)| *link).collect(),
        };
        let concluded = |child: &Child| match scope {
            Concluding::Every => true,
            Concluding::Released(_) => {
                let stopped = |agent: &AgentId| agents.stopped(agent);
                child.start == Start::Preempted || child.agent.as_ref().is_some_and(stopped)
            }
        };
        let running = candidates.into_iter().filter_map(|id| {
            let entry = jobs.get(id)?;
            let concludes = entry.end().is_none()
                && entry.child().is_some_and(concluded)
                && !views::launched_by_blocking(jobs, entry);
            concludes.then_some(Run(id, entry.invocation))
        });
        let runs: Vec<_> = running.collect();
        for run in runs {
            let Ok(claim) = super::lifecycle::claim(state, run, JobEnd::Interrupted) else {
                continue;
            };
            let mailbox = self.stop_unbegun(state, run);
            let manager = self.clone();
            state.defer(move || {
                let published = manager.clone();
                let publish = async move {
                    if let Some(mailbox) = mailbox {
                        published.retain_input(run.0, mailbox).await;
                    }
                    published
                        .publish_claimed(claim, ToolError::interrupted().into())
                        .await
                };
                manager.inner.supervisor.spawn(publish);
            });
        }
    }

    /// Hand back an installed child's untaken work. Before installation,
    /// stop the worker and everything under its token, keeping its mailbox.
    fn stop_unbegun(&self, state: &mut CoreState, Run(id, invocation): Run) -> Option<Mailbox> {
        let entry = state.jobs.get(id).expect("a claimed job is held");
        let child = entry.child().filter(|child| child.start != Start::Begun)?;
        if let Some(agent) = &child.agent {
            state.agents.hand_back(agent, &state.jobs);
            return None;
        }
        let fresh = self.token_under(&state.jobs, entry.spec.parent);
        let stopped = state.jobs.modify(id, |entry, _| {
            let handles = entry.live.handles.as_mut()?;
            let worker = handles
                .attached
                .take_if(|attached| attached.invocation == invocation);
            Some((
                std::mem::replace(&mut handles.cancellation, fresh),
                worker,
                handles.receiver.upgrade(),
            ))
        });
        let (stopped, worker, mailbox) = stopped.flatten()?;
        state.defer(move || {
            stopped.cancel();
            worker
                .into_iter()
                .for_each(|attached| attached.abort.abort());
        });
        mailbox
    }

    /// A handler may have been waiting to receive. Take the mailbox after
    /// stopping it, before publishing the interruption that lets it restart.
    async fn retain_input(&self, id: JobId, mailbox: Mailbox) {
        let mut input = mailbox.lock_owned().await;
        self.store()
            .live(move |state| {
                input.close();
                state.jobs.modify(id, |entry, _| {
                    if let Some(handles) = &mut entry.live.handles {
                        handles.pending = std::iter::from_fn(|| input.try_recv().ok()).collect();
                    }
                });
            })
            .await;
    }

    /// Restart what a continue restarts, deepest descendants first, in one
    /// transaction: what it journals, and the change that then starts them and
    /// reports how many invocations it resumed.
    pub(crate) fn continue_resumable(
        &self,
        state: &CoreState,
    ) -> (
        Vec<(AgentId, SessionEvent)>,
        impl FnOnce(&mut CoreState) -> usize + use<>,
    ) {
        // Held jobs in id order, so a parent before its children; a job that
        // still runs is held.
        let held = state.jobs.select(|_| true);
        let held = (held.iter()).map(|(id, entry)| {
            let takeable = entry.retryable() || entry.preempted();
            (*id, &*entry.spec, entry.state(), takeable)
        });
        let (mut jobs, mut begun) = (Vec::new(), Vec::new());
        for id in skyhook_display::job::continued(held) {
            let Some(entry) = state.jobs.get(id) else {
                continue;
            };
            match entry.end() {
                None => begun.push(id),
                Some(_) => jobs.extend(
                    (self.resume_of(state, id, entry))
                        .map(|resume| (id, entry.agent.clone(), resume)),
                ),
            }
        }
        jobs.sort_by_key(|(_, owner, _)| std::cmp::Reverse(owner.depth()));
        let running = (jobs.iter())
            .flat_map(|(id, owner, _)| {
                let asks = state.jobs.get(*id).and_then(JobFacts::asking).is_some();
                restarted(*id, asks).map(|event| (owner.clone(), event))
            })
            .collect();
        let manager = self.clone();
        let restart = move |state: &mut CoreState| {
            let resumed = jobs.len() + state.jobs.resume_preempted(&begun);
            for (id, _, resume) in jobs {
                manager.restart(state, id, resume, None);
            }
            resumed
        };
        (running, restart)
    }

    /// Restart job `id` with `value` if it ended resumably, journaling it running
    /// and starting its handler in one step. While it asks, `value` answers its
    /// questions in that step instead, refused whole when it does not fit them,
    /// and it restarts with no input of its own.
    async fn resume(&self, id: JobId, value: Value) -> Result<Option<Unrouted>, JobError> {
        let manager = self.clone();
        let resume = move |state: &CoreState| {
            let entry = state.job(id)?;
            if !entry.resumable_end() {
                return Ok(Plan::new(Vec::new(), move |_, _| {
                    Some(Unrouted::Moved(value))
                }));
            }
            let reason = if entry.cancelling() {
                InputUnavailableReason::CancellationRequested
            } else if let Some(resume) = manager.resume_of(state, id, entry) {
                let agent = entry.agent.clone();
                let restarting =
                    |asks| restarted(id, asks).map(move |event| (agent.clone(), event));
                return Ok(match state.jobs.route(id, value)? {
                    Ok(answers) => {
                        let asks = answers.leave_asking(&state.jobs, id);
                        let events = answers.events().chain(restarting(asks)).collect();
                        Plan::new(events, move |state, _| {
                            answers.apply(state);
                            manager.restart(state, id, resume, None);
                            None
                        })
                    }
                    Err(Unrouted::Unasked(value)) => {
                        let released = state.jobs.released(id);
                        let events = released.into_iter().chain(restarting(false)).collect();
                        Plan::new(events, move |state, _| {
                            manager.restart(state, id, resume, Some(value));
                            None
                        })
                    }
                    Err(unrouted) => Plan::new(Vec::new(), move |_, _| Some(unrouted)),
                });
            } else {
                InputUnavailableReason::ResumeUnavailable
            };
            Err(JobError::InputUnavailable { job: id, reason })
        };
        self.inner
            .store
            .commit_on([id], Command::Start, resume)
            .await
    }

    /// Start a journaled restart's handler on a fresh mailbox, under the token
    /// it was built with: the running transition starts a new output
    /// generation, so old saved results cannot masquerade as the new
    /// invocation's output. A relaunched call takes its unread input first,
    /// followed by any input that restarted it.
    fn restart(
        &self,
        state: &mut CoreState,
        id: JobId,
        (resume, cancellation): (Resume, CancellationToken),
        value: Option<Value>,
    ) {
        let (child_input, call_input) = match resume {
            Resume::Child(_) => (value, None),
            Resume::Call(_) => (None, value),
        };
        let started = state.jobs.modify(id, |entry, _| {
            let receiver = entry.live.start(cancellation.clone(), call_input);
            (Run(id, entry.invocation), receiver)
        });
        let Some((run, receiver)) = started else {
            return;
        };
        let manager = self.clone();
        match resume {
            Resume::Child(handler) => {
                let worker = super::supervisor::JobWorker::new(manager, run, cancellation);
                let resumed = async move { handler(child_input, receiver).await };
                state.defer(move || worker.launch(resumed, "agent resume handler panicked"));
            }
            Resume::Call(relaunch) => {
                let lease = JobLease::new(manager, run, cancellation, receiver);
                let supervisor = self.inner.supervisor.clone();
                state.defer(move || drop(supervisor.spawn(relaunch(lease))));
            }
        }
    }
}

/// Which running agent invocations a stop ends interrupted.
#[derive(Clone, Copy)]
pub(crate) enum Concluding<'a> {
    /// Every one, as closing leaves them.
    Every,
    /// Of the links a redirect released, those an interrupt stopped: whose
    /// child's turn it stopped, or which had yet to begin.
    Released(&'a [(JobId, AgentId)]),
}

/// What restarting job `job` journals: it runs, and, when its child `asks`,
/// asks that again, so its owner is told.
fn restarted(job: JobId, asks: bool) -> impl Iterator<Item = SessionEvent> {
    let state = move |state| SessionEvent::JobStateChanged { job, state };
    let asked = asks.then(|| state(JobTransition::WaitingInput));
    std::iter::once(state(JobTransition::Running)).chain(asked)
}

impl Jobs {
    /// Whether the script that issued `entry` has ended. A job that still runs is
    /// held, so one under a job not held has ended.
    pub(super) fn orphaned(&self, entry: &JobFacts) -> bool {
        let runs = |job: JobId| self.get(job).is_some_and(|job| job.end().is_none());
        entry.spec.orphaned(entry.spec.parent.is_some_and(runs))
    }

    /// Whether `child` answers through a job the script that issued it no longer
    /// waits on.
    pub(crate) fn orphan(&self, child: &AgentId) -> bool {
        let job = self.launched(child).and_then(|job| self.get(job));
        job.is_some_and(|entry| self.orphaned(entry))
    }

    /// Every agent that answers through a job the script that issued it no
    /// longer waits on.
    pub(crate) fn orphans(&self) -> Vec<AgentId> {
        let launched = self
            .iter()
            .filter_map(|(_, entry)| entry.child()?.agent.clone());
        launched.filter(|child| self.orphan(child)).collect()
    }

    /// What input to job `id` journals of whom it reports to: one its ended script
    /// issued reports from then on to its owner, who sent the input.
    pub(super) fn released(&self, id: JobId) -> Option<(AgentId, SessionEvent)> {
        let entry = self
            .get(id)
            .filter(|entry| !entry.background && self.orphaned(entry))?;
        Some((entry.agent.clone(), SessionEvent::JobReleased { job: id }))
    }

    fn mailbox(&self, id: JobId) -> Option<Mailbox> {
        self.get(id)?.live.handles.as_ref()?.receiver.upgrade()
    }

    /// Take everything accepted before the child was installed. Only the
    /// installing worker can read this mailbox, and it awaits this commit.
    pub(crate) fn launch_input(&self, id: JobId) -> Vec<Value> {
        let Some(mailbox) = self.mailbox(id) else {
            return Vec::new();
        };
        let mut input = mailbox.try_lock().expect("the child has not begun reading");
        std::iter::from_fn(|| input.try_recv().ok()).collect()
    }

    /// Whether agent call `id` may install its child: it still runs, and no
    /// installed child of its owner, in any end state, has its name. A call that
    /// installs none holds no name, so of two taking one, the first to install
    /// has it.
    pub(crate) fn accepts(&self, id: JobId) -> Result<(), JobError> {
        let entry = self.get(id).ok_or(JobError::Unknown(id))?;
        if entry.end().is_some() || entry.live.finishing {
            return Err(JobError::AlreadyTerminal(id));
        }
        let Some(name) = &entry.spec.name else {
            return Ok(());
        };
        self.check_child_name(&entry.agent, name)
    }

    fn check_child_name(&self, owner: &AgentId, name: &JobName) -> Result<(), JobError> {
        match self.named(owner, name) {
            Some(job) => Err(JobError::NameTaken {
                name: name.clone(),
                job,
            }),
            None => Ok(()),
        }
    }

    /// A preempted invocation can begin again in place only until its finish
    /// is claimed. After that, wait for publication just as for a begun turn.
    pub(crate) fn interruptions_published(&self, agents: &[AgentId], preempted: &[JobId]) -> bool {
        let unpublished = |job: JobId| {
            self.get(job).is_some_and(|entry| {
                let begun = entry
                    .child()
                    .is_some_and(|launched| launched.start == Start::Begun);
                entry.end().is_none() && (begun || entry.live.finishing)
            })
        };
        let launched = agents.iter().filter_map(|agent| self.launched(agent));
        !launched.chain(preempted.iter().copied()).any(unpublished)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::assert_matches;

    impl JobManager {
        pub(crate) fn test_mailbox(&self, id: JobId) -> Mailbox {
            self.facts(|jobs| jobs.mailbox(id)).unwrap()
        }
    }

    /// A child's name belongs to its owner's installed children, whatever their
    /// end: a call that installed none holds no name, so the first of two to
    /// install has it, and another owner's children share none.
    #[tokio::test]
    async fn a_name_belongs_to_the_installed_children_of_its_owner() {
        let runtime = crate::tests::TestRuntime::new().await;
        let jobs = &runtime.jobs;
        let worker: JobName = "worker".parse().unwrap();
        let launch = async |owner: &AgentId| {
            jobs.create(
                owner,
                JobSpec {
                    role: JobRole::Agent,
                    name: Some(worker.clone()),
                    ..crate::tests::job_spec("agent")
                },
            )
            .await
            .unwrap()
            .into_test_id()
        };
        let accepts = |job| jobs.facts(|jobs| jobs.accepts(job));
        let (first, second) = (launch(&runtime.agent).await, launch(&runtime.agent).await);
        assert!(accepts(first).is_ok() && accepts(second).is_ok());
        let root = runtime.root.path();
        crate::session::tests::start_child(&runtime.store, &runtime.agent, 1, Some(second), root)
            .await;
        let taken =
            |refused| matches!(refused, Err(JobError::NameTaken { job, .. }) if job == second);
        assert!(taken(accepts(first)));
        let failed = crate::tool::ToolError::failed("refused before installing a child");
        jobs.finish(first, failed.into()).await.unwrap();
        let completed = JobOutcome::Completed(crate::tool::ToolOutput::new(Value::Null).into());
        jobs.finish(second, completed).await.unwrap();
        assert!(taken(accepts(launch(&runtime.agent).await)));
        let other =
            crate::session::tests::start_child(&runtime.store, &runtime.agent, 2, None, root).await;
        assert!(accepts(launch(&other).await).is_ok());
    }

    /// A running retained agent job whose resume handler echoes.
    async fn retained(jobs: &JobManager, agent: &AgentId) -> JobLease<stage::Running> {
        let handler: ResumeHandler = Arc::new(move |value, _| {
            let value = value.unwrap_or_else(|| serde_json::json!("resumed"));
            Box::pin(async move { Ok(ToolOutput::new(value).into()) })
        });
        let (lease, _) = jobs
            .test_agent(agent, crate::tests::job_spec("agent"), handler)
            .await;
        lease
    }

    async fn settled(jobs: &JobManager, id: JobId) -> crate::job::tests::Hydrated {
        crate::tests::bounded(jobs.wait(id, true)).await.unwrap()
    }

    #[tokio::test]
    async fn send_reports_lifecycle_state_or_missing_resume_without_replacing_output() {
        let (_root, jobs, agent) = super::super::tests::runtime().await;
        let spec = JobSpec {
            accepts_input: true,
            ..crate::tests::job_spec("pending")
        };
        let id = jobs.test_create(&agent, spec).await;
        let error = jobs
            .send(id, serde_json::json!("not accepted"))
            .await
            .unwrap_err();
        assert_matches!(
            error,
            JobError::InputUnavailable { job, reason: InputUnavailableReason::State(JobState::Pending) }
                if job == id);
        assert!(error.to_string().contains("queued"));
        // A call that installed no child, once it ends otherwise than interrupted.
        let spec = JobSpec {
            accepts_input: true,
            role: JobRole::Agent,
            ..crate::tests::job_spec("agent")
        };
        let lease = jobs.test_running(&agent, spec).await;
        let completed = ToolOutput::new(serde_json::json!({"retained": true}));
        jobs.test_complete(lease.id(), completed).await;
        let before = jobs.snapshot(lease.id()).await.unwrap();
        assert_matches!(
            jobs.send(lease.id(), serde_json::json!("not accepted")).await,
            Err(JobError::InputUnavailable { job, reason: InputUnavailableReason::ResumeUnavailable })
                if job == lease.id());
        assert_eq!(jobs.snapshot(lease.id()).await.unwrap(), before);
    }

    /// An interrupted retained child resumes on send, cancelled or not, but not
    /// while its cancellation is still to end it.
    #[tokio::test]
    async fn interrupted_retained_child_resumes_on_send_once_its_cancellation_ends() {
        let (_root, jobs, agent) = super::super::tests::runtime().await;
        for cancel in [false, true] {
            let lease = retained(&jobs, &agent).await;
            let id = lease.id();
            jobs.finish(id, ToolError::interrupted().into())
                .await
                .unwrap();
            if cancel {
                let child = jobs.child_agent(id).await.unwrap();
                let hold = |held| {
                    let child = child.clone();
                    move |state: &mut CoreState| {
                        super::super::tests::hold_finish(state, &child, held)
                    }
                };
                jobs.store().live(hold(true)).await;
                jobs.cancel(id).await.unwrap();
                assert_matches!(
                    jobs.send(id, serde_json::json!("retry")).await,
                    Err(JobError::InputUnavailable {
                        reason: InputUnavailableReason::CancellationRequested,
                        ..
                    })
                );
                jobs.store().live(hold(false)).await;
                assert_eq!(settled(&jobs, id).await.state, JobState::Cancelled);
            }
            jobs.send(id, serde_json::json!("retry")).await.unwrap();
            let result = settled(&jobs, id).await;
            assert_eq!(result.state, JobState::Completed);
            assert_eq!(result.output, Some(serde_json::json!("retry")));
        }
    }

    /// An interrupted agent job still asks what its child asks: input that does
    /// not fit is refused and restarts nothing, and an answer reaches its ask and
    /// restarts the job with no input of its own, its owner told once of the
    /// questions left and never of the answered one. A continue restarts it
    /// asking the same, told once again; answering the last lets it run on.
    #[tokio::test]
    async fn an_interrupted_agent_job_asks_what_its_child_still_asks() {
        let (_root, jobs, agent) = super::super::tests::runtime().await;
        let (restarted, mut restarts) = mpsc::unbounded_channel();
        let handler: ResumeHandler = Arc::new(move |value, input| {
            restarted.send(value).unwrap();
            Box::pin(async move {
                input.lock().await.recv().await;
                Ok(Completion::Reply("done".to_owned()))
            })
        });
        let (lease, child) = jobs
            .test_agent(&agent, crate::tests::job_spec("agent"), handler)
            .await;
        let job = lease.id();
        let ask = async || {
            let spec = JobSpec {
                parent: Some(job),
                role: JobRole::Question,
                accepts_input: true,
                ..crate::tests::job_spec("ask")
            };
            let ask = jobs.test_running(&child, spec).await;
            let id = ask.id();
            let (input, worker) = ask.split();
            (id, (input.lock_owned().await, worker))
        };
        let (first, (mut first_input, first_worker)) = ask().await;
        let (second, (mut second_input, _second_worker)) = ask().await;
        let mut both = crate::job::tests::asked_by(first, "first");
        both.extend(crate::job::tests::asked_by(second, "second"));
        jobs.request_input(job, both).await.unwrap();
        let state = async || jobs.snapshot(job).await.unwrap().state;
        let interrupt = async || {
            let interrupted = ToolError::interrupted().into();
            jobs.finish(job, interrupted).await.unwrap();
            assert_eq!(state().await, JobState::Interrupted);
        };
        // How often the job's records since `from` told its owner it asks, and
        // what it asks now.
        let told = |from: usize| {
            let records = jobs.store().records();
            let asked = JobTransition::WaitingInput;
            let told = records[from..].iter().filter(|record| {
                matches!(record.event, SessionEvent::JobStateChanged { job: id, state } if id == job && state == asked)
            });
            let asking = jobs
                .store()
                .read(move |state| crate::job::tests::asked(state, job));
            (told.count(), asking.unwrap_or_default())
        };
        let second_left = || (1, vec!["second".to_owned()]);
        interrupt().await;
        assert_matches!(
            jobs.send(job, serde_json::json!("plain")).await,
            Err(JobError::UnkeyedAnswers)
        );
        assert_eq!(state().await, JobState::Interrupted);
        assert!(restarts.try_recv().is_err() && first_input.try_recv().is_err());
        let from = jobs.store().records().len();
        jobs.send(job, serde_json::json!({"first": "one"}))
            .await
            .unwrap();
        assert_eq!(first_input.try_recv().unwrap(), serde_json::json!("one"));
        assert_eq!(crate::tests::bounded(restarts.recv()).await.unwrap(), None);
        assert_eq!(state().await, JobState::WaitingInput);
        assert_eq!(told(from), second_left());
        let answered = ToolOutput::new(serde_json::json!("one"));
        first_worker
            .fail(JobOutcome::Completed(answered.into()))
            .await;
        assert_eq!(told(from), second_left());
        interrupt().await;
        let from = jobs.store().records().len();
        assert_eq!(super::super::tests::continued(&jobs).await, [job]);
        assert_eq!(crate::tests::bounded(restarts.recv()).await.unwrap(), None);
        assert_eq!(state().await, JobState::WaitingInput);
        assert_eq!(told(from), second_left());
        jobs.send(job, serde_json::json!("two")).await.unwrap();
        assert_eq!(second_input.try_recv().unwrap(), serde_json::json!("two"));
        assert_eq!(state().await, JobState::Running);
        assert_eq!(told(from), (1, Vec::new()));
    }

    /// What an ended script issued reports to nobody, and no continue restarts
    /// it; input to it, whether it restarts it after an interrupt, answers its
    /// question as it runs or is a message to it as it runs, makes it report to
    /// its owner, who sent the input.
    #[tokio::test]
    async fn input_makes_an_ended_scripts_agent_report_to_its_owner() {
        let (_root, jobs, agent) = super::super::tests::runtime().await;
        let handler: ResumeHandler =
            Arc::new(|_, _| Box::pin(async { Ok(Completion::Reply("done".to_owned())) }));
        let script = JobSpec {
            role: JobRole::Script,
            ..crate::tests::job_spec("script")
        };
        let script = jobs.test_running(&agent, script).await.into_test_id();
        let issued = JobSpec {
            parent: Some(script),
            ..crate::tests::job_spec("agent")
        };
        let launch = async || {
            jobs.test_agent(&agent, issued.clone(), handler.clone())
                .await
        };
        let interrupted = launch().await.0.into_test_id();
        let (running, child) = launch().await;
        let ask = JobSpec {
            parent: Some(running.id()),
            role: JobRole::Question,
            accepts_input: true,
            ..crate::tests::job_spec("ask")
        };
        let ask = jobs.test_running(&child, ask).await;
        let asked = crate::job::tests::asked_by(ask.id(), "q");
        jobs.request_input(running.id(), asked).await.unwrap();
        let (running, (answer, _ask)) = (running.into_test_id(), ask.split());
        let (messaged, _) = launch().await;
        let (messaged, (message, _messaged)) = (messaged.id(), messaged.split());
        jobs.test_finish(script, serde_json::json!(null)).await;
        jobs.finish(interrupted, ToolError::interrupted().into())
            .await
            .unwrap();
        assert_eq!(super::super::tests::continued(&jobs).await, []);
        let reported = async |job| {
            let pending = jobs.pending_delivery(&agent).await;
            pending.views().any(|view| view.id == Some(job))
        };
        jobs.send(interrupted, serde_json::json!("go on"))
            .await
            .unwrap();
        let ended = crate::tests::bounded(jobs.wait(interrupted, false))
            .await
            .unwrap();
        assert_eq!(ended.state, JobState::Completed);
        assert!(reported(interrupted).await);
        jobs.send(running, serde_json::json!("yes")).await.unwrap();
        assert_eq!(
            answer.lock().await.try_recv().unwrap(),
            serde_json::json!("yes")
        );
        assert!(!reported(running).await);
        jobs.test_reply(running, "done").await;
        assert!(reported(running).await);
        jobs.send(messaged, serde_json::json!("also"))
            .await
            .unwrap();
        assert_eq!(
            message.lock().await.try_recv().unwrap(),
            serde_json::json!("also")
        );
        jobs.test_reply(messaged, "done").await;
        assert!(reported(messaged).await);
    }

    /// A continue begins an invocation an interrupt stopped before it began only
    /// while the script that issued it runs; once that script has ended, the
    /// invocation stays stopped.
    #[tokio::test]
    async fn a_preempted_invocation_begins_only_while_its_script_runs() {
        for script_ends in [false, true] {
            let (_root, jobs, agent) = super::super::tests::runtime().await;
            let handler: ResumeHandler =
                Arc::new(|_, _| Box::pin(async { Ok(Completion::Reply("done".to_owned())) }));
            let script = JobSpec {
                role: JobRole::Script,
                ..crate::tests::job_spec("script")
            };
            let script = jobs.test_running(&agent, script).await.into_test_id();
            let issued = JobSpec {
                parent: Some(script),
                ..crate::tests::job_spec("agent")
            };
            let (_child, _) = jobs.test_agent(&agent, issued, handler).await;
            let preempted = jobs
                .store()
                .live(|state| state.jobs.preempt_unbegun())
                .await;
            assert_eq!(preempted, 1);
            if script_ends {
                jobs.test_finish(script, serde_json::json!(null)).await;
            }
            let manager = jobs.clone();
            let continued = move |state: &CoreState| {
                let (running, restart) = manager.continue_resumable(state);
                Ok::<_, SessionError>(Plan::new(running, move |state, _| restart(state)))
            };
            let begun = jobs
                .store()
                .commit(Command::Start, continued)
                .await
                .unwrap();
            assert_eq!(begun, usize::from(!script_ends));
            let left = jobs.store().read(|state| state.jobs.preempted().count());
            assert_eq!(left, usize::from(script_ends));
        }
    }

    #[tokio::test]
    async fn send_retries_when_child_mailbox_closes_before_completion() {
        let (_root, jobs, agent) = super::super::tests::runtime().await;
        let lease = retained(&jobs, &agent).await;
        let id = lease.id();
        let (input, _worker) = lease.split();
        input.lock().await.close();
        let send = jobs.send(id, serde_json::json!("not lost"));
        tokio::pin!(send);
        // Poll through the closed-mailbox check to its lifecycle notification.
        assert!(futures_util::poll!(&mut send).is_pending());
        jobs.test_finish(id, serde_json::Value::Null).await;
        crate::tests::bounded(send).await.unwrap();
        let result = settled(&jobs, id).await;
        assert_eq!(result.state, JobState::Completed);
        assert_eq!(result.output, Some(serde_json::json!("not lost")));
    }
}
