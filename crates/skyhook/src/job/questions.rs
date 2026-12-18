//! What a job asks, each question by the ask job its answer goes to, and the
//! answers routed to those asks.
use super::*;
use skyhook_display::agent::Question;
use std::collections::{BTreeSet, HashSet};

/// A question and the ask job that waits for its answer.
#[derive(Clone, Debug)]
pub(crate) struct Asked {
    pub(crate) ask: JobId,
    pub(crate) question: Question,
}

/// A root batch for the host, with the launch mode of its outer calls.
#[derive(Debug)]
pub(crate) struct HostQuestions {
    pub(crate) questions: Vec<Question>,
    pub(crate) background: bool,
}

/// The outstanding questions in presentation order.
#[derive(Clone, Debug)]
pub(super) struct Asking(Vec<Asked>);

impl Asking {
    /// The questions as a waiting job presents them.
    pub(super) fn output(&self) -> QuestionOutput {
        let questions = self.0.iter().map(|asked| asked.question.clone());
        QuestionOutput {
            questions: questions.collect(),
        }
    }

    /// Present each new background ask in its own job and the entire batch
    /// through the child's agent job, or return it for the root's handler.
    /// A foreground ask stays running: its call waits for the answer.
    fn register(
        state: &CoreState,
        through: Option<JobId>,
        mut asked: Vec<Asked>,
    ) -> Result<Plan<Option<HostQuestions>>, JobError> {
        asked.retain(|item| {
            state
                .jobs
                .get(item.ask)
                .is_some_and(|ask| ask.end().is_none())
        });
        if asked.is_empty() {
            return Ok(Plan::new(Vec::new(), |_, _| None));
        }
        let previous = through.and_then(|id| state.jobs.get(id)?.asking());
        let before = previous.into_iter().flat_map(|asking| &asking.0);
        let mut headers = HashSet::new();
        for item in before.chain(&asked) {
            let header = &item.question.header;
            if !headers.insert(header) {
                return Err(JobError::DuplicateQuestion(header.clone()));
            }
        }
        let mut events = Vec::new();
        let mut changes = Vec::new();
        let mut register = |id, entry: &JobFacts, more| {
            let waiting = JobChange::Advance(JobTransition::WaitingInput);
            entry
                .steps(waiting.step())
                .map_err(|e| Rejected::input(e, id))?;
            events.push((entry.agent.clone(), waiting.event(id)));
            changes.push((id, more));
            Ok::<_, JobError>(())
        };
        for item in &asked {
            let entry = state.job(item.ask)?;
            if entry.background && Some(item.ask) != through {
                register(item.ask, entry, vec![item.clone()])?;
            }
        }
        let host = match through {
            Some(id) => {
                register(id, state.job(id)?, asked)?;
                None
            }
            None => {
                let background = asked
                    .iter()
                    .any(|item| views::effectively_background(&state.jobs, item.ask));
                let questions = asked.into_iter().map(|item| item.question).collect();
                Some(HostQuestions {
                    questions,
                    background,
                })
            }
        };
        Ok(Plan::new(events, move |state, _| {
            for (id, more) in changes {
                state
                    .jobs
                    .modify(id, |entry, _| match &mut entry.live.asking {
                        Some(before) => before.0.extend(more),
                        None => entry.live.asking = Some(Self(more)),
                    });
                lifecycle::woken(state, id);
            }
            host
        }))
    }

    /// A lone question takes the whole reply unless keyed by just its header.
    /// Decide this before matching keys: even `answer` can be a header.
    fn answers(&self, reply: &Value) -> Result<Vec<(JobId, Value)>, JobError> {
        if let [one] = self.0.as_slice() {
            let answer = reply
                .as_object()
                .filter(|values| values.len() == 1)
                .and_then(|values| values.get(one.question.header.as_str()))
                .unwrap_or(reply);
            return Ok(vec![fitted(one, answer)?]);
        }
        let values = reply.as_object().ok_or(JobError::UnkeyedAnswers)?;
        let mut matched = Vec::new();
        for asked in &self.0 {
            if let Some(answer) = values.get(asked.question.header.as_str()) {
                matched.push((asked, answer));
            }
        }
        if matched.is_empty() {
            return Err(JobError::UnmatchedAnswers);
        }
        if matched.len() != values.len() {
            let known: HashSet<_> = matched
                .iter()
                .map(|(asked, _)| asked.question.header.as_str())
                .collect();
            let unknown = values
                .keys()
                .find(|key| !known.contains(key.as_str()))
                .expect("each pending header is unique");
            return Err(JobError::UnknownQuestion(unknown.clone()));
        }
        matched
            .into_iter()
            .map(|(asked, answer)| fitted(asked, answer))
            .collect()
    }
}

/// `answer` for `asked`'s ask job, as the answer its question takes.
fn fitted(asked: &Asked, answer: &Value) -> Result<(JobId, Value), JobError> {
    let question = &asked.question;
    let answer = skyhook_display::agent::QuestionAnswer::parse(question, answer.clone())
        .ok_or_else(|| JobError::MalformedAnswer {
            header: question.header.clone(),
            multiple: question.multiple,
        })?;
    let answer = serde_json::to_value(answer).expect("answers serialize as JSON");
    Ok((asked.ask, answer))
}

/// Why a reply answers nothing yet, handed back.
pub(super) enum Unrouted {
    /// Its job asks none.
    Unasked(Value),
    /// These asks' mailboxes had no room for their answers.
    Full(Value, Vec<mpsc::Sender<Value>>),
    /// Its job ended resumably, or restarted, since it was read, so the other
    /// way of taking input takes it.
    Moved(Value),
}

/// The answers a reply gives, each with room held in its ask's mailbox, and what
/// each job asking them is left asking.
pub(super) struct Answers {
    sent: Vec<(mpsc::OwnedPermit<Value>, Value)>,
    retired: Vec<Unasked>,
    /// What the answer journals of whom the jobs asking report to.
    released: Option<(AgentId, SessionEvent)>,
}

impl Answers {
    pub(super) fn events(&self) -> impl Iterator<Item = (AgentId, SessionEvent)> {
        let retired = self.retired.iter().filter_map(Unasked::event);
        retired.chain(self.released.iter().cloned())
    }

    /// Whether job `id` still asks once they are given.
    pub(super) fn leave_asking(&self, jobs: &Jobs, id: JobId) -> bool {
        match self.retired.iter().find(|unasked| unasked.job == id) {
            Some(unasked) => unasked.left.is_some(),
            None => jobs.get(id).and_then(JobFacts::asking).is_some(),
        }
    }

    pub(super) fn apply(self, state: &mut CoreState) {
        for (permit, answer) in self.sent {
            permit.send(answer);
        }
        for unasked in self.retired {
            unasked.apply(state);
        }
    }
}

/// What a job is left asking once questions leave it, answered or ended.
pub(super) struct Unasked {
    job: JobId,
    agent: AgentId,
    left: Option<Asking>,
    waiting: bool,
}

impl Unasked {
    /// What the journal records of it while the job waits: it asks again what it
    /// still asks, so its owner is told, or runs on.
    pub(super) fn event(&self) -> Option<(AgentId, SessionEvent)> {
        let state = match self.left {
            Some(_) => JobTransition::WaitingInput,
            None => JobTransition::Running,
        };
        let event = SessionEvent::JobStateChanged {
            job: self.job,
            state,
        };
        self.waiting.then(|| (self.agent.clone(), event))
    }

    pub(super) fn apply(self, state: &mut CoreState) {
        let asked_again = self.waiting && self.left.is_some();
        (state.jobs).modify(self.job, |entry, _| entry.live.asking = self.left);
        if asked_again {
            lifecycle::woken(state, self.job);
        }
    }
}

impl JobManager {
    /// Register a single issuer's batch. The launch index names a child's
    /// answering job even when a script issued the asks.
    pub(crate) async fn register_questions(
        &self,
        child: Option<&AgentId>,
        asked: Vec<Asked>,
    ) -> Result<Option<HostQuestions>, JobError> {
        let through = child
            .map(|child| {
                self.facts(|jobs| jobs.launched(child))
                    .ok_or(JobError::UnownedQuestion)
            })
            .transpose()?;
        self.ask_batch(through, asked).await
    }

    async fn ask_batch(
        &self,
        through: Option<JobId>,
        asked: Vec<Asked>,
    ) -> Result<Option<HostQuestions>, JobError> {
        let declared: Vec<_> = through
            .into_iter()
            .chain(asked.iter().map(|item| item.ask))
            .collect();
        let register = move |state: &CoreState| Asking::register(state, through, asked);
        self.inner
            .store
            .commit_on(declared, Command::Journal, register)
            .await
    }

    /// Answer the questions job `id`, still running, asks with `reply`, refused
    /// whole, answering none, when it does not fit them; the reply back when it
    /// answers nothing yet.
    pub(super) async fn answer(
        &self,
        id: JobId,
        reply: Value,
    ) -> Result<Option<Unrouted>, JobError> {
        if self.facts(|jobs| jobs.get(id).and_then(JobFacts::asking).is_none()) {
            return Ok(Some(Unrouted::Unasked(reply)));
        }
        let answer = move |state: &CoreState| -> Result<_, JobError> {
            if state.job(id)?.resumable_end() {
                return Ok(Plan::new(Vec::new(), move |_, _| {
                    Some(Unrouted::Moved(reply))
                }));
            }
            Ok(match state.jobs.route(id, reply)? {
                Ok(answers) => Plan::new(answers.events().collect(), move |state, _| {
                    answers.apply(state);
                    None
                }),
                Err(unrouted) => Plan::new(Vec::new(), move |_, _| Some(unrouted)),
            })
        };
        self.inner
            .store
            .commit_on([id], Command::Journal, answer)
            .await
    }
}

impl Jobs {
    /// `owner`'s unfinished asks issued under `parent`, or by a model response
    /// without one, that have yet to join a batch.
    pub(crate) fn unbatched(
        &self,
        owner: &AgentId,
        parent: Option<JobId>,
    ) -> impl Iterator<Item = JobId> {
        let asks = (self.unfinished(owner)).filter(move |(_, entry)| {
            entry.spec.parent == parent && entry.ask() == Some(AskPhase::Issued)
        });
        asks.map(|(id, _)| id)
    }

    /// Whether ask `id` holds back a batch: it is live, unlike one let go of, and
    /// has yet to join one.
    pub(crate) fn holds_batch(&self, id: JobId) -> bool {
        matches!(self.lookup(id), Lookup::Held(entry) if entry.live() && entry.ask() == Some(AskPhase::Issued))
    }

    pub(crate) fn advance_ask(&mut self, id: JobId, to: AskPhase) {
        self.modify(id, |entry, _| {
            if let RoleState::Question(phase) = &mut entry.role {
                *phase = to;
            }
        });
    }

    fn answered_through(&self, ask: JobId) -> Option<JobId> {
        self.launched(&self.get(ask)?.agent)
    }

    /// What ending ask job `ask` leaves the job whose question it waits on asking,
    /// unless an answer took the question first.
    pub(super) fn unasked(&self, ask: JobId) -> Option<Unasked> {
        self.unasking(self.answered_through(ask)?, |id| id == ask)
    }

    /// Retire all matching questions from `job` together, keeping the rest in order.
    fn unasking(&self, job: JobId, retire: impl Fn(JobId) -> bool) -> Option<Unasked> {
        let entry = self.get(job)?;
        let Asking(asked) = entry.asking()?;
        // An ask ending after its answer has already left the batch changes nothing.
        let first = asked.iter().position(|item| retire(item.ask))?;
        let rest = asked[first + 1..].iter().filter(|item| !retire(item.ask));
        let left: Vec<_> = asked[..first].iter().chain(rest).cloned().collect();
        Some(Unasked {
            job,
            agent: entry.agent.clone(),
            left: (!left.is_empty()).then_some(Asking(left)),
            waiting: entry.waiting(),
        })
    }

    /// The answers `reply` gives the questions job `id` asks, each question
    /// leaving every job that asks it as its answer is given, so what a job asks
    /// is only ever unanswered; refused whole when it does not fit them.
    pub(super) fn route(
        &self,
        id: JobId,
        reply: Value,
    ) -> Result<Result<Answers, Unrouted>, JobError> {
        let Some(asking) = self.get(id).and_then(JobFacts::asking) else {
            return Ok(Err(Unrouted::Unasked(reply)));
        };
        let (mut sent, mut full) = (Vec::new(), Vec::new());
        let mut answered = BTreeSet::new();
        for (ask, answer) in asking.answers(&reply)? {
            let input = self
                .get(ask)
                .and_then(|entry| Some(entry.live.handles.as_ref()?.input.clone()));
            match input.map(mpsc::Sender::try_reserve_owned) {
                Some(Ok(permit)) => {
                    sent.push((permit, answer));
                    answered.insert(ask);
                }
                Some(Err(mpsc::error::TrySendError::Full(input))) => full.push(input),
                // Its handler stopped listening: it ends unanswered.
                Some(Err(mpsc::error::TrySendError::Closed(_))) | None => {}
            }
        }
        if !full.is_empty() {
            return Ok(Err(Unrouted::Full(reply, full)));
        }
        // A batch belongs to one agent, so all of its asks are answered
        // through the same job, if any. Retire there and at each ask.
        let through = answered.first().and_then(|ask| self.answered_through(*ask));
        let retired = through
            .into_iter()
            .chain(answered.iter().copied())
            .filter_map(|job| self.unasking(job, |ask| answered.contains(&ask)))
            .collect();
        let released = through.and_then(|job| self.released(job));
        Ok(Ok(Answers {
            sent,
            retired,
            released,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::job::tests::{asked, asked_by, runtime};
    use crate::tests::bounded;
    use serde_json::json;
    use std::assert_matches;

    impl JobManager {
        pub(in crate::job) async fn request_input(
            &self,
            id: JobId,
            asked: Vec<Asked>,
        ) -> Result<(), JobError> {
            self.ask_batch(Some(id), asked).await.map(drop)
        }
    }

    type Running = (
        JobId,
        tokio::sync::OwnedMutexGuard<mpsc::Receiver<Value>>,
        crate::job::tests::JobWorker,
    );

    /// A running agent job and `count` background asks of its child under it, each
    /// with its mailbox and worker.
    async fn asking(count: usize) -> (tempfile::TempDir, JobManager, Running, Vec<Running>) {
        let (root, jobs, agent) = runtime().await;
        let owner = JobSpec {
            accepts_input: true,
            role: JobRole::Agent,
            ..crate::tests::job_spec("agent")
        };
        let owner = jobs.test_running(&agent, owner).await;
        let owner = (owner.id(), owner.split());
        let (owner, (owner_input, owner_worker)) = owner;
        let child = jobs.test_install(owner).await;
        let mut asks = Vec::new();
        for _ in 0..count {
            let spec = JobSpec {
                parent: Some(owner),
                role: JobRole::Question,
                background: true,
                accepts_input: true,
                ..crate::tests::job_spec("ask")
            };
            let lease = jobs.test_running(&child, spec).await;
            let id = lease.id();
            let (input, worker) = lease.split();
            asks.push((id, input.lock_owned().await, worker));
        }
        (
            root,
            jobs,
            (owner, owner_input.lock_owned().await, owner_worker),
            asks,
        )
    }

    fn questions(jobs: &JobManager, id: JobId) -> Option<Vec<String>> {
        jobs.store().read(move |state| asked(state, id))
    }

    fn answered() -> JobOutcome {
        JobOutcome::Completed(ToolOutput::new(json!("answered")).into())
    }

    /// Input sent to a job that asks answers its questions, refused whole,
    /// reaching nothing, when it does not fit them. Each question leaves the job
    /// as it is answered, or as its ask ends unanswered, so the job asks only
    /// what is left, its owner told once each time and never of an answered
    /// question. Once it asks none it takes input into its own mailbox.
    #[tokio::test]
    async fn questions_leave_the_job_as_they_are_answered_or_their_asks_end() {
        let (_root, jobs, (owner, mut owner_input, _owner), asks) = asking(4).await;
        let mut asks = asks.into_iter();
        let (first, mut first_input, first_worker) = asks.next().unwrap();
        let (second, mut second_input, _second_worker) = asks.next().unwrap();
        let (third, _third_input, third_worker) = asks.next().unwrap();
        let (fourth, mut fourth_input, _fourth_worker) = asks.next().unwrap();
        let asked = [
            (first, "first"),
            (second, "answer"),
            (third, "third"),
            (fourth, "fourth"),
        ];
        let asked = asked
            .into_iter()
            .flat_map(|(ask, header)| asked_by(ask, header));
        jobs.request_input(owner, asked.collect()).await.unwrap();
        let told = || {
            let records = jobs.store().records();
            let asked = JobTransition::WaitingInput;
            let told = records.iter().filter(|record| {
                matches!(record.event, SessionEvent::JobStateChanged { job, state } if job == owner && state == asked)
            });
            told.count()
        };
        let asking = |headers: &[&str]| {
            let headers = headers.iter().map(|header| (*header).to_owned()).collect();
            assert_eq!(questions(&jobs, owner), Some(headers));
        };
        for unanswerable in [
            json!("unkeyed"),
            json!({"other": 1}),
            json!({"first": "yes", "answer": ["listed"]}),
        ] {
            let refused = jobs.send(owner, unanswerable).await;
            assert_matches!(
                refused,
                Err(JobError::UnkeyedAnswers
                    | JobError::UnmatchedAnswers
                    | JobError::MalformedAnswer { .. })
            );
        }
        let mixed = json!({"first": "yes", "fouth": "no"});
        let refused = jobs.send(owner, mixed).await.unwrap_err();
        assert_matches!(refused, JobError::UnknownQuestion(header) if header == "fouth");
        let reached = [
            &mut first_input,
            &mut second_input,
            &mut fourth_input,
            &mut owner_input,
        ];
        assert!(reached.into_iter().all(|input| input.try_recv().is_err()));
        asking(&["first", "answer", "third", "fourth"]);
        assert_eq!(told(), 1);
        third_worker.fail(answered()).await;
        asking(&["first", "answer", "fourth"]);
        assert_eq!(told(), 2);
        jobs.send(owner, json!({"first": "yes", "fourth": "no"}))
            .await
            .unwrap();
        assert_eq!(first_input.try_recv().unwrap(), json!("yes"));
        assert_eq!(fourth_input.try_recv().unwrap(), json!("no"));
        first_worker.fail(answered()).await;
        asking(&["answer"]);
        assert_eq!(told(), 3);
        let commented = json!({"answer": "two", "comment": "because"});
        jobs.send(owner, commented.clone()).await.unwrap();
        assert_eq!(second_input.try_recv().unwrap(), commented);
        assert_eq!(jobs.snapshot(owner).await.unwrap().state, JobState::Running);
        assert_eq!(told(), 3);
        jobs.send(owner, json!("update")).await.unwrap();
        assert_eq!(owner_input.try_recv().unwrap(), json!("update"));
        assert!(second_input.try_recv().is_err());
    }

    /// A reply sent straight to an ask answers it once and retires its question
    /// from every job asking it, each change journaled once, and the session runs
    /// on: an ask asking only itself, as a root's background ask does, and a
    /// child's, asked by itself and by the agent job it is answered through.
    #[tokio::test]
    async fn a_reply_to_an_ask_retires_its_question_from_every_job_asking_it() {
        let (_root, jobs, (owner, mut owner_input, _owner), mut asks) = asking(1).await;
        let (child_ask, child_input, _child_worker) = asks.pop().unwrap();
        let agent = jobs.snapshot(owner).await.unwrap().agent;
        let spec = JobSpec {
            role: JobRole::Question,
            background: true,
            accepts_input: true,
            ..crate::tests::job_spec("ask")
        };
        let (root_ask, (root_input, _root_worker)) = {
            let lease = jobs.test_running(&agent, spec).await;
            let id = lease.id();
            let (input, worker) = lease.split();
            (id, (input.lock_owned().await, worker))
        };
        let ran_on = |from: usize, job: JobId| {
            let records = jobs.store().records();
            let running = records[from..].iter().filter(|record| {
                let ran = JobTransition::Running;
                matches!(record.event, SessionEvent::JobStateChanged { job: id, state } if id == job && state == ran)
            });
            running.count()
        };
        let child = jobs.snapshot(child_ask).await.unwrap().agent;
        let cases = [
            (root_ask, root_input, None),
            (child_ask, child_input, Some(&child)),
        ];
        for (ask, mut input, child) in cases {
            // Observe the first instant the ask itself takes an answer.
            let visible = Wait::on([Key::Job(ask)], move |state| {
                asked(state, ask)?;
                Some(asked(state, owner))
            });
            let mut visible = Box::pin(jobs.store().until(visible));
            assert!(futures_util::poll!(&mut visible).is_pending());
            let host = jobs
                .register_questions(child, asked_by(ask, "q"))
                .await
                .unwrap();
            let through = child.map(|_| owner);
            assert_eq!(host.is_some(), child.is_none());
            assert_eq!(
                bounded(visible).await.unwrap(),
                through.map(|_| vec!["q".to_owned()])
            );
            let from = jobs.store().records().len();
            jobs.send(ask, json!("yes")).await.unwrap();
            assert_eq!(input.try_recv().unwrap(), json!("yes"));
            assert!(input.try_recv().is_err());
            for asker in std::iter::once(ask).chain(through) {
                assert_eq!(questions(&jobs, asker), None);
                assert_eq!(ran_on(from, asker), 1, "{asker}");
                let state = jobs.snapshot(asker).await.unwrap().state;
                assert_eq!(state, JobState::Running);
            }
        }
        jobs.send(owner, json!("update")).await.unwrap();
        assert_eq!(owner_input.try_recv().unwrap(), json!("update"));
    }

    /// Repeated headers reject the entire batch, even the background asks.
    /// An ask that ended before registration cannot conflict with a live one.
    #[tokio::test]
    async fn only_live_asks_participate_in_batch_registration_and_header_conflicts() {
        let (_root, jobs, (owner, _input, _owner), mut asks) = asking(3).await;
        let (later, _later, _worker) = asks.pop().unwrap();
        let (second, mut input, second_worker) = asks.pop().unwrap();
        let (first, _first, first_worker) = asks.pop().unwrap();
        let batch = || {
            [first, second]
                .into_iter()
                .flat_map(|ask| asked_by(ask, "q"))
                .collect()
        };
        for through in [None, Some(owner)] {
            let refused = jobs.ask_batch(through, batch()).await;
            assert_matches!(refused, Err(JobError::DuplicateQuestion(_)));
            for job in [owner, first, second] {
                assert_eq!(questions(&jobs, job), None);
                assert_eq!(jobs.snapshot(job).await.unwrap().state, JobState::Running);
            }
        }
        first_worker.fail(answered()).await;
        jobs.request_input(owner, batch()).await.unwrap();
        assert_eq!(questions(&jobs, owner), questions(&jobs, second));
        assert_eq!(questions(&jobs, second), Some(vec!["q".to_owned()]));
        let repeated = jobs.request_input(owner, asked_by(later, "q")).await;
        assert_matches!(repeated, Err(JobError::DuplicateQuestion(header)) if header.as_str() == "q");
        assert_eq!(jobs.snapshot(later).await.unwrap().state, JobState::Running);
        // The lone survivor takes a keyed answer, but not one with the wrong shape.
        for malformed in [json!(["listed"]), json!({"q": 1})] {
            let error = jobs.send(owner, malformed).await.unwrap_err();
            assert_matches!(
                error,
                JobError::MalformedAnswer {
                    multiple: false,
                    ..
                }
            );
        }
        assert!(input.try_recv().is_err());
        jobs.send(owner, json!({"q": "keyed"})).await.unwrap();
        assert_eq!(input.try_recv().unwrap(), json!("keyed"));
        second_worker.fail(answered()).await;
        jobs.request_input(owner, batch()).await.unwrap();
        assert_eq!(questions(&jobs, owner), None);
        assert_eq!(jobs.snapshot(owner).await.unwrap().state, JobState::Running);
    }

    /// An answer to a full mailbox waits for room without answering, so one
    /// abandoned meanwhile leaves its question to the next reply, which arrives
    /// once, behind what the mailbox held.
    #[tokio::test]
    async fn a_full_mailbox_defers_the_answer_and_an_abandoned_one_answers_nothing() {
        let (_root, jobs, (owner, _owner_input, _owner), mut asks) = asking(1).await;
        let (ask, input, _worker) = &mut asks[0];
        let ask = *ask;
        for _ in 0..JOB_INPUT_CAPACITY {
            jobs.send(ask, json!("backlog")).await.unwrap();
        }
        jobs.request_input(owner, asked_by(ask, "one"))
            .await
            .unwrap();
        let mut abandoned = Box::pin(jobs.send(owner, json!("abandoned")));
        assert!(futures_util::poll!(&mut abandoned).is_pending());
        drop(abandoned);
        // Its routing, queued on the core, has run once a later change has.
        jobs.store().live(|_| ()).await;
        let waiting = tokio::spawn({
            let jobs = jobs.clone();
            async move { jobs.send(owner, json!("waited")).await }
        });
        let mut received = Vec::new();
        while received.len() <= JOB_INPUT_CAPACITY {
            received.push(bounded(input.recv()).await.unwrap());
        }
        bounded(waiting).await.unwrap().unwrap();
        jobs.send(owner, json!("repeated")).await.unwrap();
        assert!(input.try_recv().is_err());
        let backlog = vec![json!("backlog"); JOB_INPUT_CAPACITY];
        assert_eq!(received[..JOB_INPUT_CAPACITY], backlog);
        assert_eq!(received[JOB_INPUT_CAPACITY], json!("waited"));
    }
}
