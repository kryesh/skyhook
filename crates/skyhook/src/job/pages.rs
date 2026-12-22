//! Jobs read a page at a time, for hosts: an owner's root jobs, a parent's children,
//! and jobs by id.

use super::{JobError, JobManager, Settled};
use crate::session::{CoreState, SessionError};
use skyhook_base::job::JobId;
use skyhook_display::identity::AgentId;
use skyhook_display::job::JobEnvelope;
use skyhook_display::session::{Page, SortedPage};
use skyhook_display::{ChildPage, JobAt, JobColumn};

impl JobManager {
    /// An owner's jobs that nest under no parent. The continuation is the index's,
    /// taken before reading the jobs as the session holds them now.
    pub async fn roots(
        &self,
        owner: AgentId,
        sorted: SortedPage<JobColumn, JobAt>,
        limit: usize,
    ) -> Result<(Vec<JobEnvelope>, Option<JobAt>), JobError> {
        let store = self.store().clone();
        self.listed_with(move |journal| {
            let stopped = store.read(CoreState::stopped_at);
            journal.root_jobs(&owner, sorted, limit, stopped)
        })
        .await
    }

    /// A parent's children, whoever created them, in id order.
    pub async fn children(
        &self,
        parent: JobId,
        page: Page<JobId>,
        limit: usize,
    ) -> Result<Vec<JobEnvelope>, JobError> {
        self.listed(move |journal| journal.child_jobs(parent, page, limit))
            .await
    }

    /// One breadth of script families shares a reader and a settled-job read.
    pub(crate) async fn child_pages(
        &self,
        parents: Vec<(JobId, Option<JobId>)>,
        limit: usize,
    ) -> Result<Vec<ChildPage>, JobError> {
        let (jobs, (parents, lengths)) = self
            .listed_with(move |journal| {
                let (ids, lengths) = journal.child_pages(&parents, limit)?;
                Ok((ids, (parents, lengths)))
            })
            .await?;
        // A child id from the journal always names a job, unlike ids in `views`.
        let mut jobs = jobs.into_iter();
        Ok(parents
            .into_iter()
            .zip(lengths)
            .map(|((parent, after), count)| ChildPage {
                parent,
                after,
                more: count == limit,
                jobs: jobs.by_ref().take(count).collect(),
            })
            .collect())
    }

    /// The jobs `ids` names that exist, in id order.
    pub async fn views(&self, mut ids: Vec<JobId>) -> Result<Vec<JobEnvelope>, JobError> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        ids.sort_unstable();
        ids.dedup();
        self.listed(move |_| Ok(ids)).await
    }

    /// The jobs `list` lists, in its order, as the session holds them or the journal
    /// leaves them.
    pub(super) async fn listed(
        &self,
        list: impl FnOnce(&crate::session::Journal) -> Result<Vec<JobId>, SessionError> + Send + 'static,
    ) -> Result<Vec<JobEnvelope>, JobError> {
        let listed = self.listed_with(move |journal| Ok((list(journal)?, ())));
        Ok(listed.await?.0)
    }

    /// [`Self::listed`], with what else `list` read.
    pub(super) async fn listed_with<T: Send + 'static>(
        &self,
        list: impl FnOnce(&crate::session::Journal) -> Result<(Vec<JobId>, T), SessionError>
        + Send
        + 'static,
    ) -> Result<(Vec<JobEnvelope>, T), JobError> {
        let manager = self.clone();
        let page = move || {
            let journal = manager.store().journal();
            let (listed, read) = list(&journal)?;
            // Only held jobs move: one a commit not yet applied moves is held until then.
            let mut settled = Vec::new();
            let mut jobs = Vec::with_capacity(listed.len());
            manager.inner.store.read(|state| {
                let stopped = state.stopped_at();
                for &id in &listed {
                    let mut job = state.jobs.view(id);
                    match &mut job {
                        Some(job) => {
                            if let Some(at) = stopped {
                                job.stop(at);
                            }
                        }
                        None => settled.push(id),
                    }
                    jobs.push(job);
                }
            });
            if !settled.is_empty() {
                let read = Settled::read(&journal, &settled)?;
                for (id, slot) in listed.into_iter().zip(&mut jobs) {
                    if slot.is_none() {
                        *slot = read.view(id);
                    }
                }
            }
            let jobs = jobs.into_iter().flatten().collect();
            Ok::<_, SessionError>((jobs, read))
        };
        Ok(self.store().reads().hold(page).await?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{session::tests::job_created, tests::TestRuntime};
    use skyhook_display::job::JobRole;
    use skyhook_display::{
        job::{JobEnd, JobState, JobTransition},
        session::{ObservationSnapshot, RuntimeEvent, SessionEvent},
    };

    /// Observing holds only the jobs the session still holds, however many it let
    /// go, which pages read instead, and so does an observer that saw them finish;
    /// a child created under an older parent nests under it, never as a root of the
    /// same owner.
    #[tokio::test]
    async fn observing_holds_live_jobs_and_pages_read_the_rest() {
        let TestRuntime {
            root: _root,
            store,
            agent,
            jobs,
        } = TestRuntime::new().await;
        let append = async |event| store.append(agent.clone(), event).await.unwrap();
        let id = |id: u64| JobId::new(id).unwrap();
        let started = async |job| {
            append(job_created(job, JobRole::Tool)).await;
            for state in [JobTransition::Pending, JobTransition::Running] {
                append(SessionEvent::JobStateChanged { job, state }).await;
            }
        };
        let mut early = store.observe();
        started(id(1)).await;
        for job in (2..=6).map(id) {
            started(job).await;
            let state = JobEnd::Completed;
            let images = Vec::new();
            let diagnostic = None;
            append(SessionEvent::JobFinished {
                job,
                state,
                diagnostic,
                images,
                outcome: None,
            })
            .await;
            append(SessionEvent::JobClaimed { job }).await;
        }
        let observation = store.observe();
        assert_eq!(
            observation.snapshot.jobs.keys().collect::<Vec<_>>(),
            [&id(1)]
        );
        let mut updates = observation.updates;
        let mut child = job_created(id(7), JobRole::Tool);
        if let SessionEvent::JobCreated { spec, .. } = &mut child {
            std::sync::Arc::make_mut(spec).parent = Some(id(1));
        }
        append(child).await;
        let listed =
            |page: Vec<JobEnvelope>| page.into_iter().map(|job| job.id).collect::<Vec<_>>();
        let (first, next) = jobs
            .roots(agent.clone(), Page::First.into(), 3)
            .await
            .unwrap();
        assert_eq!(listed(first), [id(1), id(2), id(3)]);
        let rest = SortedPage {
            direction: skyhook_display::Direction::Ascending,
            start: skyhook_display::session::SortedStart::After(next.unwrap()),
        };
        let (rest, next) = jobs.roots(agent.clone(), rest, 3).await.unwrap();
        assert_eq!(listed(rest), [id(4), id(5), id(6)]);
        assert!(next.is_none());
        let children = jobs.children(id(1), Page::First, 64).await.unwrap();
        assert_eq!(listed(children), [id(7)]);
        let told = std::iter::from_fn(|| updates.try_recv().ok())
            .any(|update| matches!(update.event, RuntimeEvent::Job(job) if job.id == id(7)));
        assert!(told);
        let mut unheld = Vec::new();
        while let Ok(update) = early.updates.try_recv() {
            unheld.extend(early.snapshot.apply(update).unheld);
        }
        let held =
            |snapshot: &ObservationSnapshot| snapshot.jobs.keys().copied().collect::<Vec<_>>();
        assert_eq!(held(&early.snapshot), [id(1), id(7)]);
        assert_eq!(held(&store.observe().snapshot), [id(1), id(7)]);
        let finished = unheld.iter().map(|job| (job.id, job.state));
        let completed = (2..=6).map(|job| (id(job), JobState::Completed));
        assert_eq!(finished.collect::<Vec<_>>(), completed.collect::<Vec<_>>());
    }
}
