//! A session's history read a page at a time, each page in one snapshot of the
//! journal. A host subscribes first ([`SessionStore::observe`]), then reads pages: a
//! page sees at least what the observation applied, so a host that places updates by
//! their ordinals (counted from the observation's `entries`) skips those a page holds
//! and misses none.

use super::{CoreState, SessionError, SessionStore, db};
use skyhook_base::job::JobId;
use skyhook_base::path::TargetPath;
use skyhook_display::Edit;
use skyhook_display::identity::AgentId;
use skyhook_display::session::RequestRow;
use skyhook_display::session::{
    AgentsPage, ConversationPage, Page, PageFacts, RecordSeq, SortedPage, TranscriptPage,
};
use skyhook_display::{JobAt, JobColumn, RequestAt, RequestColumn};

impl SessionStore {
    /// Up to `limit` consecutive entries of `agent`'s transcript at `page`, by ordinal.
    pub async fn transcript(
        &self,
        agent: &AgentId,
        page: Page<u64>,
        limit: usize,
    ) -> Result<TranscriptPage, SessionError> {
        let (session, agent) = (self.id(), agent.clone());
        let mut page = self
            .snapshot(move |db| Ok(db::transcript(db, session, &agent, page, limit)?))
            .await?;
        self.settle_transcript(&mut page.facts);
        Ok(page)
    }

    /// Up to `limit` consecutive entries of `agent`'s transcript from the entry `record`
    /// is, and the page they are: from its first where `record` is no entry of the
    /// agent's.
    pub async fn transcript_at(
        &self,
        agent: &AgentId,
        record: skyhook_display::session::RecordSeq,
        limit: usize,
    ) -> Result<(Page<u64>, TranscriptPage), SessionError> {
        let (session, agent) = (self.id(), agent.clone());
        let (page, mut read) = self
            .snapshot(move |db| Ok(db::transcript_at(db, session, &agent, record, limit)?))
            .await?;
        self.settle_transcript(&mut read.facts);
        Ok((page, read))
    }

    /// The same ordinals as `transcript`, projected for the viewer.
    pub(crate) async fn conversation(
        &self,
        agent: AgentId,
        page: Page<u64>,
        limit: usize,
    ) -> Result<ConversationPage, SessionError> {
        let mut read = self
            .snapshot(move |db| Ok(db::conversation(db, &agent, page, limit)?))
            .await?;
        self.settle_transcript(&mut read.facts);
        Ok(read)
    }

    fn settle_transcript(&self, facts: &mut PageFacts) {
        // Requests are sequential within one agent's transcript.
        if let Some(request) = facts.requests.values_mut().next_back()
            && let Some(at) = self.read(CoreState::stopped_at)
        {
            request.stop(at);
        }
    }

    /// Every agent the session started.
    pub async fn agents(&self) -> Result<AgentsPage, SessionError> {
        let session = self.id();
        self.snapshot(move |db| Ok(db::agent_summaries(db, session)?))
            .await
    }

    /// Up to `limit` of the session's changes of files at `page`, in order.
    pub async fn edits(
        &self,
        page: Page<RecordSeq>,
        limit: usize,
    ) -> Result<Vec<Edit>, SessionError> {
        let session = self.id();
        self.snapshot(move |db| Ok(db::edits(db, session, page, limit)?))
            .await
    }

    /// Each path a person saved in `untold`, once, in order.
    pub(crate) async fn saved(
        &self,
        untold: crate::session::agent_state::Untold,
    ) -> Result<Vec<TargetPath>, SessionError> {
        self.snapshot(move |db| Ok(db::saved(db, untold)?)).await
    }

    /// Each path the session's journal records changed on its root, once, in order.
    pub(crate) async fn root_changes(&self) -> Result<Vec<TargetPath>, SessionError> {
        self.snapshot(|db| Ok(db::root_changes(db)?)).await
    }

    /// What child job `job` told its owner, in order, each with when it was said.
    pub async fn replies(
        &self,
        job: JobId,
    ) -> Result<Vec<(i64, skyhook_display::job::AgentMessage)>, SessionError> {
        let session = self.id();
        self.snapshot(move |db| Ok(db::replies(db, session, job)?))
            .await
    }

    /// Up to `limit` of `agent`'s requests at `sorted`'s page, in its order, each as
    /// observed, and the boundary to continue from if more follow.
    pub async fn requests(
        &self,
        agent: &AgentId,
        sorted: SortedPage<RequestColumn, RequestAt>,
        limit: usize,
    ) -> Result<(Vec<RequestRow>, Option<RequestAt>), SessionError> {
        let agent = agent.clone();
        let store = self.clone();
        self.snapshot(move |db| {
            let stopped = store.read(CoreState::stopped_at);
            Ok(db::requests(db, &agent, sorted, limit, stopped)?)
        })
        .await
    }
}

impl super::Journal {
    /// Up to `limit` of the jobs `owner` created that do not nest under a parent, at
    /// `sorted`'s page, in its order.
    pub(crate) fn root_jobs(
        &self,
        owner: &AgentId,
        sorted: SortedPage<JobColumn, JobAt>,
        limit: usize,
        stopped: Option<i64>,
    ) -> Result<(Vec<JobId>, Option<JobAt>), SessionError> {
        Ok(self
            .reads
            .read(|db| db::root_jobs(db, owner, sorted, limit, stopped))?)
    }

    /// Up to `limit` of `parent`'s children.
    pub(crate) fn child_jobs(
        &self,
        parent: JobId,
        page: Page<JobId>,
        limit: usize,
    ) -> Result<Vec<JobId>, SessionError> {
        Ok(self
            .reads
            .read(|db| db::child_jobs(db, parent, page, limit))?)
    }

    /// One indexed seek per parent in a single snapshot. Keep the lengths so
    /// even overlapping or empty pages can be split out after reading the jobs.
    pub(crate) fn child_pages(
        &self,
        parents: &[(JobId, Option<JobId>)],
        limit: usize,
    ) -> Result<(Vec<JobId>, Vec<usize>), SessionError> {
        self.reads.read(|db| {
            let mut ids = Vec::new();
            let mut lengths = Vec::with_capacity(parents.len());
            for &(parent, after) in parents {
                let page = after.map_or(Page::First, Page::After);
                let children = db::child_jobs(db, parent, page, limit)?;
                lengths.push(children.len());
                ids.extend(children);
            }
            Ok((ids, lengths))
        })
    }

    /// The newest matching jobs in id order, and how many older matches remain.
    pub(crate) fn newest_jobs(
        &self,
        filter: &crate::job::JobFilter,
        limit: usize,
    ) -> Result<(Vec<JobId>, usize), SessionError> {
        Ok(self.reads.read(|db| db::newest_jobs(db, filter, limit))?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::TestRuntime;
    use skyhook_display::session::{RuntimeEvent, SessionEvent};

    /// Reopening before activation must show the same interruption as the closing
    /// update, even in a child's own history and at a sorted page boundary.
    #[tokio::test]
    async fn viewing_pages_settle_the_work_left_open_at_close() {
        use crate::session::tests::{attempt, child_started, job_created, profile, requested};
        use skyhook_display::job::{JobRole, JobTransition};
        use skyhook_display::session::{ModelPurpose, SortedStart};
        use skyhook_display::{Direction, SortedRow};

        let TestRuntime {
            root, store, agent, ..
        } = TestRuntime::new().await;
        let job = JobId::new(1).unwrap();
        let append = async |event| store.append(agent.clone(), event).await.unwrap();
        append(job_created(job, JobRole::Agent)).await;
        for state in [JobTransition::Pending, JobTransition::Running] {
            append(SessionEvent::JobStateChanged { job, state }).await;
        }
        let child = agent.child(1);
        let location =
            skyhook_tools::target::ExecutionLocation::root(crate::tests::text(root.path()));
        let append = async |event| store.append(child.clone(), event).await.unwrap().sequence;
        append(child_started(Some(job), location)).await;
        let context = crate::tests::model_context(ModelPurpose::Agent, profile());
        let context = append(SessionEvent::ModelContext { context }).await;
        let first = append(requested(context)).await.request();
        let last = append(requested(context)).await.request();
        append(attempt(last, 1)).await;
        let mut closed = store.observe().snapshot;
        closed.apply(closed.closing());
        store.close().await.unwrap();
        let viewing = SessionStore::open(
            &root.path().join("sessions"),
            store.id(),
            store.host(),
            crate::session::Schema::JOURNAL,
        )
        .await
        .unwrap();
        let jobs = crate::job::JobManager::new(viewing.clone());
        let expected = [closed.jobs[&job].clone()];
        assert_eq!(jobs.views(vec![job]).await.unwrap(), expected);
        let direction = Direction::Descending;
        let by_time = SortedPage {
            start: SortedStart::First(JobColumn::Took(i64::MAX)),
            direction,
        };
        let (roots, _) = jobs.roots(agent, by_time, 1).await.unwrap();
        assert_eq!(roots, expected);
        let transcript = viewing.transcript(&child, Page::Last, 4).await.unwrap();
        let requests = transcript.facts.requests;
        assert_eq!(requests.get(&last), closed.requests.get(last));
        let mut order = [
            (first, requests[&first].clone()),
            (last, requests[&last].clone()),
        ];
        for column in [RequestColumn::State, RequestColumn::Took] {
            for direction in [Direction::Ascending, Direction::Descending] {
                let read = async |start| {
                    let page = SortedPage { start, direction };
                    viewing.requests(&child, page, 1).await.unwrap()
                };
                order.sort_by(|a, b| {
                    RequestRow::compare(&a.position(column), &b.position(column), direction)
                });
                let (rows, next) = read(SortedStart::First(column)).await;
                let at = next.unwrap();
                assert_eq!(at, order[0].position(column));
                let (rest, next) = read(SortedStart::After(at)).await;
                assert!(next.is_none());
                assert_eq!([rows, rest].concat(), order);
            }
        }
    }

    /// A page read after observing holds every entry the observation counted, and the
    /// updates after it carry each later one: a host placing updates by ordinal, counted
    /// from `entries`, skips those the page holds and misses none.
    #[tokio::test]
    async fn a_page_read_after_observing_holds_the_updates_it_skips() {
        let TestRuntime {
            root: _root,
            store,
            agent,
            ..
        } = TestRuntime::new().await;
        let status = async |text: &str| {
            let message = format!("{text}\n{text}");
            let event = SessionEvent::Status { message };
            store.append(agent.clone(), event).await.unwrap()
        };
        status("before").await;
        let observation = store.observe();
        let mut ordinal = observation.snapshot.views.entries[&agent];
        let mut updates = observation.updates;
        status("observed").await;
        let page = store.transcript(&agent, Page::First, 64).await.unwrap();
        let last = status("read").await;
        let journal: Vec<_> = (store.records().into_iter())
            .filter(|record| record.agent == agent)
            .collect();
        let mut placed: std::collections::BTreeMap<_, _> = (page.first..)
            .zip(page.records.iter().map(|record| record.sequence))
            .collect();
        let mut skipped = 0;
        while let Ok(update) = updates.try_recv() {
            if let RuntimeEvent::Record(record) = update.event
                && record.agent == agent
            {
                assert!(record.sequence > observation.snapshot.applied);
                skipped += usize::from(placed.contains_key(&ordinal));
                let held = *placed.entry(ordinal).or_insert(record.sequence);
                assert_eq!(held, record.sequence);
                ordinal += 1;
            }
        }
        assert!(skipped > 0);
        let journaled = journal.iter().map(|record| record.sequence);
        assert!(placed.into_values().eq(journaled));
        let ordinal = journal.len() as u64 - 1;
        let tail = store.transcript(&agent, Page::Last, 2);
        let tail = tail.await.unwrap();
        assert_eq!((tail.first, tail.records.len()), (ordinal - 1, 2));
        assert_eq!(tail.records[1].sequence, last.sequence);
    }
}
