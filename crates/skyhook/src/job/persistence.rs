//! The jobs the journal records, as the core folds them and their status rows hold
//! them, and what reopening settles.
use super::*;
use crate::{db::DbError, session::JobRow};
use skyhook_display::session::{EventRecord, ModelCallOrigin};

impl Jobs {
    /// Fold one record: live commits, opening and reading back alike. Returns the
    /// job whose lifecycle it moved. A transition the job's phase does not admit is
    /// refused before it changes the job, as is a start naming a held job that
    /// cannot install it: one of its parent's agent jobs with no child installed. A
    /// job not held is unknown here.
    pub(crate) fn apply(&mut self, record: &EventRecord) -> Result<Option<JobId>, SessionError> {
        let refused = || SessionError::IllegalTransition {
            sequence: record.sequence,
        };
        self.stamps.applying(record.sequence);
        let launched = self.launched(&record.agent);
        if let Some(job) = addressed(&record.agent, &record.event, |_| launched) {
            debug_assert!(
                self.contains(job) || !self.created(job),
                "job {job} changes unheld"
            );
        }
        if let Some((job, entry)) = JobFacts::created(record) {
            if let Some(launch) = launched {
                self.modify(launch, |entry, _| {
                    if let Some(child) = entry.child_mut() {
                        child.progress.tool_calls += 1;
                    }
                });
            }
            self.create(job, entry);
            return Ok(Some(job));
        }
        match &record.event {
            SessionEvent::AgentStarted {
                owner_job: Some(job),
                ..
            } => {
                if let Some(entry) = self.get(*job) {
                    let child = &record.agent;
                    let installs = (entry.child()).is_some_and(|launched| launched.agent.is_none())
                        && child.parent().as_ref() == Some(&entry.agent);
                    if !installs {
                        return Err(refused());
                    }
                }
                self.launch(*job, &record.agent);
            }
            SessionEvent::MessageCommitted { message } => {
                if let Some(job) = launched
                    && let Some(reply) = messages::Reply::of(message)
                {
                    let sequence = record.sequence.message();
                    let at = record.timestamp_millis;
                    self.modify(job, |entry, stamps| {
                        if let Some(child) = entry.child_mut() {
                            child.progress.turns += 1;
                        }
                        entry.publish_message(job, sequence, reply, at, stamps);
                    });
                }
            }
            SessionEvent::JobClaimed { job } => {
                self.modify(*job, |entry, _| entry.claimed());
            }
            SessionEvent::JobInjected { job } => {
                self.modify(*job, |entry, _| entry.acknowledge());
            }
            // No input restarts it any more.
            SessionEvent::JobCancelRequested { job } => {
                return Ok(self.modify(*job, |entry, _| {
                    entry.cancel = CancelState::Recorded { watched: None };
                    *job
                }));
            }
            SessionEvent::JobReleased { job } => {
                self.modify(*job, |entry, _| entry.background = true);
            }
            SessionEvent::JobMessageReleased { job } => {
                self.modify(*job, |entry, stamps| {
                    entry.child_mut().map(|child| child.release(stamps))
                });
            }
            SessionEvent::JobMessageDelivered { job, source, .. } => {
                self.modify(*job, |entry, _| entry.deliver_message(*source));
            }
            event => {
                let Some((job, change)) = JobChange::of(event) else {
                    return Ok(None);
                };
                if (self.get(job)).is_some_and(|entry| entry.admits(change.step()).is_err()) {
                    return Err(refused());
                }
                let at = record.timestamp_millis;
                let asks = self.modify(job, |entry, stamps| {
                    entry.enter(change, stamps);
                    entry.timing = entry.timing.after(entry.state(), at);
                    entry.asks_owner()
                });
                if asks == Some(true) {
                    self.release_blocked_call(job);
                }
                return Ok(asks.map(|_| job));
            }
        }
        Ok(None)
    }

    /// Asking lets go of the model's foreground call blocked on job `job`, which
    /// then goes on in the background so the model can answer: the job's own
    /// call, or the call of the script whose own calls wait on it, which keep
    /// waiting. Only the foreground calls of `job`'s agent block it.
    fn release_blocked_call(&mut self, job: JobId) {
        let mut blocked = job;
        while let Some(entry) = self.get(blocked) {
            if entry.background {
                return;
            }
            let caller = (entry.spec.parent)
                .filter(|parent| self.get(*parent).is_some_and(|it| it.agent == entry.agent));
            match caller {
                Some(caller) => blocked = caller,
                None => break,
            }
        }
        self.modify(blocked, |entry, _| entry.background = true);
    }

    /// The job whose running invocation `child` answers through, while that
    /// invocation has yet to begin and nothing is finishing it.
    pub(crate) fn unbegun(&self, child: &AgentId) -> Option<JobId> {
        let job = self.launched(child)?;
        let entry = self.get(job)?;
        let live = entry.end().is_none() && !entry.live.finishing;
        (live && entry.child()?.start != Start::Begun).then_some(job)
    }

    /// Begin the invocation `child` answers through, as it takes the input that
    /// begins it: whether an interrupt stopped that invocation first.
    pub(crate) fn begin(&mut self, child: &AgentId) -> bool {
        let Some(job) = self.unbegun(child) else {
            return false;
        };
        let begun = self.modify(job, |entry, _| {
            let launched = entry.child_mut()?;
            Some(std::mem::replace(&mut launched.start, Start::Begun) == Start::Preempted)
        });
        begun.flatten().unwrap_or(false)
    }

    /// The unended child agent the call at `origin` of `agent` launched, which
    /// reopening keeps as a released job rather than failing its call.
    pub(crate) fn released_delegation(
        &self,
        agent: &AgentId,
        origin: &ModelCallOrigin,
    ) -> Option<JobEnvelope> {
        self.iter()
            .find(|(_, entry)| {
                entry.agent == *agent
                    && entry.end().is_none()
                    && entry.child().is_some()
                    && entry.spec.origin.as_ref() == Some(origin)
            })
            .map(|(id, entry)| entry.envelope(id))
    }

    /// What reopening settles for the foreground jobs nothing holds any more,
    /// once what was running has ended interrupted: a model call cut short is
    /// read by the interrupted answer reopening gives it; every retained child,
    /// suspended, and every other outcome nobody read, whoever called the job,
    /// is released to report to its owner.
    pub(crate) fn reopened(&self) -> Vec<(AgentId, SessionEvent)> {
        let settled = |job: JobId, entry: &JobFacts| match entry.end() {
            None if entry.restart().is_none() && entry.spec.origin.is_some() => {
                Some(SessionEvent::JobClaimed { job })
            }
            None => Some(SessionEvent::JobReleased { job }),
            Some(_) if entry.unacknowledged() => Some(SessionEvent::JobReleased { job }),
            Some(_) => None,
        };
        let mut jobs: Vec<_> = (self.iter())
            .filter(|(_, entry)| !entry.background)
            .collect();
        jobs.sort_by_key(|(id, _)| *id);
        let settled = (jobs.into_iter())
            .filter_map(|(id, entry)| settled(id, entry).map(|event| (entry.agent.clone(), event)));
        settled.collect()
    }
}

impl CoreState {
    /// Job `id`'s facts, for a command that declared it, which holds it if it was
    /// ever created.
    pub(super) fn job(&self, id: JobId) -> Result<&JobFacts, JobError> {
        let lookup = self.jobs.lookup(id);
        debug_assert!(
            !matches!(lookup, Lookup::Unheld(())),
            "job {id} is read undeclared"
        );
        match lookup {
            Lookup::Held(entry) => Ok(entry),
            Lookup::Unheld(()) | Lookup::Unknown => Err(JobError::Unknown(id)),
        }
    }

    /// Hold `settled` jobs, none of them held, with every ancestor not held among
    /// them: in id order, so each parent before its children.
    pub(crate) fn restore(&mut self, settled: Settled) {
        (settled.0.into_iter()).for_each(|(id, entry)| self.jobs.restore(id, entry));
    }
}

/// What the job fold leaves of a job beyond its creation: its status row and queued
/// replies. The fold writes it in the transaction of the records that change it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct JobStatus {
    pub(crate) state: JobState,
    pub(crate) invocation: Invocation,
    pub(crate) background: bool,
    pub(crate) cancel_recorded: bool,
    /// When its delivery became pending, until acknowledged.
    pub(crate) pending: Option<u64>,
    pub(crate) timing: RunTiming,
    pub(crate) resident: bool,
    /// An agent job's.
    pub(crate) child: Option<ChildStatus>,
}

/// What an agent job's fold leaves of its child.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ChildStatus {
    pub(crate) progress: AgentProgress,
    pub(crate) answer: Option<(MessageSeq, AnswerKind)>,
    /// Each queued reply, with when it was queued, oldest first.
    pub(crate) replies: Vec<(MessageSeq, u64)>,
}

impl JobStatus {
    pub(super) fn of(entry: &JobFacts) -> Self {
        let child = |child: &Child| ChildStatus {
            progress: child.progress,
            answer: child.answer.as_ref().map(|answer| match answer {
                Answer::Held { reply, .. } | Answer::Result { reply, .. } => {
                    (reply.message, answer.kind())
                }
                Answer::Released(message) => (*message, answer.kind()),
            }),
            replies: (child.messages.iter())
                .map(|queued| (queued.reply.message, queued.stamp))
                .collect(),
        };
        Self {
            state: entry.state(),
            invocation: entry.invocation,
            background: entry.background,
            cancel_recorded: entry.cancel_recorded(),
            pending: match entry.delivery {
                DeliveryState::Pending { stamp } => Some(stamp),
                DeliveryState::Acknowledged => None,
            },
            timing: entry.timing,
            resident: entry.resident(),
            child: entry.child().map(child),
        }
    }
}

impl JobFacts {
    /// The job `record` creates, as its creation leaves it.
    fn created(record: &EventRecord) -> Option<(JobId, Self)> {
        let SessionEvent::JobCreated { job, spec } = &record.event else {
            return None;
        };
        let entry = Self {
            spec: Arc::clone(spec),
            agent: record.agent.clone(),
            role: RoleState::new(spec.role),
            created_at_millis: record.timestamp_millis,
            phase: Phase::Queued,
            delivery: DeliveryState::Pending {
                stamp: record.sequence.get(),
            },
            background: spec.background,
            invocation: Invocation::default(),
            timing: RunTiming::Unstarted,
            cancel: CancelState::Open,
            live: Live::default(),
        };
        Some((*job, entry))
    }

    /// The facts its creation and its status row leave a job with: as it was last
    /// held, short of what only lives while held.
    fn from_row(row: JobRow) -> Option<Self> {
        let JobRow {
            id,
            created,
            finish,
            child,
            status,
            messages,
        } = row;
        let (_, mut entry) = Self::created(&created)?;
        let reply = |message: MessageSeq| {
            let record = messages.get(&message)?;
            let SessionEvent::MessageCommitted { message: committed } = &record.event else {
                return None;
            };
            let text = messages::Reply::of(committed)?.text;
            let name = entry.spec.name.clone();
            let reply = AgentMessage {
                id,
                name,
                message,
                text,
            };
            Some((reply, record.timestamp_millis))
        };
        let finished = || match JobChange::of(&finish.as_ref()?.event)? {
            (_, JobChange::Finish(finished)) => Some(Phase::Finished(finished)),
            _ => None,
        };
        let phase = match status.state {
            JobState::Queued => Phase::Queued,
            JobState::Pending => Phase::Pending,
            JobState::Running => Phase::Running,
            JobState::WaitingInput => Phase::WaitingInput(Asking::default()),
            _ => finished()?,
        };
        let restored = match &status.child {
            Some(stored) => Some(Child {
                agent: child,
                messages: (stored.replies.iter())
                    .map(|&(message, stamp)| {
                        let (reply, at) = reply(message)?;
                        Some(Queued {
                            stamp,
                            reply,
                            at,
                            superseded: None,
                        })
                    })
                    .collect::<Option<_>>()?,
                answer: match stored.answer {
                    Some((message, AnswerKind::Held)) => {
                        let (reply, at) = reply(message)?;
                        Some(Answer::Held { reply, at })
                    }
                    Some((message, AnswerKind::Released)) => Some(Answer::Released(message)),
                    Some((message, AnswerKind::Result)) => {
                        let (reply, at) = reply(message)?;
                        Some(Answer::Result { reply, at })
                    }
                    None => None,
                },
                progress: stored.progress,
                start: Start::Pending,
                held: Vec::new(),
            }),
            None => None,
        };
        if let (Some(launched), Some(restored)) = (entry.child_mut(), restored) {
            *launched = restored;
        }
        entry.phase = phase;
        entry.invocation = status.invocation;
        entry.background = status.background;
        if status.cancel_recorded {
            entry.cancel = CancelState::Recorded { watched: None };
        }
        entry.delivery = (status.pending).map_or(DeliveryState::Acknowledged, |stamp| {
            DeliveryState::Pending { stamp }
        });
        entry.timing = status.timing;
        Some(entry)
    }

    /// What the journal records of it, as job `id`.
    #[cfg(test)]
    pub(super) fn journaled(&self, id: JobId) -> String {
        let child = self.child().map(|child| {
            let answer = child.answer.as_ref().map(|answer| match answer {
                Answer::Held { reply, .. } | Answer::Result { reply, .. } => reply.message,
                Answer::Released(message) => *message,
            });
            let messages = (child.messages.iter())
                .map(|queued| (queued.stamp, &queued.reply))
                .collect::<Vec<_>>();
            let progress = child.progress;
            format!("{:?} {messages:?} {answer:?} {progress:?}", child.agent)
        });
        let finished = (self.finished())
            .map(|finished| (finished.images.clone(), finished.diagnostic.clone()));
        format!(
            "{id} {:?} {:?} {} {} {:?} {} {:?} {:?} {:?} {:?} {} {finished:?} {child:?}",
            self.state(),
            self.delivery,
            self.background,
            self.cancel_recorded(),
            self.spec.parent,
            self.created_at_millis,
            self.invocation,
            self.timing,
            self.spec.origin,
            self.spec.name,
            self.spec.arguments,
        )
    }
}

/// Jobs read back from their status rows: the only way facts of a job not held
/// are read. Ids follow creation, so their order puts each parent first.
#[derive(Default)]
pub(crate) struct Settled(std::collections::BTreeMap<JobId, JobFacts>);

impl Settled {
    pub(crate) fn read(
        journal: &crate::session::Journal,
        jobs: &[JobId],
    ) -> Result<Self, SessionError> {
        Self::of(journal.jobs(jobs)?)
    }

    /// The jobs `rows` hold.
    pub(crate) fn of(rows: Vec<JobRow>) -> Result<Self, SessionError> {
        let job = |row: JobRow| {
            let id = row.id;
            let entry = JobFacts::from_row(row);
            let corrupt = || DbError::Corrupt(format!("job {id}'s status row is incomplete"));
            Ok((id, entry.ok_or_else(corrupt)?))
        };
        rows.into_iter()
            .map(job)
            .collect::<Result<_, DbError>>()
            .map(Self)
            .map_err(Into::into)
    }

    /// Add `read`'s jobs; returns their parents these do not hold.
    pub(crate) fn merge(&mut self, read: Self) -> Vec<JobId> {
        let mut parents: Vec<_> = read
            .0
            .values()
            .filter_map(|entry| entry.spec.parent)
            .collect();
        self.0.extend(read.0);
        parents.retain(|parent| !self.0.contains_key(parent));
        parents
    }

    /// Job `id`'s facts, as read back.
    pub(super) fn take(&mut self, id: JobId) -> Result<JobFacts, JobError> {
        self.0.remove(&id).ok_or(JobError::Unknown(id))
    }

    pub(super) fn into_iter(self) -> impl Iterator<Item = (JobId, JobFacts)> {
        self.0.into_iter()
    }
}

impl JobManager {
    /// The records that end what a stopped process left running interrupted, and
    /// the outputs they save.
    pub(crate) async fn interrupt_running(
        &self,
    ) -> Result<(Vec<(AgentId, SessionEvent)>, Vec<Prepared>), JobError> {
        let running =
            |(job, entry): (JobId, &JobFacts)| (Run(job, entry.invocation), entry.agent.clone());
        let running: Vec<_> = self.facts(|jobs| jobs.running().map(running).collect());
        let (mut interrupted, mut outputs) = (Vec::new(), Vec::new());
        for (run @ Run(job, _), agent) in running {
            let (change, output) = self
                .finished(run, ToolError::interrupted().into(), Vec::new())
                .await?
                .expect("an interruption has no output to keep");
            interrupted.push((agent, change.event(job)));
            outputs.extend(output);
        }
        Ok((interrupted, outputs))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::job::JobOutcome;
    use crate::job::tests::{answered, continued, reopen, resumes};
    use crate::{job::output, tool::ToolOutput};
    use skyhook_display::job::JobRole;
    use skyhook_display::job::{JOB_VIEW_SCHEMAS, JobState, JobTransition};
    use skyhook_display::tool::policy::CapabilitySet;
    use skyhook_tools::target::ExecutionLocation;
    use skyhook_worker::job::JobId;
    use std::assert_matches;

    /// An on-disk runtime, so `reopen` can open its journal again.
    async fn runtime() -> (
        tempfile::TempDir,
        JobManager,
        skyhook_display::identity::AgentId,
    ) {
        let crate::tests::TestRuntime {
            root, jobs, agent, ..
        } = crate::tests::TestRuntime::on_disk().await;
        (root, jobs, agent)
    }

    /// Abandon leases the way a process exit does: cancelled, never finalized.
    fn abandon(leases: impl Send + 'static) {
        std::thread::spawn(move || drop(leases)).join().unwrap();
    }

    #[tokio::test]
    async fn diagnostic_replay_filters_targets_per_viewer() {
        use serde_json::json;
        use skyhook_display::tool::policy::Capability;
        use skyhook_tools::diagnostic::{Cause, FailureSite, PartialContext, PartialDiagnostic};
        use skyhook_worker::diagnostic::{Effects, Operation, PathRole, Subject};
        use skyhook_worker::op::IoKind;

        let (root, jobs, agent) = runtime().await;
        let location = ExecutionLocation::named(
            "private-build-target".parse().unwrap(),
            "/srv/project".into(),
        );
        let context = PartialContext::new(Operation::Read, Subject::path("missing.txt"))
            .at(FailureSite::Execution(location))
            .effects(Effects::NotStarted)
            .path(PathRole::Requested, "./missing.txt")
            .path(PathRole::Resolved, "/srv/project/missing.txt");
        let diagnostic = PartialDiagnostic::new(
            context.clone(),
            Cause::Io(skyhook_worker::op::OsError {
                kind: IoKind::NotFound,
                code: Some(2),
                detail: None,
            }),
        )
        .resolve();
        let payload = json!({"path":"missing.txt", "text":"ordinary output\n"});
        let failed = jobs
            .test_create(&agent, crate::tests::job_spec("fixture"))
            .await;
        let error = ToolError::io(std::io::Error::from_raw_os_error(2))
            .context(context)
            .with_result(ToolOutput::new(payload));
        jobs.finish(failed, error.into()).await.unwrap();

        let privileged: CapabilitySet = [Capability::Targets].into_iter().collect();
        let restricted = CapabilitySet::default();
        // Alternating readers must never observe another capability's rendering.
        let views = async |jobs: &JobManager| {
            let mut views = Vec::new();
            for caps in [&privileged, &restricted, &privileged] {
                for field in [None, Some(skyhook_tools::output::FieldPointer::root())] {
                    let mut query = output::OutputArgs::new(failed);
                    query.field = field;
                    let view = jobs
                        .inspect_output(query, crate::job::CancellationToken::new(), caps)
                        .await
                        .unwrap();
                    assert_eq!(
                        view.to_string().contains("private-build-target"),
                        caps.contains(&Capability::Targets)
                    );
                    views.push(view);
                }
            }
            views
        };
        let live = views(&jobs).await;
        assert_eq!(live[0]["state"], "failed");
        assert_eq!(
            live[0]["error"],
            diagnostic.render(privileged.target_view())
        );
        let restored = reopen(jobs, root.path()).await;
        assert_eq!(views(&restored).await, live);
    }

    /// A journal whose transitions are out of lifecycle order is corrupt, not
    /// silently reinterpreted: one refused stops the session.
    #[tokio::test]
    async fn the_journal_refuses_a_transition_the_phase_does_not_admit() {
        let (_root, jobs, agent) = runtime().await;
        let lease = jobs
            .test_running(&agent, crate::tests::job_spec("exec"))
            .await;
        let regressed = SessionEvent::JobStateChanged {
            job: lease.id(),
            state: JobTransition::Running,
        };
        let before = jobs.store().records().len();
        let refused = jobs.store().append(agent, regressed).await;
        let sequence = RecordSeq::new(before as u64 + 1);
        let Err(SessionError::JournalFailed(failure)) = refused else {
            panic!("a refused transition stops the journal: {refused:?}");
        };
        assert_matches!(failure.as_ref(),
            SessionError::IllegalTransition { sequence: refused } if *refused == sequence);
        assert_eq!(jobs.store().records().len(), before);
        assert_eq!(
            jobs.snapshot(lease.id()).await.unwrap().state,
            JobState::Running
        );
    }

    /// A job is timed from its first run to its end, through waits for input, and
    /// anew from a later invocation; one that never ran stays unstarted.
    #[test]
    fn invocations_are_timed_from_their_first_run_to_their_end() {
        use JobTransition::{Pending, Running, WaitingInput};
        use RunTiming::{Since, Took, Unstarted};
        let agent = AgentId::root(skyhook_display::identity::SessionId::generate().unwrap());
        let (mut jobs, mut at) = (Jobs::default(), 0);
        let mut step = |jobs: &mut Jobs, job: u64, event: SessionEvent| {
            at += 1;
            let mut record = crate::session::tests::record(&agent, at, event);
            Arc::make_mut(&mut record).timestamp_millis = at as i64;
            let job = JobId::new(job).unwrap();
            assert_eq!(jobs.apply(&record).unwrap(), Some(job));
            let view = jobs.view(job).unwrap();
            (view.invocation, view.timing)
        };
        let created =
            |job| crate::session::tests::job_created(JobId::new(job).unwrap(), JobRole::Tool);
        let changed = |state| SessionEvent::JobStateChanged {
            job: JobId::new(1).unwrap(),
            state,
        };
        let finished = |job, state| SessionEvent::JobFinished {
            job: JobId::new(job).unwrap(),
            state,
            diagnostic: None,
            images: Vec::new(),
        };
        let (first, _) = step(&mut jobs, 1, created(1));
        for (event, timing) in [
            (changed(Pending), Unstarted),
            (changed(Running), Since(3)),
            (changed(WaitingInput), Since(3)),
            (changed(Running), Since(3)),
            (finished(1, JobEnd::Completed), Took { since: 3, until: 6 }),
        ] {
            assert_eq!(step(&mut jobs, 1, event), (first, timing));
        }
        let (rerun, timing) = step(&mut jobs, 1, changed(Running));
        assert!(rerun != first && timing == Since(7));
        step(&mut jobs, 2, created(2));
        let cancelled = step(&mut jobs, 2, finished(2, JobEnd::Cancelled));
        assert_eq!(cancelled.1, Unstarted);
    }

    #[tokio::test]
    async fn agent_views_hide_pending_authorization() {
        let (_root, jobs, agent) = crate::job::tests::runtime().await;
        let capabilities = CapabilitySet::default();
        let job = jobs
            .test_pending(&agent, crate::tests::job_spec("exec"))
            .await
            .into_test_id();
        for jobs in [jobs.clone(), jobs.test_replay()] {
            let pending = jobs.snapshot(job).await.unwrap();
            assert_eq!(
                pending.metadata_view(&capabilities).into_value()["state"],
                "queued"
            );
        }
        let schema = JOB_VIEW_SCHEMAS.view.to_string();
        assert!(!schema.contains("\"pending\""));
    }

    #[tokio::test]
    async fn restore_interrupts_active_jobs_and_advances_ids() {
        let (root, manager, agent) = runtime().await;
        let named = ExecutionLocation::named("build".parse().unwrap(), "/srv/project".into());
        let mut leases = Vec::new();
        // Unfinished registered captures must not be presented as a structured result.
        for (location, field, kind, bytes) in [
            (
                ExecutionLocation::root(".".into()),
                "/result/stdout",
                skyhook_tools::output::CaptureKind::Text,
                "prefix\n",
            ),
            (
                named.clone(),
                "/result/custom",
                skyhook_tools::output::CaptureKind::Json,
                "{\"partial\":",
            ),
        ] {
            let spec = JobSpec {
                background: true,
                location,
                ..crate::tests::job_spec("exec")
            };
            let lease = manager.test_running(&agent, spec).await;
            manager
                .output(lease.id())
                .await
                .test_capture(field, kind, bytes.as_bytes());
            leases.push(lease);
        }
        // A creation no manager ever ran, as a crash leaves it.
        let created = crate::session::tests::job_created(JobId::new(3).unwrap(), JobRole::Tool);
        manager
            .store()
            .append(agent.clone(), created)
            .await
            .unwrap();
        abandon(leases);
        let restored = reopen(manager, root.path()).await;
        let crashed = restored.snapshot(JobId::new(3).unwrap()).await.unwrap();
        assert_eq!(crashed.state, JobState::Interrupted);
        let cause = crashed.diagnostic.map(|diagnostic| diagnostic.cause);
        assert_eq!(cause, Some(skyhook_tools::diagnostic::Cause::Interrupted));
        for (job, field, location) in [
            (1, "/result/stdout", ExecutionLocation::root(".".into())),
            (2, "/result/custom", named),
        ] {
            let id = JobId::new(job).unwrap();
            let args = output::OutputArgs::new(id);
            let view = restored
                .present_output(args, &CapabilitySet::default())
                .await
                .unwrap();
            assert_eq!(view.get("result"), None);
            let capture = serde_json::json!({"field":field,"complete":false});
            assert_eq!(view["presentation"]["captures"][0], capture);
            let snapshot = restored.snapshot(id).await.unwrap();
            assert_eq!(
                (snapshot.state, snapshot.spec.location.clone()),
                (JobState::Interrupted, location)
            );
        }
        let next = restored
            .create(&agent, crate::tests::job_spec("next"))
            .await
            .unwrap();
        assert_eq!(next.id().get(), 4);
    }

    fn outcome_image() -> skyhook_media::ImageRef {
        skyhook_media::ImageRef {
            file: Some("historical-image".into()),
            format: skyhook_media::ImageFormat::Png,
            blob: skyhook_media::BlobRef::of(OUTCOME_IMAGE),
        }
    }

    const OUTCOME_IMAGE: &[u8] = b"historical image";

    async fn stored_projection(jobs: &JobManager, id: JobId) -> serde_json::Value {
        jobs.entry(id, |entry| {
            let finished = entry.finished();
            let diagnostic = finished.and_then(|finished| finished.diagnostic.as_ref());
            serde_json::json!({
                "state": entry.state(),
                "images": finished.map_or(&[][..], |finished| finished.images.as_slice()),
                "error": diagnostic.map(|diagnostic| diagnostic.render(CapabilitySet::default().target_view())),
                "denied": diagnostic.is_some_and(|diagnostic| diagnostic.is_denial()),
                "pending": entry.unacknowledged(),
                "resumable": entry.restart().is_some(),
            })
        })
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn outcome_application_live_replay_and_interrupted_cancellation_matrix() {
        enum Case {
            Completed,
            Failed,
            FailedWithResult,
            Denied,
            CancelledWithResult,
            Interrupted,
            /// Nothing runs to stop: the cancellation settles at its grace.
            InterruptedThenCancelled,
        }
        let (_root, jobs, agent) = crate::job::tests::runtime().await;
        jobs.store().store_blob(OUTCOME_IMAGE).await.unwrap();
        let mut projections = Vec::new();
        for case in [
            Case::Completed,
            Case::Failed,
            Case::FailedWithResult,
            Case::Denied,
            Case::CancelledWithResult,
            Case::Interrupted,
            Case::InterruptedThenCancelled,
        ] {
            let id = jobs
                .test_resumable(agent.clone(), "outcome", serde_json::Value::Null)
                .await;
            let asked = crate::job::tests::asked_by(id, "partial");
            jobs.request_input(id, asked).await.unwrap();
            let result = || {
                ToolOutput::new(serde_json::json!({"result":"saved"}))
                    .with_images(vec![outcome_image()])
            };
            let outcome = match case {
                Case::Completed => JobOutcome::Completed(result().into()),
                Case::Failed => ToolError::failed("failed").into(),
                Case::FailedWithResult => ToolError::failed("partial failure")
                    .with_result(result())
                    .into(),
                Case::Denied => ToolError::denied("denied").into(),
                Case::CancelledWithResult => ToolError::cancelled().with_result(result()).into(),
                Case::Interrupted | Case::InterruptedThenCancelled => {
                    ToolError::interrupted().into()
                }
            };
            jobs.finish(id, outcome).await.unwrap();
            if let Case::InterruptedThenCancelled = case {
                let (settled, _) = crate::tests::expire(
                    jobs.wait_settled(id),
                    async { jobs.cancel(id).await.unwrap() },
                    crate::job::cancellation::CANCELLATION_GRACE,
                )
                .await;
                settled.unwrap();
            }
            let projection = stored_projection(&jobs, id).await;
            // Input resumes an agent job however it ended.
            assert_eq!(projection["resumable"], true);
            // The saved payload is never replaced by the in-memory question.
            if matches!(
                case,
                Case::Completed | Case::FailedWithResult | Case::CancelledWithResult
            ) {
                let document = jobs.output(id).await.test_document().unwrap();
                assert_eq!(document["result"], serde_json::json!({"result":"saved"}));
            }
            projections.push((id, projection));
        }
        let replay = jobs.test_replay();
        for (id, projection) in projections {
            assert_eq!(projection, stored_projection(&replay, id).await);
        }
    }

    /// A job is let go once nothing keeps it, and reads back as it was held: a
    /// settled script stays held while a job it launched runs, and goes with it.
    #[tokio::test]
    async fn a_job_let_go_reads_back_as_it_was_held() {
        let (_root, jobs, agent) = runtime().await;
        let script = jobs
            .test_running(&agent, crate::tests::job_spec("script"))
            .await;
        let spec = JobSpec {
            parent: Some(script.id()),
            ..crate::tests::job_spec("exec")
        };
        let launched = jobs.test_running(&agent, spec).await;
        jobs.test_finish(script.id(), serde_json::json!("done"))
            .await;
        jobs.test_claim(script.id()).await.unwrap();
        let script = script.id();
        let held = |jobs: &JobManager| {
            jobs.facts(|jobs| jobs.get(script).map(|entry| entry.journaled(script)))
        };
        let before = (
            held(&jobs).expect("held for the job it launched"),
            jobs.snapshot(script).await.unwrap(),
        );
        jobs.test_finish(launched.id(), Value::Null).await;
        jobs.test_claim(launched.id()).await.unwrap();
        assert_eq!(held(&jobs), None);
        let mut settled = Settled::read(&jobs.store().test_journal(), &[script]).unwrap();
        let read = settled.take(script).unwrap();
        assert_eq!(
            (read.journaled(script), jobs.snapshot(script).await.unwrap()),
            before
        );
    }

    /// A process exit records no cancellation: reopened, a continue restarts the
    /// child it left running and the one that had failed, as the journal has them.
    #[tokio::test]
    async fn a_process_exit_leaves_its_children_restartable() {
        let (root, jobs, agent) = runtime().await;
        let launch = async || {
            let launched = jobs.test_agent(&agent, crate::tests::job_spec("agent"), resumes());
            launched.await.0
        };
        let (running, failed) = (launch().await, launch().await.into_test_id());
        jobs.finish(failed, ToolError::failed("failed").into())
            .await
            .unwrap();
        let children = [running.id(), failed];
        abandon(running);
        let jobs = reopen(jobs, root.path()).await;
        for id in children {
            jobs.test_resume_with(id, resumes());
        }
        assert_eq!(continued(&jobs).await, children);
        for id in children {
            assert_eq!(answered(&jobs, id).await, JobState::Completed);
        }
    }

    /// The replies and the states of `job` that `owner` has pending.
    async fn pending_for(
        jobs: &JobManager,
        owner: &AgentId,
        job: JobId,
    ) -> (Vec<MessageSeq>, Vec<JobState>) {
        let receipt = jobs.pending_delivery(owner).await.unwrap();
        let messages = receipt.messages().iter().map(|message| message.message);
        let envelopes = (receipt.envelopes().iter())
            .filter(|envelope| envelope.id == job)
            .map(|envelope| envelope.state);
        (messages.collect(), envelopes.collect())
    }

    /// A release lets go of a held child: the reply it made for its call, and
    /// those after, are delivered with its completion, live and after reopening.
    #[tokio::test]
    async fn released_child_delivers_its_replies_and_completion_to_its_owner() {
        use crate::job::tests::commit;
        let (root, jobs, owner) = runtime().await;
        let (lease, child) = jobs
            .test_agent(&owner, crate::tests::job_spec("agent"), resumes())
            .await;
        let job = lease.into_test_id();
        jobs.finish(job, ToolError::interrupted().into())
            .await
            .unwrap();
        let held = commit(&jobs, &child, job, "held").await;
        assert!(!jobs.has_pending(&owner));
        jobs.test_release(&owner).await;
        jobs.send(job, serde_json::json!("resume")).await.unwrap();
        let reply = commit(&jobs, &child, job, "released").await;
        jobs.send(job, serde_json::json!("finish")).await.unwrap();
        crate::tests::bounded(jobs.wait_settled(job)).await.unwrap();
        let expected = (vec![held, reply], vec![JobState::Completed]);
        assert_eq!(pending_for(&jobs, &owner, job).await, expected);
        let reopened = reopen(jobs, root.path()).await;
        assert_eq!(pending_for(&reopened, &owner, job).await, expected);
    }

    /// A restart before a foreground call returns lets go of the call, whether its
    /// child was still running or its result unread. The reply reaches the owner
    /// once: as an event beside the completion while the child still ran, or in
    /// the unread result that saved it.
    #[tokio::test]
    async fn a_restart_before_a_foreground_call_returns_delivers_its_replies_once() {
        use crate::job::tests::{commit, saved_replies};
        for finished in [false, true] {
            let (root, jobs, owner) = runtime().await;
            let (lease, child) = jobs
                .test_agent(&owner, crate::tests::job_spec("agent"), resumes())
                .await;
            let job = lease.id();
            let reply = commit(&jobs, &child, job, "progress").await;
            if finished {
                jobs.test_reply(job, "done").await;
            }
            assert!(!jobs.has_pending(&owner));
            abandon(lease);
            let jobs = reopen(jobs, root.path()).await;
            let settle = |state: &CoreState| {
                Ok::<_, SessionError>(crate::session::Plan::journal(state.jobs.reopened()))
            };
            jobs.store().commit(Command::Journal, settle).await.unwrap();
            if !finished {
                assert_eq!(pending_for(&jobs, &owner, job).await, (vec![reply], vec![]));
                jobs.test_resume_with(job, resumes());
                jobs.send(job, serde_json::json!("resume")).await.unwrap();
                jobs.send(job, serde_json::json!("finish")).await.unwrap();
                crate::tests::bounded(jobs.wait_settled(job)).await.unwrap();
            }
            let (events, saved) = match finished {
                false => (vec![reply], vec![]),
                true => (vec![], vec!["progress"]),
            };
            for jobs in [jobs.clone(), jobs.test_replay()] {
                let expected = (events.clone(), vec![JobState::Completed]);
                assert_eq!(pending_for(&jobs, &owner, job).await, expected);
                assert_eq!(saved_replies(&jobs, job).await, saved);
            }
        }
    }

    /// Asking lets go of the model's call blocked on a foreground child: the
    /// child's own call, which returns it unfinished and presents nothing, or the
    /// call of the script whose own call waits on the child, which keeps waiting.
    /// Either way the replies queued for the call, then the question, report to
    /// the owner, live and on replay. Reopening keeps the replies pending.
    #[tokio::test]
    async fn an_asking_foreground_child_reports_its_replies_then_its_question() {
        use crate::job::tests::{ask, commit};
        for scripted in [false, true] {
            let (root, jobs, owner) = runtime().await;
            let spec = JobSpec {
                role: JobRole::Script,
                ..crate::tests::job_spec("script")
            };
            let script = match scripted {
                true => Some(jobs.test_running(&owner, spec).await),
                false => None,
            };
            let parent = script.as_ref().map(crate::job::JobLease::id);
            let (lease, child) = jobs
                .test_agent(
                    &owner,
                    JobSpec {
                        parent,
                        ..crate::tests::job_spec("agent")
                    },
                    resumes(),
                )
                .await;
            let job = lease.id();
            let reply = commit(&jobs, &child, job, "progress").await;
            assert!(!jobs.has_pending(&owner));
            ask(&jobs, job, "pick").await;
            let moved = parent.unwrap_or(job);
            let expected = (vec![reply], vec![JobState::WaitingInput]);
            for jobs in [jobs.clone(), jobs.test_replay()] {
                assert!(jobs.is_background(moved).await.unwrap());
                assert_eq!(jobs.is_background(job).await.unwrap(), !scripted);
                assert_eq!(pending_for(&jobs, &owner, job).await, expected);
            }
            if !scripted {
                let (returned, presented) = crate::tests::bounded(jobs.wait_foreground(job, None))
                    .await
                    .unwrap();
                assert_eq!(returned.state, JobState::WaitingInput);
                assert!(presented.is_none());
            }
            abandon((lease, script));
            let jobs = reopen(jobs, root.path()).await;
            let settle = |state: &CoreState| {
                Ok::<_, SessionError>(crate::session::Plan::journal(state.jobs.reopened()))
            };
            jobs.store().commit(Command::Journal, settle).await.unwrap();
            assert_eq!(pending_for(&jobs, &owner, job).await.0, vec![reply]);
        }
    }
}
