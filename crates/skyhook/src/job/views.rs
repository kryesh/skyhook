//! Job presentation and live metadata queries.
use super::*;
use skyhook_display::session::StateJob;
use skyhook_tools::diagnostic::DiagnosticViewer;

/// An agent's live work, as an interrupt and a `wait` each need to see it.
#[derive(Default)]
pub(crate) struct LiveWork {
    /// A foreground child agent that an interrupt retains: one no blocking job
    /// launched, as cancelling that job would cancel it too.
    pub(crate) children: bool,
    /// Foreground non-agent jobs. They hold the turn and have no resume point, so an
    /// interrupt cancels them; retained children and background work survive it.
    pub(crate) blocking: Vec<JobId>,
    /// A foreground job, child agents included, that is working: neither parked in
    /// a `wait` nor suspended. While one exists the agent cannot act, so a `wait`
    /// defers to it.
    pub(crate) holding: Option<JobId>,
}

/// What a `wait` decides on, as its owner's jobs stand.
pub(crate) enum Waiting {
    /// Its caller was cancelled.
    Cancelled,
    /// Foreground work holds the agent, which cannot act until it returns.
    Deferred,
    Open {
        /// Another call of the model's response that called it has ended.
        answered: bool,
        /// Something is pending that the caller has not been shown yet.
        unseen: bool,
        /// The input revision a script caller was last shown; the model is shown
        /// input at its request boundary instead.
        seen_input: Option<u64>,
        /// The newest pending stamp, which a script shown this decision has seen.
        stamp: u64,
    },
}

impl Jobs {
    pub(crate) fn live_work(&self, owner: &AgentId) -> LiveWork {
        // A job parked in a `wait`, and the same agent's jobs hosting it, are waiting
        // for events rather than doing work. Deferring to them would make concurrent
        // waits each sleep until the other ended.
        let mut parked = std::collections::HashSet::new();
        let waits = (self.live(owner))
            .filter(|(_, entry)| matches!(entry.role, RoleState::Wait { parked: true }));
        for (id, _) in waits {
            let mut next = Some(id);
            while let Some(job) = next.filter(|job| parked.insert(*job)) {
                next = (self.get(job))
                    .and_then(|entry| entry.spec.parent)
                    .filter(|host| self.get(*host).is_some_and(|host| &host.agent == owner));
            }
        }
        let mut work = LiveWork::default();
        for (id, entry) in self.live(owner) {
            if effectively_background(self, id) {
                continue;
            }
            match entry.child() {
                Some(_) if !launched_by_blocking(self, entry) => work.children = true,
                Some(_) => {}
                None => work.blocking.push(id),
            }
            if !parked.contains(&id) && !entry.suspended() {
                work.holding.get_or_insert(id);
            }
        }
        work
    }
}

impl Jobs {
    /// Whether `owner` still waits in the foreground on a child agent's job besides
    /// `job`: one no cancellation is already ending.
    pub(crate) fn waits_on_another_child(&self, owner: &AgentId, job: JobId) -> bool {
        (self.live(owner)).any(|(id, entry)| {
            id != job
                && entry.child().is_some()
                && !entry.cancelling()
                && !effectively_background(self, id)
                && !launched_by_blocking(self, entry)
        })
    }
}

/// Whether `entry` descends from blocking work: a live non-agent job of the same
/// agent, foreground wherever `entry` is.
pub(super) fn launched_by_blocking(jobs: &Jobs, entry: &JobFacts) -> bool {
    let mut next = entry.spec.parent.and_then(|parent| jobs.get(parent));
    while let Some(host) = next.filter(|host| host.agent == entry.agent) {
        if host.live() && host.child().is_none() {
            return true;
        }
        next = host.spec.parent.and_then(|parent| jobs.get(parent));
    }
    false
}

/// What releasing `links` journals: they go on in the background, so waits on
/// them return and their outcomes report through delivery.
pub(crate) fn release_records(links: &[(JobId, AgentId)]) -> Vec<(AgentId, SessionEvent)> {
    let released =
        |(job, owner): &(JobId, AgentId)| (owner.clone(), SessionEvent::JobReleased { job: *job });
    links.iter().map(released).collect()
}

/// Whether `id` or any ancestor launched by the same agent is background: a
/// foreground call inside a background script does not hold the agent either.
/// Stops at the agent boundary, whose launch mode belongs to the parent agent.
pub(super) fn effectively_background(jobs: &Jobs, id: JobId) -> bool {
    let mut next = jobs.get(id);
    while let Some(entry) = next {
        if entry.background {
            return true;
        }
        next = entry
            .spec
            .parent
            .and_then(|parent| jobs.get(parent))
            .filter(|parent| parent.agent == entry.agent);
    }
    false
}

/// The script hosting a `wait`, with what it was last shown across its waits.
fn script_host(jobs: &Jobs, caller: JobId) -> Option<(JobId, Option<WaitFloor>)> {
    let host = jobs.get(caller)?.spec.parent?;
    match jobs.get(host)?.role {
        RoleState::Script { wait_floor } => Some((host, wait_floor)),
        _ => None,
    }
}

impl Jobs {
    /// What hosts are shown of `job`.
    pub(crate) fn view(&self, job: JobId) -> Option<JobEnvelope> {
        Some(self.get(job)?.envelope(job))
    }

    /// Whether `job`, a `wait`, has parked: its deadline is set.
    #[cfg(test)]
    pub(crate) fn parked(&self, job: JobId) -> bool {
        let parked = |entry: &JobFacts| matches!(entry.role, RoleState::Wait { parked: true });
        self.get(job).is_some_and(parked)
    }

    /// What hosts are shown of every held job.
    pub(crate) fn views(&self) -> std::collections::BTreeMap<JobId, JobEnvelope> {
        (self.iter())
            .map(|(job, entry)| (job, entry.envelope(job)))
            .collect()
    }

    /// The links new input breaks, with their owners: `root`'s suspended
    /// foreground child invocations, and every live one of `holders`, whatever
    /// its phase.
    pub(crate) fn releases(&self, root: &AgentId, holders: &[AgentId]) -> Vec<(JobId, AgentId)> {
        let held = (holders.iter())
            .flat_map(|holder| self.live(holder))
            .chain(self.live(root).filter(|(_, entry)| entry.suspended()));
        let links: std::collections::BTreeMap<_, _> = held
            .filter(|(id, entry)| entry.child().is_some() && !effectively_background(self, *id))
            .map(|(id, entry)| (id, entry.agent.clone()))
            .collect();
        links.into_iter().collect()
    }

    /// Whether a child message or completion/question is ready, without reserving it.
    pub(crate) fn has_pending(&self, owner: &AgentId) -> bool {
        self.newest_pending(owner).is_some()
    }

    /// Whether any of `jobs` has no cancellation under way.
    pub(crate) fn uncancelled(&self, jobs: &[JobId]) -> bool {
        let mut entries = jobs.iter().filter_map(|job| self.get(*job));
        entries.any(|entry| !entry.cancelling())
    }

    pub(crate) fn has_live(&self, owner: &AgentId) -> bool {
        self.live(owner).next().is_some()
    }

    /// Stop every child invocation that has yet to take the work that begins it,
    /// as an interrupt stops a running turn, whether or not its owner has a loop;
    /// returns how many it stopped.
    pub(crate) fn preempt_unbegun(&mut self) -> usize {
        let jobs = self.starting_in(Start::Pending).collect::<Vec<_>>();
        for &job in &jobs {
            self.modify(job, |entry, _| {
                entry
                    .child_mut()
                    .map(|child| child.start = Start::Preempted)
            });
        }
        jobs.len()
    }

    /// The running jobs whose child invocation an interrupt stopped before it began.
    pub(crate) fn preempted(&self) -> impl Iterator<Item = JobId> {
        self.starting_in(Start::Preempted)
    }

    fn starting_in(&self, start: Start) -> impl Iterator<Item = JobId> {
        let at = |entry: &JobFacts| {
            entry.end().is_none() && entry.child().is_some_and(|child| child.start == start)
        };
        self.select(at).into_iter().map(|(id, _)| id)
    }

    /// Let the invocations an interrupt stopped before they began begin; returns
    /// how many.
    pub(super) fn resume_preempted(&mut self) -> usize {
        let jobs: Vec<_> = self.preempted().collect();
        for &job in &jobs {
            self.modify(job, |entry, _| {
                entry.child_mut().map(|child| child.start = Start::Pending)
            });
        }
        jobs.len()
    }

    /// Mark `caller`, a `wait`, parked: concurrent waits do not defer to it.
    pub(crate) fn park(&mut self, caller: JobId) {
        self.modify(caller, |entry, _| {
            if let RoleState::Wait { parked } = &mut entry.role {
                *parked = true;
            }
        });
    }

    /// How `owner`'s jobs decide a `wait` by `caller`: foreground work defers it;
    /// a script is shown each pending delivery once; and the model is also woken by
    /// another call of its own response that ended, with or without a job, whose
    /// outcome then returns with this batch.
    pub(crate) fn waiting(&self, owner: &AgentId, caller: JobId) -> Waiting {
        let Some(entry) = self.get(caller).filter(|entry| !entry.cancel_requested()) else {
            return Waiting::Cancelled;
        };
        if self.live_work(owner).holding.is_some() {
            return Waiting::Deferred;
        }
        let floor = script_host(self, caller).map(|(_, floor)| floor);
        // The caller's own result commits only once it has returned.
        let answered = floor.is_none()
            && (entry.spec.origin.as_ref())
                .is_some_and(|origin| self.answered.get(owner) == Some(&origin.message));
        let since = floor.flatten().map_or(0, |floor| floor.stamp);
        let pending = self
            .newest_pending(owner)
            .is_some_and(|stamp| stamp > since);
        Waiting::Open {
            answered,
            unseen: pending,
            seen_input: floor.flatten().map(|floor| floor.input),
            stamp: self.stamps.now(),
        }
    }

    /// Whether `job` still holds its agent: live, and its own call waits on it.
    pub(crate) fn blocks(&self, job: JobId) -> bool {
        self.get(job)
            .is_some_and(|entry| entry.live() && !entry.background)
    }

    /// Whether background work of `owner` has an outcome or a question pending for it:
    /// what a blocked foreground call moves aside for. A child's progress reply is not.
    pub(crate) fn notified(&self, owner: &AgentId) -> bool {
        (self.pending(owner)).any(|(id, entry)| {
            entry.lifecycle_pending().is_some() && effectively_background(self, id)
        })
    }

    /// Record what a script's `wait` by `caller` was shown, so it is not told twice.
    pub(crate) fn shown(&mut self, caller: JobId, shown: WaitFloor) {
        let Some((host, _)) = script_host(self, caller) else {
            return;
        };
        self.modify(host, |host, _| {
            if let RoleState::Script { wait_floor } = &mut host.role {
                *wait_floor = Some(shown);
            }
        });
    }
}

/// The job as a view that could not present its output shows it: why not.
pub(crate) fn unpresentable_view<'a>(
    envelope: &JobEnvelope,
    viewer: impl Into<DiagnosticViewer<'a>>,
    error: &crate::tool::ToolError,
) -> JobView {
    JobView {
        id: Some(envelope.id),
        state: Some(envelope.state.presented()),
        error: Some(error.diagnostic().render_for(viewer.into())),
        ..JobView::default()
    }
}

impl JobManager {
    /// Inspect launch provenance without claiming output or changing delivery state.
    pub(crate) fn active_launches(
        &self,
        agent: &AgentId,
    ) -> Vec<(JobId, Option<skyhook_display::session::ModelCallOrigin>)> {
        self.facts(|jobs| {
            let mut launches = Vec::new();
            for (id, entry) in jobs.unfinished(agent) {
                let mut current = entry;
                let origin = loop {
                    if &current.agent != agent {
                        break None;
                    }
                    if let Some(origin) = &current.spec.origin {
                        break Some(origin.clone());
                    }
                    let Some(parent) = current.spec.parent.and_then(|id| jobs.get(id)) else {
                        break None;
                    };
                    current = parent;
                };
                launches.push((id, origin));
            }
            launches
        })
    }

    /// The committed response whose call launched job `id` directly.
    pub(crate) async fn call_origin(
        &self,
        id: JobId,
    ) -> Option<skyhook_display::session::MessageSeq> {
        let origin = self.entry(id, |entry| Some(entry.spec.origin.as_ref()?.message));
        origin.await.ok().flatten()
    }

    pub async fn snapshot(&self, id: JobId) -> Result<JobEnvelope, JobError> {
        self.entry(id, |entry| entry.envelope(id)).await
    }

    /// The schema job `id`'s result follows, when its invocation declares one.
    pub(crate) async fn output_schema(&self, id: JobId) -> Result<Option<Arc<Value>>, JobError> {
        self.entry(id, |entry| entry.spec.output_schema.clone())
            .await
    }

    /// The token job `id` runs under, while it can still run.
    pub(crate) async fn cancellation_token(
        &self,
        id: JobId,
    ) -> Result<CancellationToken, JobError> {
        let handles = self.entry(id, |entry| {
            entry.live.handles.as_ref().map(|h| h.cancellation.clone())
        });
        handles.await?.ok_or(JobError::AlreadyTerminal(id))
    }

    /// Every job of `owner`, in id order: held, or as the journal leaves it. A
    /// read of the owner's whole history.
    #[cfg(test)]
    pub(crate) async fn list(&self, owner: &AgentId) -> Result<Vec<JobEnvelope>, JobError> {
        let (jobs, _) = self.newest(owner, Vec::new(), usize::MAX).await?;
        Ok(jobs)
    }

    /// The newest `limit` of `owner`'s jobs but those `except` names, in id order,
    /// and how many older ones there are.
    pub(crate) async fn newest(
        &self,
        owner: &AgentId,
        except: Vec<JobId>,
        limit: usize,
    ) -> Result<(Vec<JobEnvelope>, usize), JobError> {
        let owner = owner.clone();
        self.listed_with(move |journal| journal.newest_jobs(&owner, &except, limit))
            .await
    }

    /// `owner`'s unfinished jobs, in id order.
    pub fn active(&self, owner: &AgentId) -> Vec<JobEnvelope> {
        self.facts(|jobs| {
            (jobs.unfinished(owner))
                .map(|(id, entry)| entry.envelope(id))
                .collect()
        })
    }

    /// Current request-time state.
    pub(crate) fn active_states(
        &self,
        owner: &AgentId,
        capabilities: &CapabilitySet,
        now_millis: i64,
    ) -> Vec<StateJob> {
        self.facts(|jobs| {
            (jobs.unfinished(owner))
                .map(|(id, _)| progress::active_job(id, jobs, capabilities, now_millis))
                .collect()
        })
    }

    pub(crate) fn is_effectively_background(&self, id: JobId) -> Result<bool, JobError> {
        self.facts(|jobs| {
            if !jobs.contains(id) {
                return Err(JobError::Unknown(id));
            }
            Ok(effectively_background(jobs, id))
        })
    }

    pub async fn is_background(&self, id: JobId) -> Result<bool, JobError> {
        self.entry(id, |entry| entry.background).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn active_launches_stop_at_agent_boundaries_and_prefer_the_nearest_call() {
        let (root, jobs, agent) = super::super::tests::runtime().await;
        // Origins name committed assistant calls.
        let call = async |agent: &AgentId, id: &str| {
            let call = skyhook_display::provider::protocol::ToolCall::new(
                id,
                "agent",
                serde_json::json!({}),
            )
            .unwrap();
            let message = skyhook_display::session::Message::Assistant(vec![
                skyhook_display::provider::protocol::AssistantItem::tool_call(id, 0, call),
            ]);
            let event = skyhook_display::session::SessionEvent::MessageCommitted { message };
            skyhook_display::session::ModelCallOrigin {
                message: jobs.test_append(agent.clone(), event).await.message(),
                call_id: id.into(),
            }
        };
        let root_origin = call(&agent, "delegate").await;
        let spec = |tool, parent, origin| JobSpec {
            parent,
            origin,
            ..crate::tests::job_spec(tool)
        };
        let owner = JobSpec {
            role: JobRole::Agent,
            ..spec("agent", None, Some(root_origin.clone()))
        };
        let owner = jobs.test_lease(&agent, owner).await;
        let store = jobs.store();
        let child_agent =
            crate::session::tests::start_child(store, &agent, 1, Some(owner.id()), root.path())
                .await;
        let child_origin = call(&child_agent, "child-script").await;
        let host = jobs
            .test_lease(&child_agent, spec("host-started", Some(owner.id()), None))
            .await;
        assert_eq!(jobs.active_launches(&child_agent), vec![(host.id(), None)]);
        let script = spec("script", Some(owner.id()), Some(child_origin.clone()));
        let child = jobs.test_lease(&child_agent, script).await;
        let shell = jobs
            .test_lease(&child_agent, spec("exec", Some(child.id()), None))
            .await;
        assert_eq!(
            jobs.active_launches(&agent),
            vec![(owner.id(), Some(root_origin))]
        );
        assert_eq!(
            jobs.active_launches(&child_agent),
            vec![
                (host.id(), None),
                (child.id(), Some(child_origin.clone())),
                (shell.id(), Some(child_origin))
            ]
        );
    }

    /// What a script was shown depends only on what was pending when it looked, not
    /// on when the wake revision catches up: a notification becomes pending before
    /// its wake is forwarded, and must not be reported to the same script twice.
    #[tokio::test]
    async fn a_script_is_shown_each_pending_notification_once() {
        let runtime = crate::tests::TestRuntime::new().await;
        let (jobs, root) = (&runtime.jobs, &runtime.agent);
        let complete = async |value: &str| {
            let spec = JobSpec {
                background: true,
                ..crate::tests::job_spec("fixture")
            };
            let id = jobs.test_running(root, spec).await.into_test_id();
            let value = crate::tool::ToolOutput::new(serde_json::json!({"value": value}));
            jobs.finish(id, JobOutcome::Completed(value.into()))
                .await
                .unwrap();
        };
        let script = JobSpec {
            role: JobRole::Script,
            ..crate::tests::job_spec("script")
        };
        let script = jobs.test_create(root, script).await;
        let wait = || JobSpec {
            role: JobRole::Wait,
            ..crate::tests::job_spec("wait")
        };
        let hosted = || JobSpec {
            parent: Some(script),
            ..wait()
        };
        let unseen = async |caller: JobId, shown: bool| {
            let root = root.clone();
            let decide = move |state: &mut crate::session::CoreState| {
                state.jobs.park(caller);
                let Waiting::Open { unseen, stamp, .. } = state.jobs.waiting(&root, caller) else {
                    return false;
                };
                if shown {
                    state.jobs.shown(caller, WaitFloor { stamp, input: 0 });
                }
                unseen
            };
            runtime.store.live(decide).await
        };
        complete("first").await;
        let first = jobs.test_create(root, hosted()).await;
        assert!(unseen(first, true).await);
        let second = jobs.test_create(root, hosted()).await;
        assert!(!unseen(second, false).await);
        complete("second").await;
        assert!(unseen(second, false).await);
        // A model caller has no script floor: its request boundary consumes instead.
        let model = jobs.test_create(root, wait()).await;
        assert!(unseen(model, false).await);
    }
}
