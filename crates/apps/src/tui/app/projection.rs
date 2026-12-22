use super::line::Ask;
use super::prompts::PromptKey;
use super::{App, Phase};
use crate::tui::model;
use crate::tui::model::{Entry, View};
use skyhook_display::identity::AgentId;
use skyhook_display::session::RuntimeEvent;
use skyhook_display::{Refresh, Streamed, Update};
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
            Update::Event(event) => event,
            // The response replaces the live one, or a settled one at its journal
            // position.
            Update::Response(streamed) => {
                self.streamed(streamed);
                return false;
            }
        };
        let mut record = None;
        let mut shown = None;
        match &event.event {
            RuntimeEvent::Record(entry) => {
                if entry.retitles(self.title.is_none()) {
                    self.load_title();
                }
                record = Some(entry.clone());
                self.content_dirty = true;
                self.dirty = true;
            }
            // The record that follows redraws the job's entries.
            RuntimeEvent::Job(job) => self.projection.observe_job(job.id),
            RuntimeEvent::ResponseSettled { agent, request, .. } => {
                self.content_cache.streamed(agent, *request, Refresh::Whole);
                self.dirty |= agent == &self.selected;
                self.content_dirty |= agent == &self.selected;
            }
            RuntimeEvent::Activity { agent, .. } => {
                self.dirty = true;
                self.content_dirty |= agent == &self.selected;
            }
            RuntimeEvent::Phase(_) => {
                self.dirty = true;
                self.content_dirty = true;
            }
            RuntimeEvent::Asked { prompt, asked } => self.asked(*prompt, asked.clone()),
            RuntimeEvent::Unasked(id) => {
                self.remove_prompts(|prompt| prompt.key() == PromptKey::Session(*id));
                self.dirty = true;
            }
            RuntimeEvent::Prepared { .. } => {
                shown = Some(self.snapshot.warnings.clone());
                self.dirty = true;
            }
            RuntimeEvent::TurnCompleted { .. } | RuntimeEvent::Approvals(_) => self.dirty = true,
            RuntimeEvent::JobsUnheld(_)
            | RuntimeEvent::ResponseChanged { .. }
            | RuntimeEvent::Viewers(_)
            | RuntimeEvent::Granted(_)
            | RuntimeEvent::Lapsed(_) => {}
        }
        // An approval can open or close without a journal change to its job.
        let prompt = match &event.event {
            RuntimeEvent::Asked { asked, .. } => asked.approval_job(),
            RuntimeEvent::Unasked(id) => self
                .snapshot
                .views
                .prompts
                .get(id)
                .and_then(|asked| asked.approval_job()),
            _ => None,
        };
        if let Some(job) = prompt {
            self.content_cache.invalidate_job(job);
            self.content_dirty = true;
        }
        let applied = self.snapshot.apply(event);
        if let Some(shown) = shown {
            self.show_warnings(&shown);
        }
        if let Some(record) = record
            && let Some(ordinal) = applied.entry
        {
            self.observe_record(ordinal, &record, applied.fact);
        }
        if let Some((request, superseded)) = &applied.superseded
            && let Some(window) = &mut self.window
            && window.agent == superseded.agent
        {
            window.superseded(*request, superseded);
        }
        let stopped = self.projection.changed(applied.requests, applied.stopped);
        let released = self.projection.release(applied.unheld);
        self.prune(released);
        applied.entry.is_some() || stopped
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
        let selected = agent == self.selected;
        match self.snapshot.streamed(agent, request, change) {
            Ok(refresh) if selected && refresh.visible() => {
                self.content_cache
                    .streamed(&self.selected, request, refresh);
                self.content_dirty = true;
                self.dirty = true;
            }
            Ok(_) => {}
            Err(missed) => self.missed(missed),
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
    }
    /// Let go of what is kept beside the window for jobs it no longer shows, once it
    /// changed or more was `released`, or for a view at all while none shows: one
    /// shown again builds afresh.
    pub(super) fn prune(&mut self, released: bool) {
        let shown = match &mut self.window {
            Some(window) => window.take_pruned(released),
            None => {
                self.projection.take_changes();
                released.then(Default::default)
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

    /// The root's turn ended, or is held, interrupted, or an interrupt already stopped
    /// what the session being created for a draft was for: nothing more to interrupt.
    pub(super) fn root_interrupted(&self) -> bool {
        use super::lifecycle::Creation;
        matches!(
            self.phase,
            Phase::Draft {
                creation: Creation::Interrupted(_),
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
        let owner = self.projection.owner_state(agent, &self.snapshot);
        let prompts = self
            .prompts
            .iter()
            .filter_map(|prompt| self.snapshot.views.prompts.get(&prompt.asked()?));
        self.snapshot.agent_status(&agent.id, owner, prompts)
    }
}
