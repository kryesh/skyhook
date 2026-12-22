//! One job's facts: its phase, role state and delivery.
use super::*;
use skyhook_config::target::TargetRef;
use skyhook_display::session::{ChangeAuthor, EventRecord, FileChange};

/// Where a job is in its lifecycle. A finished one holds its published outcome.
pub(super) enum Phase {
    Queued,
    Pending,
    Running,
    WaitingInput,
    Finished(Box<Finished>),
}

/// A published outcome. Saved results and captures stay in the database.
#[derive(Clone)]
pub(super) struct Finished {
    pub(super) end: JobEnd,
    pub(super) images: Vec<ImageRef>,
    pub(super) diagnostic: Option<Diagnostic>,
    pub(super) outcome: Option<skyhook_display::job::Outcome>,
}

impl Finished {
    /// What the journal records of job `job` ending with this outcome.
    pub(super) fn event(&self, job: JobId) -> SessionEvent {
        SessionEvent::JobFinished {
            job,
            state: self.end,
            diagnostic: self.diagnostic.clone(),
            images: self.images.clone(),
            outcome: self.outcome,
        }
    }
}

/// A journaled phase change.
pub(super) enum JobChange {
    Advance(JobTransition),
    Finish(Box<Finished>),
}

/// The shape of a change, checked before its event is appended.
#[derive(Clone, Copy)]
pub(super) enum JobStep {
    Advance(JobTransition),
    Finish(JobEnd),
}

/// The job `event`, journaled by `agent`, changes once created, which a commit holds
/// first: its own job events, a child's start in it, and a launched child's turn or
/// job, which count toward the progress of the job `launched` names for its author.
pub(super) fn addressed(
    agent: &AgentId,
    event: &SessionEvent,
    launched: impl FnOnce(&AgentId) -> Option<JobId>,
) -> Option<JobId> {
    use skyhook_display::session::Message;
    match event {
        SessionEvent::JobStateChanged { job, .. }
        | SessionEvent::JobFinished { job, .. }
        | SessionEvent::JobClaimed { job }
        | SessionEvent::JobCancelRequested { job }
        | SessionEvent::JobInjected { job }
        | SessionEvent::JobReleased { job }
        | SessionEvent::JobMessageReleased { job }
        | SessionEvent::JobMessageDelivered { job, .. }
        | SessionEvent::JobChanging { job, .. }
        | SessionEvent::AgentStarted {
            owner_job: Some(job),
            ..
        } => Some(*job),
        SessionEvent::MessageCommitted {
            message: Message::Assistant(_),
        }
        | SessionEvent::JobCreated { .. } => launched(agent),
        SessionEvent::SessionStarted { .. }
        | SessionEvent::TitleSet { .. }
        | SessionEvent::TitleCleared
        | SessionEvent::TargetsUpserted { .. }
        | SessionEvent::AgentStarted {
            owner_job: None, ..
        }
        | SessionEvent::TodosReplaced { .. }
        | SessionEvent::ModelChanged { .. }
        | SessionEvent::ModeChanged { .. }
        | SessionEvent::MessageCommitted { .. }
        | SessionEvent::Status { .. }
        | SessionEvent::ModelContext { .. }
        | SessionEvent::ModelRequested { .. }
        | SessionEvent::Compaction { .. }
        | SessionEvent::ModelAttemptStarted(_)
        | SessionEvent::ModelFailed { .. }
        | SessionEvent::ModelAttemptInterrupted(_)
        | SessionEvent::ResponseCompleted { .. }
        | SessionEvent::CompactionFailed { .. }
        | SessionEvent::Usage { .. }
        | SessionEvent::AgentCompleted
        | SessionEvent::AgentInterrupted
        | SessionEvent::AgentFailed { .. }
        | SessionEvent::FilesChanged { .. } => None,
    }
}

impl JobChange {
    /// The job and change a journaled event records, if it records one.
    pub(super) fn of(event: &SessionEvent) -> Option<(JobId, Self)> {
        match event {
            SessionEvent::JobStateChanged { job, state } => Some((*job, Self::Advance(*state))),
            SessionEvent::JobFinished {
                job,
                state,
                diagnostic,
                images,
                outcome,
            } => Some((
                *job,
                Self::Finish(Box::new(Finished {
                    end: *state,
                    images: images.clone(),
                    diagnostic: diagnostic.clone(),
                    outcome: *outcome,
                })),
            )),
            _ => None,
        }
    }

    pub(super) fn step(&self) -> JobStep {
        match self {
            Self::Advance(transition) => JobStep::Advance(*transition),
            Self::Finish(finished) => JobStep::Finish(finished.end),
        }
    }

    /// What the journal records for this change.
    pub(super) fn event(&self, job: JobId) -> SessionEvent {
        match self {
            Self::Finish(finished) => finished.event(job),
            Self::Advance(state) => SessionEvent::JobStateChanged { job, state: *state },
        }
    }
}

fn admits(state: JobState, step: JobStep) -> bool {
    use JobTransition::{Pending, Running, WaitingInput};
    match (state, step) {
        (JobState::Queued, JobStep::Advance(Pending))
        | (JobState::Pending, JobStep::Advance(Running))
        // A restarted call is asked again before it starts.
        | (JobState::Running, JobStep::Advance(Pending))
        | (JobState::Running | JobState::WaitingInput, JobStep::Advance(WaitingInput))
        | (JobState::WaitingInput, JobStep::Advance(Running)) => true,
        // Input can restart a finished invocation.
        (
            JobState::Completed | JobState::Failed | JobState::Interrupted | JobState::Cancelled,
            JobStep::Advance(Running),
        ) => true,
        // Cancelling an interruption ends its resumability; nothing else
        // supersedes a published outcome.
        (JobState::Interrupted, JobStep::Finish(end)) => end == JobEnd::Cancelled,
        (JobState::Completed | JobState::Failed | JobState::Cancelled, JobStep::Finish(_)) => false,
        (_, JobStep::Finish(_)) => true,
        (_, JobStep::Advance(_)) => false,
    }
}

/// A change the current phase does not admit, and the state that refused it.
pub(super) struct Rejected(JobState);

/// What a role keeps beyond the shared lifecycle.
pub(super) enum RoleState {
    Tool,
    Wait {
        parked: bool,
    },
    /// Live only: how far its question went.
    Question(AskPhase),
    Agent(Child),
    Script {
        /// What a `wait` hosted by this script last reported, so it is not
        /// told twice.
        wait_floor: Option<WaitFloor>,
        reading: bool,
    },
}

impl RoleState {
    pub(super) fn new(role: JobRole) -> Self {
        match role {
            JobRole::Tool => Self::Tool,
            JobRole::Wait => Self::Wait { parked: false },
            JobRole::Question => Self::Question(AskPhase::Issued),
            JobRole::Agent => Self::Agent(Child::default()),
            JobRole::Script => Self::Script {
                wait_floor: None,
                reading: false,
            },
        }
    }
}

/// How far an ask job's question went.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum AskPhase {
    Issued,
    /// It joined a batch of the questions its issuer asks together.
    Batched,
}

/// The agent an agent job launched and the replies it has published.
#[derive(Default)]
pub(super) struct Child {
    /// Installed by the launch; a launch still in progress has none.
    pub(super) agent: Option<AgentId>,
    /// Replies queued for delivery, oldest first, as they are delivered: to its
    /// owner as events while it reports to its owner, otherwise in its foreground
    /// call's result.
    pub(super) messages: Vec<Queued>,
    /// The latest text-only reply, which completing the job makes its result.
    pub(super) answer: Option<Answer>,
    /// Its turns and the jobs it created, across every invocation.
    pub(super) progress: AgentProgress,
    /// Live only: how far the current invocation got toward its child's turn.
    pub(super) start: Start,
    /// Live only, as the holds are: the delivery each outstanding hold of the job
    /// captured, once per hold.
    pub(super) held: Vec<u64>,
}

/// Whether an invocation's child has taken the work that begins it. Until then
/// no turn of its runs for an interrupt to stop, so the interrupt stops the
/// invocation itself.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum Start {
    #[default]
    Pending,
    /// Interrupted first: the child's first take parks its turn interrupted.
    Preempted,
    Begun,
}

/// A reply queued for delivery, stamped when it was queued.
pub(super) struct Queued {
    pub(super) stamp: u64,
    pub(super) reply: AgentMessage,
    /// When its turn committed, in epoch milliseconds.
    pub(super) at: i64,
    /// Live only, as the holds are: the pending delivery that presented it as its
    /// invocation's result before a restart superseded that result. A read that
    /// captured that delivery has it already, so it is held from its owner while
    /// such a hold is outstanding.
    pub(super) superseded: Option<u64>,
}

impl Queued {
    /// The reply as a foreground call carries it.
    pub(super) fn child_reply(&self) -> ChildReply {
        ChildReply {
            text: self.reply.text.clone(),
            at: chrono::DateTime::from_timestamp_millis(self.at).unwrap_or_default(),
        }
    }
}

/// A child's candidate answer.
#[derive(Kinds)]
#[kinds(name = AnswerKind, serde(rename_all = "snake_case"))]
pub(crate) enum Answer {
    /// Held until its invocation resolves: any end but completion, a later turn or
    /// `notify_owner` releases it.
    Held { reply: AgentMessage, at: i64 },
    /// Released to the owner early, and still queued: completion withdraws it, as
    /// the result delivers it.
    Released(MessageSeq),
    /// The result completion made it, which its owner has yet to see: a restart
    /// before then supersedes that result, and releases the answer as a reply.
    Result { reply: AgentMessage, at: i64 },
}

impl Child {
    /// Queue a reply for delivery.
    pub(super) fn queue(&mut self, reply: AgentMessage, at: i64, stamps: &Stamps) {
        let stamp = stamps.now();
        self.messages.push(Queued {
            stamp,
            reply,
            at,
            superseded: None,
        });
    }

    /// The queued replies its owner may be shown, oldest first: all but a
    /// superseded result an outstanding hold captured.
    pub(super) fn deliverable(&self) -> impl Iterator<Item = &Queued> {
        let held = |queued: &&Queued| {
            (queued.superseded).is_some_and(|delivery| self.held.contains(&delivery))
        };
        self.messages.iter().filter(move |queued| !held(queued))
    }

    /// When the newest deliverable reply was queued; replies are delivered oldest
    /// first, so it stays queued while any older one does.
    pub(super) fn queued(&self) -> Option<u64> {
        self.deliverable().last().map(|queued| queued.stamp)
    }

    /// Queue the held answer, if any. An answer already released stays marked,
    /// so completion can still withdraw it.
    pub(super) fn release(&mut self, stamps: &Stamps) {
        let held = self
            .answer
            .take_if(|answer| matches!(answer, Answer::Held { .. }));
        if let Some(Answer::Held { reply, at }) = held {
            self.answer = Some(Answer::Released(reply.message));
            self.queue(reply, at, stamps);
        }
    }

    /// Make the answer the result its completion delivers: withdrawn from the
    /// queued replies if it was released early.
    fn complete(&mut self) {
        self.answer = match self.answer.take() {
            Some(Answer::Held { reply, at }) => Some(Answer::Result { reply, at }),
            Some(Answer::Released(answer)) => (self.messages.iter())
                .position(|queued| queued.reply.message == answer)
                .map(|index| {
                    let Queued { reply, at, .. } = self.messages.remove(index);
                    Answer::Result { reply, at }
                }),
            Some(Answer::Result { .. }) | None => None,
        };
    }

    /// Queue the result a restart supersedes before its owner saw it as a reply,
    /// marked with `presented`, the delivery that presented it.
    fn supersede(&mut self, presented: Option<u64>, stamps: &Stamps) {
        if let Some(Answer::Result { reply, at }) = self.answer.take() {
            self.messages.push(Queued {
                stamp: stamps.now(),
                reply,
                at,
                superseded: presented,
            });
        }
    }

    /// The reply queued for the result that the delivery pending since
    /// `delivery` presented, before a restart superseded it.
    pub(super) fn superseded(&self, delivery: u64) -> Option<MessageSeq> {
        (self.messages.iter())
            .find(|queued| queued.superseded == Some(delivery))
            .map(|queued| queued.reply.message)
    }

    /// A hold that captured `delivery` ended.
    pub(super) fn unhold(&mut self, delivery: u64) {
        if let Some(index) = self.held.iter().position(|held| *held == delivery) {
            self.held.swap_remove(index);
        }
    }
}

/// When what becomes pending for delivery did so: the sequence of the record that
/// made it pending, so a wait floor covers exactly what its wait could see, and a
/// job folded from its own records alone is stamped as the whole journal stamps it.
#[derive(Default)]
pub(crate) struct Stamps(u64);

impl Stamps {
    /// Stamp what `record`, being applied, makes pending.
    pub(super) fn applying(&mut self, record: RecordSeq) {
        self.0 = record.get();
    }

    pub(super) fn now(&self) -> u64 {
        self.0
    }
}

/// The pending stamp and input revision a script's `wait` last reported.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct WaitFloor {
    pub(crate) stamp: u64,
    pub(crate) input: u64,
}

impl Rejected {
    /// Input refused before its append: a published outcome, or a live state
    /// that takes no input.
    pub(super) fn input(self, job: JobId) -> JobError {
        if self.0.is_terminal() {
            JobError::AlreadyTerminal(job)
        } else {
            JobError::InputUnavailable {
                job,
                reason: InputUnavailableReason::State(self.0),
            }
        }
    }
}

pub(super) struct JobFacts {
    /// Its creation record's own, shared with every view of the job.
    pub(super) spec: Arc<JobSpec>,
    pub(super) agent: AgentId,
    pub(super) role: RoleState,
    pub(super) created_at_millis: i64,
    pub(super) phase: Phase,
    pub(super) delivery: DeliveryState,
    pub(super) background: bool,
    pub(super) invocation: Invocation,
    pub(super) timing: RunTiming,
    pub(super) cancel: CancelState,
    /// What the invocation running now may change, until its finish journals it.
    pub(super) changing: Option<Changing>,
    pub(super) live: Live,
}

/// What a job has only while this process holds it: a job read from the journal
/// starts with none of it.
#[derive(Default)]
pub(super) struct Live {
    /// What it runs with while it can still run. A job created here has them
    /// until it ends with nothing to restart it; one replayed from the journal
    /// gets them only once something restarts it.
    pub(super) handles: Option<JobHandles>,
    /// A finish holds the claim until its outcome applies or fails.
    pub(super) finishing: bool,
    /// The pending deliveries its runs read, which its finish acknowledges,
    /// however it ends.
    pub(super) reads: Vec<Delivery>,
    /// The deliveries its runs captured to present, each held for it from the
    /// capture until it ends, whether or not the read succeeds.
    pub(super) holds: Vec<Delivery>,
    /// What moved its call to the background, when its turn did.
    pub(super) moved: Option<skyhook_display::job::MoveTrigger>,
    /// What it asks, each question until it is answered or its ask ends. A job
    /// read back from the journal outlived its asks, so it asks none.
    pub(super) asking: Option<Asking>,
}

/// Invocation `1` of job `0`: what a worker runs and a finish ends, and the key
/// of the output rows it saves.
#[derive(Clone, Copy)]
pub(crate) struct Run(pub(crate) JobId, pub(crate) Invocation);

impl Run {
    /// Its output rows' key columns: the job and the run's generation.
    pub(crate) fn key(self) -> (u64, i64) {
        (self.0.get(), self.1.number().into())
    }
}

impl JobFacts {
    pub(super) fn role(&self) -> JobRole {
        self.spec.role
    }

    /// The launched agent of an agent job.
    pub(super) fn child(&self) -> Option<&Child> {
        match &self.role {
            RoleState::Agent(child) => Some(child),
            _ => None,
        }
    }

    pub(super) fn child_mut(&mut self) -> Option<&mut Child> {
        match &mut self.role {
            RoleState::Agent(child) => Some(child),
            _ => None,
        }
    }

    /// The journaled projection of the phase.
    pub(super) fn state(&self) -> JobState {
        match &self.phase {
            Phase::Queued => JobState::Queued,
            Phase::Pending => JobState::Pending,
            Phase::Running => JobState::Running,
            Phase::WaitingInput => JobState::WaitingInput,
            Phase::Finished(finished) => finished.end.into(),
        }
    }

    pub(super) fn finished(&self) -> Option<&Finished> {
        match &self.phase {
            Phase::Finished(finished) => Some(finished.as_ref()),
            _ => None,
        }
    }

    pub(super) fn end(&self) -> Option<JobEnd> {
        self.finished().map(|finished| finished.end)
    }

    pub(super) fn ended(&self) -> Option<Ended> {
        self.finished().map(|finished| Ended {
            end: finished.end,
            diagnostic: finished.diagnostic.clone(),
        })
    }

    /// What it asks, whatever its phase: an agent job's child asks across the
    /// invocations its job runs.
    pub(super) fn asking(&self) -> Option<&Asking> {
        self.live.asking.as_ref()
    }

    pub(super) fn waiting(&self) -> bool {
        matches!(self.phase, Phase::WaitingInput)
    }

    /// How far an ask job's question went.
    pub(super) fn ask(&self) -> Option<AskPhase> {
        match self.role {
            RoleState::Question(phase) => Some(phase),
            _ => None,
        }
    }

    /// Whether the phase admits `step`.
    pub(super) fn admits(&self, step: JobStep) -> Result<(), Rejected> {
        let state = self.state();
        admits(state, step).then_some(()).ok_or(Rejected(state))
    }

    /// Whether the phase admits `step` within the invocation running now: only a
    /// resume starts the next, so a finished one takes no further step.
    pub(super) fn steps(&self, step: JobStep) -> Result<(), Rejected> {
        let state = self.state();
        (self.end().is_none() && admits(state, step))
            .then_some(())
            .ok_or(Rejected(state))
    }

    /// Whether invocation `run` is current and its phase admits ending with `end`.
    /// Only a requested cancellation ends an interruption, never its own worker.
    pub(super) fn ends(&self, Run(_, invocation): Run, end: JobEnd) -> bool {
        self.invocation == invocation
            && self.admits(JobStep::Finish(end)).is_ok()
            && (self.end().is_none() || self.cancel_requested())
    }

    /// Enter the phase a change moves to, with every effect on delivery it
    /// implies; the caller checked that the phase admits it.
    pub(super) fn enter(&mut self, change: JobChange, stamps: &Stamps) {
        match change {
            // Asked again before it starts, it launches anew.
            JobChange::Advance(JobTransition::Pending) => {
                self.phase = Phase::Pending;
                self.changing = None;
            }
            JobChange::Advance(JobTransition::Running) => {
                match self.end() {
                    // A new invocation: the new outcome is a new delivery.
                    Some(previous) => {
                        // An interrupted foreground invocation still has its original
                        // waiter. Any other restart supersedes what its call would
                        // read, and reports through delivery.
                        if previous != JobEnd::Interrupted {
                            self.background = true;
                        }
                        let presented = match self.delivery {
                            DeliveryState::Pending { stamp } => Some(stamp),
                            DeliveryState::Acknowledged => None,
                        };
                        self.invocation = Invocation::nth(self.invocation.number() + 1);
                        // A cancellation ended an invocation, not those input starts.
                        self.cancel = CancelState::Open;
                        self.pend_delivery(stamps);
                        if let Some(child) = self.child_mut() {
                            child.supersede(presented, stamps);
                            child.start = Start::Pending;
                        }
                    }
                    None if self.waiting() => self.pend_delivery(stamps),
                    None => {}
                }
                self.phase = Phase::Running;
            }
            // A question is delivered like an outcome, after the replies before
            // it, whoever waits on the job; its answer arrives as a wake.
            JobChange::Advance(JobTransition::WaitingInput) => {
                self.phase = Phase::WaitingInput;
                self.pend_delivery(stamps);
            }
            JobChange::Finish(finished) => {
                let end = finished.end;
                self.phase = Phase::Finished(finished);
                self.live.finishing = false;
                // Its finish journaled what it may have changed, with it.
                self.changing = None;
                // A child's questions outlive the invocation that ends; any other
                // job's are its own call's.
                if self.child().is_none() {
                    self.live.asking = None;
                }
                // A new delivery even after an earlier question was acknowledged.
                self.pend_delivery(stamps);
                // What still works for the invocation it ends stops with it.
                let ended = self.invocation;
                let attached = (self.live.handles.as_mut()).and_then(|handles| {
                    handles
                        .attached
                        .take_if(|attached| attached.invocation == ended)
                });
                if let Some(attached) = attached {
                    attached.abort.abort();
                }
                let call = !self.background;
                if let Some(child) = self.child_mut() {
                    if end == JobEnd::Completed {
                        child.complete();
                        if call {
                            // Its result saved them, as `saved_replies` read them.
                            child.messages.clear();
                        }
                    } else {
                        child.release(stamps);
                        child.answer = None;
                    }
                }
            }
        }
    }

    /// Waiting on a question for its owner to see. An ask job's question is the
    /// owner's own, answered by the host or the owner's parent, so only its answer
    /// is delivered.
    pub(super) fn asks_owner(&self) -> bool {
        self.waiting() && self.role() != JobRole::Question
    }

    /// What runs it again once it ends, unless a cancellation still in flight is
    /// about to end it.
    pub(super) fn restart(&self) -> Option<Restart> {
        self.restart_shape().filter(|_| !self.cancelling())
    }

    /// What its journaled facts let input run again: the child its call installed,
    /// however it ended, or the call itself, asked for again, while it is stopped
    /// before installing one.
    fn restart_shape(&self) -> Option<Restart> {
        let child = (self.child()).filter(|_| self.spec.accepts_input)?;
        match (self.end(), &child.agent) {
            (_, Some(_)) => Some(Restart::Child),
            (None | Some(JobEnd::Interrupted), None) => Some(Restart::Call),
            (Some(_), None) => None,
        }
    }

    /// Interrupted, and something can restart it, or could until a cancellation
    /// that has yet to end it.
    pub(super) fn suspended(&self) -> bool {
        self.end() == Some(JobEnd::Interrupted) && self.restart_shape().is_some()
    }

    /// Running, with the first invocation an interrupt stopped before it began.
    pub(super) fn preempted(&self) -> bool {
        self.end().is_none()
            && self
                .child()
                .is_some_and(|child| child.start == Start::Preempted)
    }

    /// Not finished, or finished but retained for resumption.
    pub(super) fn live(&self) -> bool {
        self.end().is_none() || self.suspended()
    }

    /// Whether a lifecycle rule can still change it without being addressed by id:
    /// it is unfinished or interrupted, has a delivery or a reply pending, or is a
    /// child agent input can resume. Only journaled facts decide it, so a reopened
    /// session decides it alike.
    pub(super) fn resident(&self) -> bool {
        let replies = self.child().is_some_and(|child| !child.messages.is_empty());
        self.cancellable() || self.unacknowledged() || replies || self.restart_shape().is_some()
    }

    /// Still running, or interrupted: cancellation changes its outcome.
    pub(super) fn cancellable(&self) -> bool {
        self.end().is_none_or(|end| end == JobEnd::Interrupted)
    }

    pub(super) fn cancel_requested(&self) -> bool {
        self.cancel != CancelState::Open
    }

    /// Not ended cancelled, restartable, and its cancellation not yet recorded: the
    /// journal records the request at once, whatever end the job has or comes to.
    /// One still running can publish a failure its worker met first, and an
    /// interruption's cancelled end comes only once the cancellation settles.
    pub(super) fn records_cancel(&self) -> bool {
        self.end() != Some(JobEnd::Cancelled)
            && !self.cancel_recorded()
            && self.restart_shape().is_some()
    }

    pub(super) fn cancel_recorded(&self) -> bool {
        matches!(self.cancel, CancelState::Recorded { .. })
    }

    /// Its current invocation's watchdog is armed and still changes its outcome.
    pub(super) fn cancelling(&self) -> bool {
        self.cancel.watched() == Some(self.invocation) && self.cancellable()
    }

    /// Failed or interrupted, restartable and not cancelled: a session-wide retry
    /// may restart it. Unlike an explicit send, it never restarts Completed, nor
    /// what a recorded cancellation stopped.
    pub(super) fn retryable(&self) -> bool {
        matches!(self.end(), Some(JobEnd::Failed | JobEnd::Interrupted))
            && !self.cancel_recorded()
            && self.restart().is_some()
    }

    /// Finished in a way input can restart, if anything restarts it: once
    /// cancelled, only an agent, whose conversation input resumes.
    pub(super) fn resumable_end(&self) -> bool {
        match self.end() {
            Some(JobEnd::Cancelled) => self.restart_shape().is_some(),
            end => end.is_some(),
        }
    }

    pub(super) fn pend_delivery(&mut self, stamps: &Stamps) {
        self.delivery = DeliveryState::Pending {
            stamp: stamps.now(),
        };
    }

    /// The owner has seen the pending delivery, through a claim or a notification.
    pub(super) fn acknowledge(&mut self) {
        self.delivery = DeliveryState::Acknowledged;
        if let Some(child) = self.child_mut() {
            (child.answer).take_if(|answer| matches!(answer, Answer::Result { .. }));
        }
    }

    /// The owner has claimed the pending delivery. Claiming a foreground job's
    /// outcome is its call returning, with the replies its result saved. A
    /// completed result ends the invocation, after which replies are only
    /// recorded, unless replies came after it; anything else ends the call. A
    /// question is its owner's to read and leaves the call waiting.
    pub(super) fn claimed(&mut self) {
        let left = self.child().is_some_and(|child| !child.messages.is_empty());
        if let Some(end) = self.end()
            && (left || end != JobEnd::Completed)
        {
            self.background = true;
        }
        self.acknowledge();
    }

    /// The replies finishing with `end` saves in the result, oldest first: a
    /// foreground call's completion saves every reply queued for it but an
    /// answer released early, which is the result's own reply. `None` when the
    /// finish saves none, which stays so: a released call stays released.
    pub(super) fn saved_replies(&self, end: JobEnd) -> Option<Vec<&Queued>> {
        let child = (self.child()).filter(|_| !self.background && end == JobEnd::Completed)?;
        let released = match child.answer {
            Some(Answer::Released(answer)) => Some(answer),
            _ => None,
        };
        let mut saved: Vec<_> = (child.messages.iter())
            .filter(|queued| Some(queued.reply.message) != released)
            .collect();
        saved.sort_by_key(|queued| queued.reply.message);
        Some(saved)
    }

    /// Whether its owner is shown what it reports, rather than a call waiting on
    /// it: everything once it is background, and its question, after the replies
    /// before it, whoever waits on it.
    fn reports_to_owner(&self) -> bool {
        self.background || self.asks_owner()
    }

    /// When the newest reply queued for the owner's notifications was queued: a
    /// foreground call's replies travel with its result instead.
    pub(super) fn replies_queued(&self) -> Option<u64> {
        (self.child().and_then(Child::queued)).filter(|_| self.reports_to_owner())
    }

    pub(super) fn unacknowledged(&self) -> bool {
        matches!(self.delivery, DeliveryState::Pending { .. })
    }

    pub(super) fn deliverable(&self) -> bool {
        self.concluded() || self.asks_owner()
    }

    /// Whether it has an outcome to deliver. A retryable interruption keeps parent
    /// waits pending; snapshots still expose the interrupted state to the user.
    pub(super) fn concluded(&self) -> bool {
        !self.live()
    }

    /// The pending delivery a read of this entry presents.
    pub(super) fn delivery(&self, job: JobId) -> Option<Delivery> {
        match self.delivery {
            DeliveryState::Pending { stamp } if self.deliverable() => Some(Delivery { job, stamp }),
            _ => None,
        }
    }

    /// When the lifecycle delivery its owner has yet to see became pending.
    pub(super) fn lifecycle_pending(&self) -> Option<u64> {
        match self.delivery {
            DeliveryState::Pending { stamp } if self.reports_to_owner() && self.deliverable() => {
                Some(stamp)
            }
            _ => None,
        }
    }

    /// What finishing job `id`'s current invocation as `finished` journals of the files
    /// its call may have changed: the paths the journal holds it launched to write,
    /// unless its end proves its operation left them as they were. However it ends, a
    /// launched call whose operation may have run records them: completed, failed, or
    /// cancelled or interrupted with effects unknown, an interruption as a reopen finds
    /// a call its process left running. A call refused before it ran records none. A
    /// call approved in advance runs before the flight that resolves its paths, with
    /// its paths as it spelled them until they come back resolved.
    // A failure's effects are its call's one operation's, so they prove every path
    // the call names unchanged at once.
    pub(super) fn changed(&self, id: JobId, finished: &Finished) -> Option<SessionEvent> {
        let Changes { target, files } = &self.changing.as_ref()?.changes;
        let failed = finished.diagnostic.as_ref();
        if failed.is_some_and(|failed| failed.context.effects.unchanged()) {
            return None;
        }
        Some(SessionEvent::FilesChanged {
            by: ChangeAuthor::Job(id),
            target: target.clone(),
            changes: files.clone(),
        })
    }

    pub(super) fn envelope(&self, id: JobId) -> JobEnvelope {
        let finished = self.finished();
        let diagnostic = finished.and_then(|finished| finished.diagnostic.clone());
        JobEnvelope {
            id,
            agent: self.agent.clone(),
            spec: Arc::clone(&self.spec),
            invocation: self.invocation,
            timing: self.timing,
            state: self.state(),
            images: finished.map_or_else(Vec::new, |finished| finished.images.clone()),
            outcome: finished.and_then(|finished| finished.outcome),
            diagnostic,
            resumable: self.restart_shape().is_some() && !self.cancel_recorded(),
            moved: self.live.moved,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DeliveryState {
    /// `stamp` orders when it became pending.
    Pending {
        stamp: u64,
    },
    Acknowledged,
}

/// What a live job runs with, beside the facts the core holds.
pub(super) struct JobHandles {
    pub(super) input: mpsc::Sender<Value>,
    /// Weak so the worker dropping its context still closes the mailbox.
    pub(super) receiver: std::sync::Weak<tokio::sync::Mutex<mpsc::Receiver<Value>>>,
    /// Unread input of a call interrupted before it installed its child.
    pub(super) pending: Vec<Value>,
    pub(super) cancellation: CancellationToken,
    /// The worker attached to the invocation running it, which a forced abort
    /// or that invocation's finish stops.
    pub(super) attached: Option<Attached>,
}

/// The worker attached to an invocation.
pub(super) struct Attached {
    pub(super) invocation: Invocation,
    pub(super) abort: AbortHandle,
}

/// The files a tool call writes or removes on its target: at least one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Changes {
    target: TargetRef,
    files: Vec<FileChange>,
}

impl Changes {
    /// `files` on `target`, unless there are none.
    pub(crate) fn of(target: TargetRef, files: Vec<FileChange>) -> Option<Self> {
        (!files.is_empty()).then_some(Self { target, files })
    }

    /// What the journal records of job `job`'s invocation launching to change them.
    pub(super) fn event(&self, job: JobId) -> SessionEvent {
        SessionEvent::JobChanging {
            job,
            target: self.target.clone(),
            changes: self.files.clone(),
        }
    }
}

/// What the invocation running now may change, and the record that journaled it as it
/// launched.
pub(super) struct Changing {
    pub(super) record: RecordSeq,
    pub(super) changes: Changes,
}

impl Changing {
    /// What `record` journals an invocation may change, if it journals that.
    pub(super) fn of(record: &EventRecord) -> Option<(JobId, Self)> {
        let SessionEvent::JobChanging {
            job,
            target,
            changes,
        } = &record.event
        else {
            return None;
        };
        let changes = Changes::of(target.clone(), changes.clone())?;
        let record = record.sequence;
        Some((*job, Self { record, changes }))
    }
}

impl Live {
    /// Each invocation gets a fresh mailbox. Input can restart a call whose
    /// previous mailbox was full, and follows everything the call left unread.
    pub(super) fn start(
        &mut self,
        cancellation: CancellationToken,
        follow_up: Option<Value>,
    ) -> Mailbox {
        let pending = self
            .handles
            .take()
            .map_or_else(Vec::new, |handles| handles.pending);
        let follow_up = follow_up.into_iter();
        let capacity = JOB_INPUT_CAPACITY.max(pending.len() + follow_up.len());
        let (input, receiver) = mpsc::channel(capacity);
        for value in pending.into_iter().chain(follow_up) {
            input
                .try_send(value)
                .expect("the new mailbox fits the pending input");
        }
        let receiver = Arc::new(tokio::sync::Mutex::new(receiver));
        self.handles = Some(JobHandles {
            input,
            receiver: Arc::downgrade(&receiver),
            pending: Vec::new(),
            cancellation,
            attached: None,
        });
        receiver
    }
}

/// Whether cancellation was requested, and for which invocation it armed the
/// forced-abort watchdog that settles whatever outcome it still changes; or,
/// requested of a finished job that could still restart, as the journal records
/// it, which no continue then restarts. Input starting its next invocation
/// opens it again. The journal records no watchdog: a reopen arms none.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum CancelState {
    #[default]
    Open,
    Requested {
        watched: Option<Invocation>,
    },
    Recorded {
        watched: Option<Invocation>,
    },
}

impl CancelState {
    pub(super) fn watched(self) -> Option<Invocation> {
        match self {
            Self::Requested { watched } | Self::Recorded { watched } => watched,
            Self::Open => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use skyhook_display::job::JobState;
    use skyhook_display::session::{ChangeAuthor, ChangeKind, FileChange, SessionEvent};

    use crate::tests::{bounded, text};
    use crate::tool::ToolError;

    /// A call journals what it may have changed of the paths it was admitted to write,
    /// as its target resolved them: a relative path in its workspace, through the link a
    /// parent is. A call that completes records them, and so does one whose removal
    /// stopped partway or that was cancelled after its operation was sent. One that
    /// failed leaving its path unchanged, as a removal of a directory with entries does,
    /// records none, nor does one refused before it ran, one cancelled before its
    /// operation was sent, or one that names no path it may write.
    #[tokio::test]
    async fn a_call_journals_the_files_it_may_have_changed() {
        let runtime = crate::tests::TestRuntime::new().await;
        let mut builder = crate::tool::ToolRegistryBuilder::default();
        crate::tool::target_tools::register(&mut builder).unwrap();
        let executor = runtime.executor(builder);
        let workspace = std::fs::canonicalize(runtime.root.path()).unwrap();
        std::fs::create_dir(workspace.join("real")).unwrap();
        std::os::unix::fs::symlink(workspace.join("real"), workspace.join("alias")).unwrap();
        let calls = [
            ("write", json!({"path": "alias/a.txt", "content": "a"})),
            ("read", json!({"path": "alias/a.txt"})),
            (
                "replace",
                json!({"path": "alias/a.txt", "old": "a", "new": "b"}),
            ),
            (
                "replace",
                json!({"path": "alias/a.txt", "old": "a", "new": "c"}),
            ),
            ("write", json!({"path": "alias/a.txt/b", "content": "b"})),
            ("remove", json!({"path": "real"})),
            ("remove", json!({"path": "alias/a.txt"})),
        ];
        let mut ended = Vec::new();
        for (tool, arguments) in calls {
            ended.push(
                executor
                    .run_host(&runtime.agent, tool, arguments)
                    .await
                    .is_ok(),
            );
        }
        assert_eq!(ended, [true, true, true, false, false, false, true]);
        let change = |tool: &str, state, path, kind| {
            let changes = vec![FileChange { path, kind }];
            (tool.to_owned(), state, changes)
        };
        let a = || text(workspace.join("real/a.txt"));
        let mut expected = vec![
            change("write", JobState::Completed, a(), ChangeKind::Written),
            change("replace", JobState::Completed, a(), ChangeKind::Written),
            change("remove", JobState::Completed, a(), ChangeKind::Removed),
        ];
        if let Some(_tree) = crate::tests::LockedTree::new(&workspace) {
            let arguments = json!({"path": "tree", "recursive": true});
            let removed = executor.run_host(&runtime.agent, "remove", arguments).await;
            assert!(removed.is_err());
            let tree = text(workspace.join("tree"));
            expected.push(change(
                "remove",
                JobState::Failed,
                tree,
                ChangeKind::Removed,
            ));
        }
        let late = text(workspace.join("late.txt"));
        let stops = [
            ToolError::cancelled as fn() -> ToolError,
            ToolError::cancelled_before_start,
        ];
        for stop in stops {
            let spec = crate::tests::job_spec("write");
            let lease = runtime.jobs.test_running(&runtime.agent, spec).await;
            let (id, cancellation) = (lease.id(), lease.cancellation_token());
            let files = vec![FileChange {
                path: late.clone(),
                kind: ChangeKind::Written,
            }];
            let target = skyhook_config::target::TargetRef::Root;
            let changes = super::Changes::of(target, files);
            let (_input, worker) = lease.changing(changes).await.unwrap().split();
            let stopped = async move {
                cancellation.cancelled().await;
                stop()
            };
            worker.launch(stopped, "tool handler panicked");
            runtime.jobs.cancel(id).await.unwrap();
            bounded(runtime.jobs.wait(id, true)).await.unwrap();
        }
        let mut changed = Vec::new();
        for record in runtime.store.records() {
            let SessionEvent::FilesChanged {
                by: ChangeAuthor::Job(job),
                target: skyhook_config::target::TargetRef::Root,
                changes,
            } = &record.event
            else {
                continue;
            };
            let ended = runtime.jobs.snapshot(*job).await.unwrap();
            changed.push((ended.spec.tool.clone(), ended.state, changes.clone()));
        }
        expected.push(change(
            "write",
            JobState::Cancelled,
            late,
            ChangeKind::Written,
        ));
        assert_eq!(changed, expected);
    }
}
