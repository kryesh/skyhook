//! Lifecycle delivery, claims, and wait semantics.

use super::*;
use crate::session::agent_state::Untold;
use skyhook_base::path::TargetPath;
use skyhook_display::session::{HostCursor, HostEvent, JobEvent, Message, UserPart};
use skyhook_tools::diagnostic::DiagnosticViewer;

/// Aggregate child-reply bytes one notification batches; a single oversized
/// reply is still admitted.
pub(super) const MESSAGE_BATCH_BYTES: usize = 4 * output::PAGE_BYTES;

/// Aggregate lifecycle-envelope bytes one notification batches, budgeted
/// separately so reply content cannot starve completion metadata.
pub(super) const LIFECYCLE_BATCH_BYTES: usize = 4 * output::PAGE_BYTES;

/// The pending question or outcome one read presented, which only that read
/// may acknowledge: a later delivery of the same job is not its to acknowledge.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Delivery {
    pub(super) job: JobId,
    pub(super) stamp: u64,
}

impl Delivery {
    /// The claim acknowledging this delivery while it is pending; once a restart
    /// superseded the result it presented, the acknowledgement of that result,
    /// queued as a reply, and never of the restarted invocation's delivery.
    pub(crate) fn claim(self, state: &CoreState) -> Option<(AgentId, SessionEvent)> {
        let Self { job, stamp } = self;
        // A pending delivery keeps its job resident: one no longer held was claimed.
        let entry = state.jobs.get(job)?;
        let event = match entry.delivery(job) {
            Some(delivery) if delivery == self => SessionEvent::JobClaimed { job },
            _ => SessionEvent::JobMessageDelivered {
                job,
                source: entry.child()?.superseded(stamp)?,
                notification: None,
            },
        };
        Some((entry.agent.clone(), event))
    }

    /// The claims acknowledging `reads` that still acknowledge something, each
    /// once.
    pub(crate) fn claims(
        mut reads: Vec<Self>,
        state: &CoreState,
    ) -> impl Iterator<Item = (AgentId, SessionEvent)> {
        reads.sort_unstable();
        reads.dedup();
        (reads.into_iter()).filter_map(|read| read.claim(state))
    }
}

impl Jobs {
    /// Only a live job of the owner can hold and later acknowledge a delivery.
    /// Hold it as the read captures it, so a restart that supersedes the result
    /// leaves the reply with the reader until it ends.
    fn reserve(&mut self, reader: JobId, captured: Option<Delivery>) -> Option<Delivery> {
        let captured = captured?;
        let reading = self.get(reader)?;
        if reading.end().is_some() || reading.agent != self.get(captured.job)?.agent {
            return None;
        }
        self.modify(reader, |entry, _| entry.live.holds.push(captured));
        self.modify(captured.job, |entry, _| {
            entry
                .child_mut()
                .map(|child| child.held.push(captured.stamp))
        });
        Some(captured)
    }

    /// End job `reader`'s reads and holds, once its finish acknowledged what they
    /// presented: a superseded result one held and did not acknowledge is its
    /// owner's again.
    pub(super) fn unread(&mut self, reader: JobId) {
        let holds = self.modify(reader, |entry, _| {
            entry.live.reads.clear();
            std::mem::take(&mut entry.live.holds)
        });
        for Delivery { job, stamp } in holds.into_iter().flatten() {
            self.modify(job, |entry, _| {
                entry.child_mut().map(|child| child.unhold(stamp))
            });
        }
    }
}

/// A pending batch as one read saw it. Committing it delivers exactly what it
/// presents, or nothing once part of it is no longer pending as it was read.
pub(crate) struct Notification {
    manager: JobManager,
    pub(super) owner: AgentId,
    /// The exact views this batch was sized with and the claims they carry.
    lifecycle: Vec<(Delivery, JobEvent)>,
    messages: Vec<AgentMessage>,
    /// The host's event, read after how far the owner's last one went then.
    host: Option<(Option<HostCursor>, HostEvent)>,
    /// The files a person saved that the root was not told of, in the saves `Untold` then
    /// spanned.
    edited: Option<(Untold, Vec<TargetPath>)>,
}

impl Notification {
    /// Present the host's `event` too, which it read after `since`.
    pub(crate) fn with_host(&mut self, since: Option<HostCursor>, event: HostEvent) {
        self.host = Some((since, event));
    }

    /// Present `paths` too, which a person saved in `untold`, the saves the root was not
    /// told of.
    pub(crate) fn with_edited(&mut self, untold: Untold, paths: Vec<TargetPath>) {
        self.edited = Some((untold, paths));
    }

    /// Journal the batch and its acknowledgements after `preceding`, advancing
    /// the host cursor and the root's told saves, or nothing for an empty batch.
    /// An interrupted owner cannot commit. A competing claim, hold, cursor move
    /// or save makes the read stale, so its owner prepares a fresh batch.
    pub(crate) async fn commit(
        self,
        preceding: &[SessionEvent],
    ) -> Result<Option<MessageSeq>, JobError> {
        let Self {
            manager,
            owner,
            lifecycle,
            messages,
            host,
            edited,
        } = self;
        if messages.is_empty() && lifecycle.is_empty() && host.is_none() && edited.is_none() {
            return Ok(None);
        }
        let preceding = preceding.to_vec();
        let notify = move |state: &CoreState| {
            if !state.agents.busy(&owner) {
                return Err(JobError::Interrupted);
            }
            let jobs = &state.jobs;
            let current = lifecycle.iter().all(|(Delivery { job, stamp }, _)| {
                jobs.get(*job).is_some_and(|entry| {
                    entry.agent == owner && entry.lifecycle_pending() == Some(*stamp)
                })
            });
            // A hold registered since the batch was read keeps its reply back.
            let queued = messages.iter().all(|reply| {
                let child = jobs.get(reply.id).and_then(JobFacts::child);
                child.is_some_and(|child| {
                    (child.deliverable()).any(|m| m.reply.message == reply.message)
                })
            });
            let unmoved = host
                .as_ref()
                .is_none_or(|(since, _)| state.agent_states.host_cursor(&owner) == *since);
            // A delivery that tells of no saves leaves them to the next that does.
            let unsaved = (edited.as_ref())
                .is_none_or(|(untold, _)| state.agent_states.untold() == Some(*untold));
            if !(current && queued && unmoved && unsaved) {
                return Err(JobError::Stale);
            }
            let at = preceding.len();
            let mut entries = Vec::with_capacity(at + 1 + lifecycle.len() + messages.len());
            let next = state.next_sequence();
            let notification = preceding.iter().fold(next, |seq, _| seq.next()).message();
            entries.extend(preceding.into_iter().map(|event| (owner.clone(), event)));
            for (delivery, _) in &lifecycle {
                entries.push((
                    owner.clone(),
                    SessionEvent::JobInjected { job: delivery.job },
                ));
            }
            for reply in &messages {
                let event = SessionEvent::JobMessageDelivered {
                    job: reply.id,
                    source: reply.message,
                    notification: Some(notification),
                };
                entries.push((owner.clone(), event));
            }
            let events = messages
                .into_iter()
                .map(JobEvent::Message)
                .chain(lifecycle.into_iter().map(|(_, event)| event))
                .chain(host.map(|(_, event)| JobEvent::Host(event)))
                .chain(edited.map(|(_, paths)| JobEvent::Edited { paths }))
                .collect();
            let message = Message::User(vec![UserPart::JobEvents { events }]);
            entries.insert(at, (owner, SessionEvent::MessageCommitted { message }));
            Ok(Plan::new(entries, move |_, records| {
                records[at].sequence.message()
            }))
        };
        manager
            .store()
            .commit(Command::Journal, notify)
            .await
            .map(Some)
    }
}

impl JobManager {
    /// The foreground result, with the delivery it presents for the caller to
    /// acknowledge once it has read it, held for job `reader` when one reads it;
    /// or the job as its call let go of it, unfinished, which then reports
    /// through delivery, a question included. A question alone, which its owner
    /// reads, leaves the call waiting.
    pub(crate) async fn wait_foreground(
        &self,
        id: JobId,
        reader: Option<JobId>,
    ) -> Result<(JobEnvelope, Option<Delivery>), JobError> {
        // A released job whose finish is claimed returns with that outcome.
        let ready =
            |entry: &JobFacts| entry.concluded() || (entry.background && !entry.live.finishing);
        let (envelope, presented) = self.until_job(id, ready, reader).await?;
        let presented = presented.filter(|_| envelope.state.is_terminal());
        Ok((envelope, presented))
    }

    /// How job `id` ended, once it has, whether the session still holds it or let go
    /// of it since; in a session that no longer runs, as its reopen reads it.
    pub async fn ended(&self, id: JobId) -> Result<Ended, JobError> {
        let ended = move |state: &CoreState| match state.jobs.lookup(id) {
            // Unfinished in a session that no longer runs reads interrupted, as its
            // observation reads it.
            Lookup::Held(entry) => entry.ended().map(Ok).or_else(|| {
                let end = JobEnd::Interrupted;
                (!state.phase().runs()).then_some(Ok(Ended {
                    end,
                    diagnostic: None,
                }))
            }),
            // Let go since the wait last decided, so as it was then.
            Lookup::Unheld(()) => None,
            Lookup::Unknown => Some(Err(JobError::Unknown(id))),
        };
        match self
            .inner
            .store
            .until(Wait::on([Key::Job(id)], ended))
            .await
        {
            // Stopped as a crash stops it, which decides no wait: read as it reopens.
            Err(SessionError::JournalFailed(_)) => {
                let job = self.views(vec![id]).await?.pop();
                let job = job.ok_or(JobError::Unknown(id))?;
                let end = match job.state {
                    JobState::Completed => JobEnd::Completed,
                    JobState::Failed => JobEnd::Failed,
                    JobState::Cancelled => JobEnd::Cancelled,
                    _ => JobEnd::Interrupted,
                };
                let diagnostic = job.diagnostic;
                Ok(Ended { end, diagnostic })
            }
            waited => waited?,
        }
    }

    /// Job `id`'s envelope once its turn moved its call to the background.
    pub(crate) async fn until_moved(&self, id: JobId) -> Result<JobEnvelope, JobError> {
        let moved = self
            .until_job(id, |entry| entry.live.moved.is_some(), None)
            .await;
        moved.map(|(envelope, _)| envelope)
    }

    /// Job `id`'s envelope and the delivery it presents, once `ready`; a result
    /// is held for `reader` in the change that decides it.
    pub(super) async fn until_job(
        &self,
        id: JobId,
        ready: fn(&JobFacts) -> bool,
        reader: Option<JobId>,
    ) -> Result<(JobEnvelope, Option<Delivery>), JobError> {
        let resolve = move |state: &CoreState| match state.jobs.lookup(id) {
            Lookup::Held(entry) => {
                ready(entry).then(|| Ok((entry.envelope(id), entry.delivery(id))))
            }
            // Let go since the wait last decided, so as it was then.
            Lookup::Unheld(()) => None,
            Lookup::Unknown => Some(Err(JobError::Unknown(id))),
        };
        let hold =
            move |state: &mut CoreState,
                  mut decided: Result<(JobEnvelope, Option<Delivery>), JobError>| {
                if let (Some(reader), Ok((envelope, presented))) = (reader, &mut decided)
                    && envelope.state.is_terminal()
                {
                    *presented = state.jobs.reserve(reader, *presented);
                }
                decided
            };
        let wait = Wait::taking([Key::Job(id)], resolve, hold);
        self.inner.store.until(wait).await?
    }

    /// What `read` reads of job `id`, with the delivery `reader` can acknowledge,
    /// held in the change that reads it.
    pub(super) async fn presenting<T: Send + 'static>(
        &self,
        id: JobId,
        reader: Option<JobId>,
        read: impl FnOnce(&JobFacts) -> T + Send + 'static,
    ) -> Result<(T, Option<Delivery>), JobError> {
        let Some(reader) = reader else {
            return self
                .entry(id, |entry| (read(entry), entry.delivery(id)))
                .await;
        };
        let hold = move |state: &mut CoreState| {
            let Some(entry) = state.jobs.get(id) else {
                return Err(read);
            };
            Ok((read(entry), state.jobs.reserve(reader, entry.delivery(id))))
        };
        match self.inner.store.live(hold).await {
            Ok(presented) => Ok(presented),
            // A pending delivery keeps its job resident, so there is none to hold.
            Err(read) => Ok((self.entry(id, read).await?, None)),
        }
    }

    /// Acknowledge what a read presented, unless the job has a newer delivery since.
    pub(crate) async fn acknowledge(&self, delivery: Option<Delivery>) -> Result<(), JobError> {
        let Some(delivery) = delivery else {
            return Ok(());
        };
        let claim = move |state: &CoreState| {
            Ok::<_, JobError>(Plan::journal(delivery.claim(state).into_iter().collect()))
        };
        self.inner.store.commit(Command::Journal, claim).await
    }

    /// Record that job `reader` presented `read`, for its finish to acknowledge.
    pub(crate) async fn read(&self, reader: JobId, read: Option<Delivery>) {
        let Some(read) = read else {
            return;
        };
        let record = move |state: &mut CoreState| {
            state
                .jobs
                .modify(reader, |entry, _| entry.live.reads.push(read));
        };
        self.inner.store.live(record).await;
    }

    /// Prepare a bounded batch for `viewer` without acknowledging it.
    pub(crate) async fn notification(
        &self,
        owner: &AgentId,
        viewer: DiagnosticViewer<'_>,
    ) -> Notification {
        let (messages, mut candidates) = self.facts(|jobs| {
            let messages = messages::pending_messages(jobs, owner);
            let through = messages
                .last()
                .map_or(MessageSeq::default(), |message| message.message);
            // A completion must not overtake replies of its own job, or consume
            // the budget of another job while it waits for those replies.
            let candidates = jobs
                .pending(owner)
                .filter_map(|(job, entry)| {
                    let stamp = entry.lifecycle_pending()?;
                    if entry.child().is_some_and(|child| {
                        child
                            .deliverable()
                            .any(|queued| queued.reply.message > through)
                    }) {
                        return None;
                    }
                    Some((Delivery { job, stamp }, entry.for_output(job)))
                })
                .collect::<Vec<_>>();
            (messages, candidates)
        });
        let lifecycle = if candidates.is_empty() {
            Vec::new()
        } else {
            let jobs = self.clone();
            let (targets, location) = (viewer.targets(), viewer.location().cloned());
            self.store()
                .reads()
                .hold(move || {
                    let viewer = match &location {
                        Some(location) => DiagnosticViewer::new(targets, location),
                        None => DiagnosticViewer::Host(targets),
                    };
                    candidates.sort_by_key(|(delivery, _)| delivery.job);
                    let mut remaining = LIFECYCLE_BATCH_BYTES;
                    let mut pending = Vec::new();
                    for (delivery, (envelope, asked)) in candidates {
                        let output = jobs.run_output(delivery.job, envelope.invocation);
                        let view = output.notification(envelope, asked, viewer);
                        let event = JobEvent::Job(Box::new(view));
                        let available = remaining - usize::from(!pending.is_empty());
                        match output::serialized_bytes(&event, available) {
                            Ok(bytes) => remaining = available - bytes,
                            // A later view may still fit; always admit the first one.
                            Err(_) if !pending.is_empty() => continue,
                            Err(_) => remaining = 0,
                        }
                        pending.push((delivery, event));
                        if remaining == 0 {
                            break;
                        }
                    }
                    pending
                })
                .await
        };
        Notification {
            manager: self.clone(),
            owner: owner.clone(),
            lifecycle,
            messages,
            host: None,
            edited: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::assert_matches;

    impl Notification {
        pub(crate) fn views(&self) -> impl ExactSizeIterator<Item = &JobView> {
            self.lifecycle.iter().map(|(_, event)| match event {
                JobEvent::Job(view) => view.as_ref(),
                _ => unreachable!(),
            })
        }

        pub(crate) fn messages(&self) -> &[AgentMessage] {
            &self.messages
        }
    }

    impl JobManager {
        pub(crate) async fn pending_delivery(&self, owner: &AgentId) -> Notification {
            self.notification(owner, (&CapabilitySet::default()).into())
                .await
        }

        /// Block until `id` is no longer live, without claiming or hydrating output.
        pub(crate) async fn wait_settled(&self, id: JobId) -> Result<(), JobError> {
            self.until_job(id, |entry| !entry.live(), None)
                .await
                .map(drop)
        }
    }

    /// A job a stopped process left running reads interrupted in the session reopened
    /// to view it, which journals nothing that would end it.
    #[tokio::test]
    async fn a_job_left_running_ends_interrupted_in_a_viewed_reopen() {
        use crate::session::{Schema, SessionStore, tests::host};
        let crate::tests::TestRuntime {
            root, jobs, agent, ..
        } = crate::tests::TestRuntime::new().await;
        let lease = jobs
            .test_running(&agent, crate::tests::job_spec("exec"))
            .await;
        let id = lease.id();
        std::thread::spawn(move || drop(lease)).join().unwrap();
        let session = jobs.store().id();
        jobs.supervisor().drain().await;
        drop(jobs);
        let (sessions, host) = (root.path().join("sessions"), host());
        let store = SessionStore::open(&sessions, session, &host, Schema::JOURNAL);
        let viewed = JobManager::new(store.await.unwrap());
        let ended = crate::tests::bounded(viewed.ended(id)).await.unwrap();
        assert_eq!(ended.end, JobEnd::Interrupted);
    }

    async fn completed_job() -> (tempfile::TempDir, JobManager, AgentId, JobId) {
        let (root, manager, owner) = crate::job::tests::runtime().await;
        let spec = JobSpec {
            background: true,
            ..crate::tests::job_spec("test")
        };
        let job = manager.test_create(&owner, spec).await;
        manager.test_finish(job, serde_json::json!("answer")).await;
        (root, manager, owner, job)
    }

    /// Asserts the owner has (or has no) pending delivery both live and after replay.
    fn assert_pending(manager: &JobManager, owner: &AgentId, pending: bool, case: &str) {
        assert_eq!(manager.has_pending(owner), pending, "live {case}");
        assert_eq!(
            manager.test_replay().has_pending(owner),
            pending,
            "replay {case}"
        );
    }

    /// A notification read beside an explicit claim delivers its job once: a
    /// claim that lands first makes the notification stale, which commits
    /// nothing, and a committed notification leaves the claim nothing to
    /// acknowledge. A delivery of another job does not make it stale.
    #[tokio::test]
    async fn a_claim_landing_first_makes_the_notification_stale() {
        for claim_first in [true, false] {
            let (_root, manager, owner, job) = completed_job().await;
            let read = manager.pending_delivery(&owner).await;
            assert_eq!(read.views().next().unwrap().id, Some(job));
            let spec = JobSpec {
                background: true,
                ..crate::tests::job_spec("other")
            };
            let other = manager.test_create(&owner, spec).await;
            manager.test_finish(other, serde_json::json!("other")).await;
            if claim_first {
                manager.test_claim(job).await.unwrap();
                let stale = read.commit(&[]).await;
                assert_matches!(stale, Err(JobError::Stale));
            } else {
                read.commit(&[]).await.unwrap().unwrap();
                manager.test_claim(job).await.unwrap();
            }
            let records = manager.store().records();
            // Exactly one acknowledgement: the notification's, or the claim's.
            let acks: Vec<_> = records
                .iter()
                .filter_map(|record| match record.event {
                    SessionEvent::JobClaimed { job: claimed } => Some((claimed, false)),
                    SessionEvent::JobInjected { job: injected } => Some((injected, true)),
                    _ => None,
                })
                .collect();
            assert_eq!(acks, [(job, !claim_first)]);
            assert!(manager.has_pending(&owner), "the other job stays pending");
            // Claiming affects delivery, not later explicit output access.
            let output = manager
                .test_replay()
                .test_snapshot(job)
                .await
                .unwrap()
                .output;
            assert_eq!(output, Some(serde_json::json!("answer")));
        }
    }

    /// Both an explicit claim and a notification acknowledge only the
    /// question presented. A later question and the outcome each arrive once.
    #[tokio::test]
    async fn question_claims_and_notifications_leave_the_next_delivery_pending() {
        use crate::job::tests::{ask, asked, runtime};
        for cancelled in [false, true] {
            let (_root, manager, owner) = runtime().await;
            let spec = JobSpec {
                accepts_input: true,
                role: JobRole::Agent,
                ..crate::tests::job_spec("agent")
            };
            let lease = manager.test_running(&owner, spec).await;
            let job = lease.id();
            let questions = || manager.store().read(|state| asked(state, job));
            let first = ask(&manager, job, "first").await;
            let view = crate::tests::bounded(manager.wait(job, true))
                .await
                .unwrap();
            assert_eq!(view.state, JobState::WaitingInput);
            assert_eq!(questions(), Some(vec!["first".to_owned()]));
            assert!(!manager.has_pending(&owner));
            manager
                .test_finish(first, serde_json::json!("chosen"))
                .await;

            let second = ask(&manager, job, "second").await;
            let receipt = manager.pending_delivery(&owner).await;
            assert_eq!(receipt.views().len(), 1);
            assert_eq!(questions(), Some(vec!["second".to_owned()]));
            receipt.commit(&[]).await.unwrap().unwrap();
            assert!(!manager.has_pending(&owner));
            let expected = if cancelled {
                manager
                    .finish(job, ToolError::cancelled().into())
                    .await
                    .unwrap();
                JobState::Cancelled
            } else {
                manager
                    .test_finish(second, serde_json::json!("chosen"))
                    .await;
                manager.test_finish(job, serde_json::json!("done")).await;
                JobState::Completed
            };
            assert!(manager.has_pending(&owner));
            let pending = manager.test_replay().pending_delivery(&owner).await;
            assert_eq!(pending.views().next().unwrap().state, Some(expected));
        }
    }

    /// An inspection shows the same question or result to another agent, but
    /// only the owner's inspection takes it out of the owner's notifications.
    #[tokio::test]
    async fn only_the_owners_reads_acknowledge_questions_and_results() {
        use crate::tests::{script, tool_executor};
        use serde_json::json;

        for scripted in [false, true] {
            let (root, manager, owner) = crate::job::tests::runtime().await;
            let (executor, _slot) = tool_executor(manager.clone(), root.path());
            let (_, other) = running_child(&manager, &owner).await;
            let (job, _) = running_child(&manager, &owner).await;
            let inspect = async |agent: &AgentId| {
                if scripted {
                    let source = format!("return tool.jobs({{job:{job}}});");
                    let mut run = script(&executor, agent, source, false).await;
                    run.output.value["result"]["value"].take()
                } else {
                    let run = executor.run_model(agent, "jobs", json!({"job": job})).await;
                    run.unwrap().output.value
                }
            };
            let ask = crate::job::tests::ask(&manager, job, "choose").await;
            for (agent, pending) in [(&other, true), (&owner, false)] {
                let view = inspect(agent).await;
                let questions = &view["presentation"]["question"]["questions"];
                assert_eq!(questions[0]["header"], "choose", "{view}");
                assert_pending(&manager, &owner, pending, "after reading the question");
            }
            manager.test_finish(ask, json!("chosen")).await;
            manager.test_finish(job, json!("done")).await;
            for (agent, pending) in [(&other, true), (&owner, false)] {
                let view = inspect(agent).await;
                assert_eq!(view["result"], "done", "{view}");
                assert_pending(&manager, &owner, pending, "after reading the result");
            }
        }
    }

    /// An ask job's question is its owner's own: only the answer is delivered.
    #[tokio::test]
    async fn an_ask_jobs_question_is_not_delivered_to_its_owner() {
        let (_root, manager, owner) = crate::job::tests::runtime().await;
        let spec = JobSpec {
            background: true,
            role: JobRole::Question,
            ..crate::tests::job_spec("ask")
        };
        let job = manager.test_running(&owner, spec).await.into_test_id();
        let asked = crate::job::tests::asked_by(job, "choose");
        manager.request_input(job, asked).await.unwrap();
        assert_pending(&manager, &owner, false, "asking");
        manager.test_finish(job, serde_json::json!("chosen")).await;
        assert_pending(&manager, &owner, true, "answered");
    }

    /// A read acknowledges only the delivery it showed: what replaced it is still
    /// delivered, whether an outcome or another question, or a restart's
    /// completion replacing the completion it read.
    #[tokio::test]
    async fn stale_acknowledgement_leaves_the_later_delivery_pending() {
        for asks_again in [false, true] {
            let (_root, manager, owner) = crate::job::tests::runtime().await;
            let (job, _) = running_child(&manager, &owner).await;
            let ask = crate::job::tests::ask(&manager, job, "choose").await;
            let (_, first) = manager.presenting(job, None, |_| ()).await.unwrap();
            manager.test_finish(ask, serde_json::json!("chosen")).await;
            if asks_again {
                crate::job::tests::ask(&manager, job, "again").await;
            } else {
                manager.test_finish(job, serde_json::json!("done")).await;
            }
            manager.acknowledge(first).await.unwrap();
            assert_pending(&manager, &owner, true, "after a stale question");
        }
        let (_root, manager, owner) = crate::job::tests::runtime().await;
        let again = serde_json::json!("again");
        let job = manager.test_resumable(owner.clone(), "agent", again).await;
        manager.test_finish(job, serde_json::json!("done")).await;
        let (_, first) = manager.presenting(job, None, |_| ()).await.unwrap();
        restart(&manager, job).await;
        manager.acknowledge(first).await.unwrap();
        assert_pending(&manager, &owner, true, "after a stale completion");
    }

    /// A finished child whose answer is its pending result, and a job to read it.
    async fn answered_child(manager: &JobManager, owner: &AgentId) -> (JobId, JobId) {
        let job =
            (manager.test_resumable(owner.clone(), "agent", serde_json::json!("again"))).await;
        let child = manager.facts(|jobs| jobs.get(job)?.child()?.agent.clone());
        let answer = Message::Assistant(vec![
            skyhook_display::provider::protocol::AssistantItem::text("text", 0, "first"),
        ]);
        (manager.commit_child_message(&child.unwrap(), job, answer, |_| Vec::new()))
            .await
            .unwrap();
        manager.test_reply(job, "first").await;
        let reader = manager
            .test_create(owner, crate::tests::job_spec("script"))
            .await;
        (job, reader)
    }

    /// Restart finished job `job` with input, superseding its result.
    async fn restart(manager: &JobManager, job: JobId) {
        manager.send(job, serde_json::json!("more")).await.unwrap();
        crate::tests::bounded(manager.wait(job, false))
            .await
            .unwrap();
    }

    /// A reader's capture of a result holds it from its owner before the reader
    /// records its read, so a restart in between leaves the superseded answer to
    /// the reader alone, whether a call's wait or a presentation captured it.
    /// Neither a reader whose finish landed before its capture nor another
    /// agent's reader can hold the reply.
    #[tokio::test]
    async fn a_captured_result_is_held_before_its_read_is_recorded() {
        let (_root, manager, owner) = crate::job::tests::runtime().await;
        for present in [false, true] {
            let (job, reader) = answered_child(&manager, &owner).await;
            let read = if present {
                let options = output::OutputOptions::Model {
                    reader: Some(reader),
                    fit: output::Fit::Preview,
                    reach: None,
                };
                let args = output::OutputArgs::new(job);
                let capabilities = CapabilitySet::default();
                let presented = manager.present_output_with(
                    args,
                    CancellationToken::new(),
                    &capabilities,
                    options,
                );
                presented.await.unwrap().acknowledges
            } else {
                manager.wait_foreground(job, Some(reader)).await.unwrap().1
            };
            restart(&manager, job).await;
            let pending = manager.pending_delivery(&owner).await;
            assert!(pending.messages().is_empty(), "{:?}", pending.messages());
            manager.read(reader, read).await;
            manager.test_finish(reader, serde_json::Value::Null).await;
            for jobs in [manager.clone(), manager.test_replay()] {
                let pending = jobs.pending_delivery(&owner).await;
                assert!(pending.messages().is_empty(), "{:?}", pending.messages());
            }
        }
        let (job, reader) = answered_child(&manager, &owner).await;
        manager.test_finish(reader, serde_json::Value::Null).await;
        manager.presenting(job, Some(reader), |_| ()).await.unwrap();
        let (_, other) = running_child(&manager, &owner).await;
        let inspector = manager
            .test_create(&other, crate::tests::job_spec("jobs"))
            .await;
        let (_, read) = manager
            .presenting(job, Some(inspector), |_| ())
            .await
            .unwrap();
        restart(&manager, job).await;
        let pending = manager.pending_delivery(&owner).await;
        assert_eq!(pending.messages().len(), 1);
        manager.read(inspector, read).await;
        manager
            .test_finish(inspector, serde_json::Value::Null)
            .await;
        pending.commit(&[]).await.unwrap().unwrap();
    }

    /// A notification read before a hold landed on a reply it presents commits
    /// nothing.
    #[tokio::test]
    async fn a_hold_landing_after_a_notification_was_read_makes_it_stale() {
        let (_root, manager, owner) = crate::job::tests::runtime().await;
        let (job, reader) = answered_child(&manager, &owner).await;
        let (_, first) = manager.presenting(job, None, |_| ()).await.unwrap();
        restart(&manager, job).await;
        let read = manager.pending_delivery(&owner).await;
        assert_eq!(read.messages().len(), 1);
        manager
            .store()
            .live(move |state| state.jobs.reserve(reader, first))
            .await
            .unwrap();
        let stale = read.commit(&[]).await;
        assert_matches!(stale, Err(JobError::Stale));
    }

    /// A read of a released answer that its job's completion withdraws before
    /// the read commits is stale: the answer drops out, and the completion is
    /// pending in its place.
    #[tokio::test]
    async fn a_completion_withdrawing_a_read_answer_stales_the_read() {
        let (_root, manager, owner) = crate::job::tests::runtime().await;
        let (job, child) = running_child(&manager, &owner).await;
        let text = "released-answer";
        let answer = skyhook_display::provider::protocol::AssistantItem::text("answer", 0, text);
        let answer = Message::Assistant(vec![answer]);
        let commit = manager.commit_child_message(&child, job, answer, |_| Vec::new());
        commit.await.unwrap();
        manager.notify_owner(job).await.unwrap();
        let read = manager.pending_delivery(&owner).await;
        assert_eq!(read.messages().len(), 1);
        manager.test_finish(job, serde_json::json!("result")).await;
        let stale = read.commit(&[]).await;
        assert_matches!(stale, Err(JobError::Stale));
        let pending = manager.pending_delivery(&owner).await;
        assert!(pending.messages().is_empty(), "{:?}", pending.messages());
        let delivered: Vec<_> = pending
            .views()
            .map(|view| (view.id.unwrap(), view.state.unwrap()))
            .collect();
        assert_eq!(delivered, [(job, JobState::Completed)]);
    }

    /// A running background agent job of `owner`, and its child.
    async fn running_child(manager: &JobManager, owner: &AgentId) -> (JobId, AgentId) {
        let spec = JobSpec {
            background: true,
            role: JobRole::Agent,
            ..crate::tests::job_spec("agent")
        };
        let job = manager.test_running(owner, spec).await.into_test_id();
        (job, manager.test_install(job).await)
    }

    /// Abandoning a read keeps its source message pending. Cancelling a started
    /// commit still finishes it, stales a competing read of the same events, and a
    /// later message with equal text is a new event.
    #[tokio::test]
    async fn cancelling_a_started_commit_finishes_acknowledgments_and_stales_a_competing_read() {
        for with_completion in [true, false] {
            let (_root, manager, owner) = crate::job::tests::runtime().await;
            if with_completion {
                let spec = JobSpec {
                    background: true,
                    ..crate::tests::job_spec("test")
                };
                let completed = manager.test_create(&owner, spec).await;
                manager
                    .test_finish(completed, serde_json::json!("done"))
                    .await;
            }
            let (job, child) = running_child(&manager, &owner).await;
            crate::job::tests::commit(&manager, &child, job, "progress").await;
            drop(manager.pending_delivery(&owner).await);
            assert!(manager.has_pending(&owner));
            let batch = manager.pending_delivery(&owner).await;
            let competing = manager.pending_delivery(&owner).await;
            let message = Message::User(vec![UserPart::JobEvents {
                events: batch
                    .messages()
                    .iter()
                    .cloned()
                    .map(JobEvent::Message)
                    .chain(batch.lifecycle.iter().map(|(_, event)| event.clone()))
                    .collect(),
            }]);
            {
                let commit = batch.commit(&[]);
                tokio::pin!(commit);
                // Dropping the caller once its commit is queued models an interrupt just
                // after this transaction's ownership boundary.
                let _ = futures_util::poll!(commit.as_mut());
            }
            // A read of the same events, even without any terminal job, delivers
            // nothing the interrupted caller's transaction delivered.
            let stale = competing.commit(&[]).await;
            assert_matches!(stale, Err(JobError::Stale));
            let records = manager.store().records();
            let saved = records.iter().filter(|record| {
                record.agent == owner
                    && matches!(&record.event, SessionEvent::MessageCommitted { message: saved } if *saved == message)
            });
            assert_eq!(saved.count(), 1);
            assert!(!manager.has_pending(&owner));
            // Equal text is a new independent event when its source sequence differs.
            crate::job::tests::commit(&manager, &child, job, "progress").await;
            let pending = manager.pending_delivery(&owner).await;
            assert_eq!(pending.messages().len(), 1);
            assert!(pending.lifecycle.is_empty());
        }
    }
}
