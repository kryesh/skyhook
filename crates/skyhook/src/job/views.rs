//! Job presentation and live metadata queries.
use super::*;
use skyhook_config::target::TargetRef;
use skyhook_display::job::JobOwner;
use skyhook_display::session::StateJob;
use skyhook_tools::diagnostic::DiagnosticViewer;

/// Jobs to list across the session or for one owner, including calls made by scripts.
#[derive(Default)]
pub(crate) struct JobFilter {
    pub owner: Option<AgentId>,
    pub tool: Option<String>,
    pub before: Option<JobId>,
    pub except: Vec<JobId>,
}

impl JobFilter {
    pub(crate) fn owned(owner: &AgentId) -> Self {
        Self {
            owner: Some(owner.clone()),
            ..Self::default()
        }
    }
}

/// An agent's live work as an interrupt sees it.
#[derive(Default)]
pub(crate) struct LiveWork {
    /// The foreground child agents an interrupt retains: those no blocking job
    /// launched, as cancelling that job would cancel them too.
    pub(crate) children: Vec<JobId>,
    /// Foreground non-agent jobs. They hold the turn and have no resume point, so an
    /// interrupt cancels them; retained children and background work survive it.
    pub(crate) blocking: Vec<JobId>,
}

/// What resolves a `wait`. Model calls share a request boundary; a script
/// reports each event only once across its waits.
pub(crate) enum Waiting {
    Cancelled,
    Model,
    Script(JobId, WaitFloor),
}

impl Jobs {
    pub(crate) fn live_work(&self, owner: &AgentId) -> LiveWork {
        let mut work = LiveWork::default();
        for (id, entry) in self.live(owner) {
            if effectively_background(self, id) {
                continue;
            }
            match entry.child() {
                Some(_) if !launched_by_blocking(self, entry) => work.children.push(id),
                Some(_) => {}
                None => work.blocking.push(id),
            }
        }
        work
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

impl Jobs {
    /// What hosts are shown of `job`.
    pub(crate) fn view(&self, job: JobId) -> Option<JobEnvelope> {
        Some(self.get(job)?.envelope(job))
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
        // An agent whose script has ended holds nothing.
        let held = (holders.iter())
            .filter(|holder| !self.orphan(holder))
            .flat_map(|holder| self.live(holder))
            .chain(self.live(root).filter(|(_, entry)| entry.suspended()));
        // What a script issued that has ended reports to nobody.
        let links: std::collections::BTreeMap<_, _> = held
            .filter(|(id, entry)| entry.child().is_some() && !effectively_background(self, *id))
            .filter(|(_, entry)| !self.orphaned(entry))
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

    /// An unfinished job keeps the session open, as does an interrupted call
    /// holding input for a child it has yet to install.
    pub(crate) fn keeps_open(&self) -> bool {
        let mut live = self.owners().flat_map(|owner| self.live(owner));
        live.any(|(_, entry)| {
            entry.end().is_none()
                || entry
                    .live
                    .handles
                    .as_ref()
                    .is_some_and(|handles| !handles.pending.is_empty())
        })
    }

    /// Stop every child invocation that has yet to take the work that begins it,
    /// as an interrupt stops a running turn, whether or not its owner has a loop;
    /// returns how many it stopped.
    pub(crate) fn preempt_unbegun(&mut self) -> usize {
        let unbegun = |entry: &JobFacts| {
            entry.end().is_none()
                && entry
                    .child()
                    .is_some_and(|child| child.start == Start::Pending)
        };
        let jobs: Vec<_> = self.select(unbegun).into_iter().map(|(id, _)| id).collect();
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
        self.select(JobFacts::preempted)
            .into_iter()
            .map(|(id, _)| id)
    }

    /// Let the invocations of `jobs` an interrupt stopped before they began begin
    /// after all; returns how many.
    pub(super) fn resume_preempted(&mut self, jobs: &[JobId]) -> usize {
        let begin = |entry: &mut JobFacts, _: &Stamps| {
            let child = entry
                .child_mut()
                .filter(|child| child.start == Start::Preempted)?;
            child.start = Start::Pending;
            Some(())
        };
        let begun = jobs
            .iter()
            .filter_map(|job| self.modify(*job, begin).flatten());
        begun.count()
    }

    pub(crate) fn reading(&mut self, script: JobId, active: bool) {
        self.modify(script, |entry, _| {
            if let RoleState::Script { reading, .. } = &mut entry.role {
                *reading = active;
            }
        });
    }

    /// Mark `caller`, a `wait`, parked: concurrent waits do not defer to it.
    pub(crate) fn park(&mut self, caller: JobId) {
        self.modify(caller, |entry, _| {
            if let RoleState::Wait { parked } = &mut entry.role {
                *parked = true;
            }
        });
    }

    /// Whether `job` is a live `wait` whose deadline is set.
    pub(crate) fn parked(&self, job: JobId) -> bool {
        self.get(job).is_some_and(|entry| {
            entry.live() && matches!(entry.role, RoleState::Wait { parked: true })
        })
    }

    /// Foreground work defers a wait. Input wakes it at once; deliveries once
    /// their window releases. Only the model is also woken by another call of
    /// its own response ending, with or without a job.
    pub(crate) fn waiting(
        &self,
        owner: &AgentId,
        caller: JobId,
        input: u64,
        has_input: bool,
        settled: bool,
    ) -> Option<Waiting> {
        let Some(entry) = self.get(caller).filter(|entry| !entry.cancel_requested()) else {
            return Some(Waiting::Cancelled);
        };
        // Concurrent waits must not defer to each other or the scripts hosting
        // them. A script with delegated reads or unpublished callbacks (including
        // reads falling back to the host) still has work without a job of its own.
        for (id, job) in self.unfinished(owner) {
            let parked = match job.role {
                RoleState::Wait { parked } => parked,
                RoleState::Script { reading: false, .. } => {
                    self.published(id).is_some() && self.children(id).any(|id| self.parked(id))
                }
                _ => false,
            };
            if !parked && !effectively_background(self, id) {
                return None;
            }
        }
        let pending = settled.then(|| self.newest_pending(owner)).flatten();
        if let Some(host) = entry.spec.parent
            && let Some(RoleState::Script { wait_floor, .. }) = self.get(host).map(|job| &job.role)
        {
            let unseen =
                pending.is_some_and(|stamp| wait_floor.is_none_or(|seen| stamp > seen.stamp));
            let ready = has_input && wait_floor.is_none_or(|seen| input != seen.input);
            let floor = WaitFloor {
                stamp: self.stamps.now(),
                input,
            };
            return (ready || unseen).then_some(Waiting::Script(host, floor));
        }
        // The caller's own result commits only once it has returned.
        let answered = (entry.spec.origin.as_ref())
            .is_some_and(|origin| self.answered.get(owner) == Some(&origin.message));
        (answered || has_input || pending.is_some()).then_some(Waiting::Model)
    }

    /// Whether `job` still holds its agent: live, and its own call waits on it.
    pub(crate) fn blocks(&self, job: JobId) -> bool {
        self.get(job)
            .is_some_and(|entry| entry.live() && !entry.background)
    }

    /// Whether `job` waits to start, as for its approval.
    pub(crate) fn unstarted(&self, job: JobId) -> bool {
        let unstarted =
            |entry: &JobFacts| matches!(entry.state(), JobState::Queued | JobState::Pending);
        self.get(job).is_some_and(unstarted)
    }

    /// Whether background work of `owner` has an outcome or a question pending for it:
    /// what a blocked foreground call moves aside for. A child's progress reply is not.
    pub(crate) fn notified(&self, owner: &AgentId) -> bool {
        (self.pending(owner)).any(|(id, entry)| {
            entry.lifecycle_pending().is_some() && effectively_background(self, id)
        })
    }

    /// Record what a script's `wait` reported, so it is not told twice.
    pub(crate) fn shown(&mut self, host: JobId, shown: WaitFloor) {
        self.modify(host, |host, _| {
            if let RoleState::Script { wait_floor, .. } = &mut host.role {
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

    /// The newest matching jobs in id order, and how many older matches remain.
    pub(crate) async fn newest(
        &self,
        filter: JobFilter,
        limit: usize,
    ) -> Result<(Vec<JobEnvelope>, usize), JobError> {
        self.listed_with(move |journal| journal.newest_jobs(&filter, limit))
            .await
    }

    /// Like [`Self::newest`], but only unfinished jobs, which are always resident.
    pub(crate) fn newest_active(
        &self,
        filter: &JobFilter,
        limit: usize,
    ) -> (Vec<JobEnvelope>, usize) {
        self.facts(|jobs| {
            let matches = |(id, entry): &(JobId, &JobFacts)| {
                filter.before.is_none_or(|before| *id < before)
                    && filter
                        .tool
                        .as_ref()
                        .is_none_or(|tool| *tool == entry.spec.tool)
                    && !filter.except.contains(id)
            };
            let active: Vec<_> = match &filter.owner {
                Some(owner) => jobs.unfinished(owner).filter(matches).collect(),
                None => {
                    let mut active: Vec<_> = jobs.running().filter(matches).collect();
                    active.sort_unstable_by_key(|(id, _)| *id);
                    active
                }
            };
            let older = active.len().saturating_sub(limit);
            let page = active[older..]
                .iter()
                .map(|(id, entry)| entry.envelope(*id))
                .collect();
            (page, older)
        })
    }

    pub(crate) fn listing_views(
        &self,
        listed: &[JobEnvelope],
        caller: &AgentId,
        viewer: DiagnosticViewer<'_>,
    ) -> Vec<JobView> {
        let mut views: Vec<_> = listed.iter().map(|job| job.metadata_view(viewer)).collect();
        self.facts(|jobs| {
            for (job, view) in listed.iter().zip(&mut views) {
                if &job.agent != caller {
                    let owner = jobs
                        .launched(&job.agent)
                        .map_or(JobOwner::Root, JobOwner::Agent);
                    view.meta.get_or_insert_default().owner = Some(owner);
                }
            }
        });
        views
    }

    /// `owner`'s unfinished jobs, in id order.
    pub fn active(&self, owner: &AgentId) -> Vec<JobEnvelope> {
        self.newest_active(&JobFilter::owned(owner), usize::MAX).0
    }

    /// `owner`'s unfinished jobs as its state shows them, for an agent running on `own`.
    pub(crate) fn active_states(
        &self,
        owner: &AgentId,
        capabilities: &CapabilitySet,
        own: &TargetRef,
        now_millis: i64,
    ) -> Vec<StateJob> {
        self.facts(|jobs| {
            (jobs.unfinished(owner))
                .map(|(id, _)| progress::active_job(id, jobs, capabilities, own, now_millis))
                .collect()
        })
    }

    pub async fn is_background(&self, id: JobId) -> Result<bool, JobError> {
        self.entry(id, |entry| entry.background).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    impl JobManager {
        /// Every job of `owner`, in id order: held, or as the journal leaves it. A
        /// read of the owner's whole history.
        pub(crate) async fn list(&self, owner: &AgentId) -> Result<Vec<JobEnvelope>, JobError> {
            let (jobs, _) = self.newest(JobFilter::owned(owner), usize::MAX).await?;
            Ok(jobs)
        }
    }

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
}
