use super::line::Ask;
use super::{App, Phase};
use crate::tui::model;
use crate::tui::model::{Entry, View};
use skyhook_display::identity::AgentId;
use skyhook_display::interaction::Asked;
use skyhook_display::session::{Message, RuntimeEvent, SessionEvent};
use skyhook_display::{Streamed, Update};
use skyhook_worker::job::JobId;
use std::time::Instant;

impl App {
    pub fn notice(&mut self, message: impl Into<String>) {
        self.note(self.selected.clone(), message.into());
    }
    pub(super) fn root_notice(&mut self, message: impl Into<String>) {
        self.note(self.root_agent().clone(), message.into());
    }
    fn note(&mut self, agent: AgentId, message: String) {
        if message.trim().is_empty() {
            return;
        }
        match self.phase {
            Phase::Open { .. } => self.ask(Ask::Note { agent, message }),
            // Before the first message, notices are UI-only.
            Phase::Draft { .. } => self.push_local(agent, message),
        }
    }
    /// Transient UI feedback; never sent to the status log or conversation.
    pub fn toast(&mut self, message: impl Into<String>) {
        self.toast = Some((message.into(), Instant::now()));
        self.dirty = true;
    }
    pub fn view(&mut self) -> &mut View {
        self.views.get_mut(&self.selected, self.tab)
    }
    pub fn viewed(&self) -> Option<&View> {
        self.views.get(&self.selected, self.tab)
    }
    /// Fold an update, as the session's stream yields it, into what the app shows of
    /// the session's history and live slice. Returns whether it folded a record.
    pub fn observe(&mut self, update: Update) -> bool {
        let event = match update {
            Update::Event(event) => {
                self.observe_prompt(&event.event);
                event
            }
            // The response replaces the live one, or a settled one at its journal
            // position.
            Update::Response(streamed) => {
                let shown = streamed.agent == self.selected;
                self.streamed(streamed);
                self.prune(false);
                self.dirty |= shown;
                self.content_dirty |= shown;
                return false;
            }
        };
        if let RuntimeEvent::Record(record) = &event.event {
            let retitles = match &record.event {
                SessionEvent::TitleSet { .. } | SessionEvent::TitleCleared => true,
                // An untitled session is named after its root's first prompt.
                SessionEvent::MessageCommitted {
                    message: Message::User(_),
                } => self.title.is_none() && record.agent.parent().is_none(),
                _ => false,
            };
            if retitles {
                self.load_title();
            }
        }
        // A settlement replaces the live response; records reach history through the
        // projection.
        self.content_cache.observe(&event.event);
        let job = match &event.event {
            RuntimeEvent::Job(job) => Some(job.id),
            _ => None,
        };
        let record = match &event.event {
            RuntimeEvent::Record(record) => Some(record.clone()),
            _ => None,
        };
        // A failure replaces the session's state with what reopening shows, which no
        // update carries: it is observed again.
        let replaced = matches!(
            &event.event,
            RuntimeEvent::Phase(skyhook_display::session::SessionPhase::Failed(_))
        );
        let (records, repaint, content) = match &event.event {
            RuntimeEvent::Record(_) => (true, true, true),
            // The record that follows redraws the job's entries.
            RuntimeEvent::Job(_) => (false, false, false),
            // The views it lets go of are kept where they show.
            RuntimeEvent::JobsUnheld(_) => (false, false, false),
            // The stream yields the response in its place.
            RuntimeEvent::ResponseChanged { .. } => (false, false, false),
            RuntimeEvent::ResponseSettled { agent, .. } => {
                (false, agent == &self.selected, agent == &self.selected)
            }
            RuntimeEvent::Activity { agent, .. } => (false, true, agent == &self.selected),
            RuntimeEvent::TurnCompleted { .. } => (false, true, false),
            RuntimeEvent::OutputChanged { job, .. } => (false, self.outputs.changed(*job), false),
            RuntimeEvent::Phase(_) => (false, true, true),
            // What it asks shows beside the conversation, and on its agent's row.
            RuntimeEvent::Asked { .. } | RuntimeEvent::Unasked(_) => (false, true, false),
            // The footer shows it.
            RuntimeEvent::Approvals(_) => (false, true, false),
            // The sidebar shows the servers.
            RuntimeEvent::Prepared { .. } => (false, true, false),
        };
        let prepared = matches!(&event.event, RuntimeEvent::Prepared { .. });
        let shown = prepared.then(|| self.snapshot.warnings.clone());
        let applied = self.snapshot.apply(event);
        if let Some(shown) = shown {
            self.show_warnings(&shown);
        }
        if let Some(record) = record
            && let Some(ordinal) = applied.entry
        {
            self.observe_record(ordinal, &record, applied.fact);
        }
        self.projection.observe_requests(&applied.requests);
        if let Some((request, superseded)) = &applied.superseded
            && let Some(window) = &mut self.window
            && window.agent == superseded.agent
        {
            window.superseded(*request, superseded);
        }
        let released = self.projection.release(applied.unheld);
        self.prune(released);
        // A stopped reading interrupts jobs without a job view of its own.
        for &job in job.iter().chain(&applied.stopped.jobs) {
            self.job_changed(job);
        }
        let records = self.projection.observe_stopped(applied.stopped) || records;
        self.dirty |= repaint;
        self.content_dirty |= content;
        if replaced {
            self.resubscribe();
        }
        records
    }
    /// Whether the viewed agent's streamed responses are on screen: it is viewed on the
    /// Conversation tab of the transcript rather than a view, and the session is in the
    /// foreground, holding a window.
    pub(super) fn presents(&self) -> bool {
        matches!(self.panel, super::Shown::Transcript)
            && self.tab == crate::tui::model::Tab::Conversation
            && self.window.is_some()
    }

    pub(super) fn streamed(&mut self, streamed: Streamed) {
        let Streamed {
            agent,
            request,
            change,
        } = streamed;
        self.content_cache.streamed(&agent, request);
        if let Err(missed) = self.snapshot.streamed(agent, request, change) {
            self.missed(missed);
        }
    }
    /// Fold a record the live slice applied, its agent's entry `ordinal`, which the
    /// slice decided `fact` of.
    fn observe_record(
        &mut self,
        ordinal: u64,
        record: &std::sync::Arc<skyhook_display::session::EventRecord>,
        fact: Option<skyhook_display::session::Fact>,
    ) {
        self.projection.observe(record, &self.snapshot);
        let turn = self.projection.turn_started(&record.agent);
        if let Some(window) = self
            .window
            .as_mut()
            .filter(|window| window.agent == record.agent)
        {
            window.observe(ordinal, record, fact, turn);
        }
        #[cfg(test)]
        self.journal.push(record.clone());
    }
    /// Let go of what is kept beside the window for jobs it no longer shows, once it
    /// changed or more was `released`, or for a view at all while none shows: one
    /// shown again builds afresh.
    pub(super) fn prune(&mut self, released: bool) {
        let shown = match &mut self.window {
            Some(window) => window.take_pruned(released),
            None => {
                self.projection.take_changes();
                Some(Default::default())
            }
        };
        let Some(shown) = shown else {
            return;
        };
        self.projection.retain_seen(&shown);
        let held = &self.snapshot.jobs;
        self.outputs
            .retain(|job| shown.contains(job) || held.contains_key(job));
    }

    fn job_changed(&mut self, job: JobId) {
        self.dirty |= self.outputs.changed(job);
        self.projection.observe_job(job);
    }

    /// Act once on what a burst of observed updates changed: bring the agents in
    /// line with their owner jobs, then what follows from it.
    pub fn observed(&mut self, records: bool) {
        if records {
            self.projection.reconcile(&self.snapshot);
        }
        self.deliver_queue();
    }
    pub(super) fn invalidate_content(&mut self) {
        self.content_dirty = true;
        self.content_cache.invalidate();
    }
    pub fn refresh(&mut self) {
        self.projection.reconcile(&self.snapshot);
        self.dirty = true;
        self.invalidate_content();
    }
    pub fn rebuild_content(&mut self) {
        self.ensure_window();
        let shown = self.track_scope();
        if self.content_dirty
            && let Some(window) = &mut self.window
        {
            let panel = self.scope.as_ref().filter(|_| shown);
            let scope = panel.map(|panel| move || panel.entry());
            let view = self.views.get_mut(&self.selected, self.tab);
            let mut changed = self.projection.take_changes();
            changed.extend(window.take_changes());
            let presentation = model::EntryView {
                agent: &self.selected,
                tab: self.tab,
                view,
                all_details: self.details,
                today: self.clock.day(),
                scope: scope.as_ref().map(|scope| scope as &dyn Fn() -> Entry),
            };
            let catalog = self.phase.catalog(&self.drafts);
            let inputs = model::Inputs {
                live: &self.snapshot,
                window,
                projection: &self.projection,
                presentation,
                outputs: &self.outputs,
                unsaved: &self.unsaved_status,
                catalog: &catalog,
            };
            self.content_cache.update(inputs, changed);
            self.content_dirty = false;
        }
    }
    /// Whether a stop holds what is queued for the root, for `/retry`.
    pub(crate) fn root_held(&self) -> bool {
        let activity = self.snapshot.activity.get(self.root_agent());
        activity.is_some_and(|activity| activity.held)
    }

    /// The root's turn ended, or is held, interrupted, or the session being created for
    /// a draft was for its first action, which an interrupt took back: nothing more to
    /// interrupt.
    pub(super) fn root_interrupted(&self) -> bool {
        use super::lifecycle::Creation;
        matches!(
            self.phase,
            Phase::Draft {
                creation: Creation::Queue,
                ..
            }
        ) || (self.snapshot.activity.get(self.root_agent()))
            .is_some_and(|activity| activity.state.is_retryable())
    }

    pub fn busy(&self) -> bool {
        self.stopping()
            || self.creating()
            || self.owns_root()
            || self.sending()
            || self.snapshot.revision < self.activity_revision
            // Rows a stop holds wait for `/retry`, which is not work.
            || (!self.root_held() && !self.root_rows().is_empty())
            || self
                .snapshot
                .activity
                .get(self.root_agent())
                .is_some_and(|activity| activity.state.is_busy())
    }
    pub(super) fn active_work(&self) -> bool {
        self.busy() || self.snapshot.open_jobs() || std::sync::Arc::strong_count(&self.tasks) > 1
    }
    pub fn agent_status(&self, agent: &model::AgentInfo) -> model::AgentDisplayState {
        let mut asked = self.prompts.iter().filter_map(|prompt| prompt.asked());
        let pending = asked.find(|asked| match asked {
            Asked::Approval(request) => request.agent == agent.id,
            Asked::Questions { agent: owner, .. } => owner == &agent.id,
        });
        match pending {
            Some(Asked::Approval(_)) => {
                model::AgentDisplayState::Waiting(model::WaitReason::Permission)
            }
            Some(Asked::Questions { .. }) => {
                model::AgentDisplayState::Waiting(model::WaitReason::Input)
            }
            None => self.projection.status(agent, &self.snapshot),
        }
    }
}
