//! A session's history read a page at a time, each page in one snapshot of the
//! journal. A host subscribes first ([`SessionStore::observe`]), then reads pages: a
//! page sees at least what the observation applied, so a host that places updates by
//! their ordinals (counted from the observation's `entries`) skips those a page holds
//! and misses none.

use super::{SessionError, SessionStore, db};
use skyhook_display::identity::AgentId;
use skyhook_display::session::{AgentsPage, Page, TranscriptPage};
use skyhook_display::session::{RequestRecord, RequestSeq};
use skyhook_worker::job::JobId;

impl SessionStore {
    /// Up to `limit` consecutive entries of `agent`'s transcript at `page`, by ordinal.
    pub async fn transcript(
        &self,
        agent: &AgentId,
        page: Page<u64>,
        limit: usize,
    ) -> Result<TranscriptPage, SessionError> {
        let (session, agent) = (self.id(), agent.clone());
        let read = move |db: &crate::db::Db| db::transcript(db, session, &agent, page, limit);
        self.snapshot(move |db| Ok(read(db)?)).await
    }

    /// Every agent the session started.
    pub async fn agents(&self) -> Result<AgentsPage, SessionError> {
        let session = self.id();
        self.snapshot(move |db| Ok(db::agent_summaries(db, session)?))
            .await
    }

    /// Up to `limit` of `agent`'s requests at `page`, in order, each as the journal
    /// leaves it.
    pub async fn requests(
        &self,
        agent: &AgentId,
        page: Page<RequestSeq>,
        limit: usize,
    ) -> Result<Vec<(RequestSeq, RequestRecord)>, SessionError> {
        let agent = agent.clone();
        self.snapshot(move |db| Ok(db::requests(db, &agent, page, limit)?))
            .await
    }
}

impl super::Journal {
    /// Up to `limit` of the jobs `owner` created that do not nest under a parent.
    pub(crate) fn root_jobs(
        &self,
        owner: &AgentId,
        page: Page<JobId>,
        limit: usize,
    ) -> Result<Vec<JobId>, SessionError> {
        Ok(self
            .reads
            .read(|db| db::root_jobs(db, owner, page, limit))?)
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

    /// The newest `limit` jobs `owner` created but those `except` names, in id
    /// order, and how many older ones there are.
    pub(crate) fn newest_jobs(
        &self,
        owner: &AgentId,
        except: &[JobId],
        limit: usize,
    ) -> Result<(Vec<JobId>, usize), SessionError> {
        Ok(self
            .reads
            .read(|db| db::newest_jobs(db, owner, except, limit))?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::TestRuntime;
    use skyhook_display::session::{RuntimeEvent, SessionEvent};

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
