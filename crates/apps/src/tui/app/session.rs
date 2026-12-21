use super::events::Work;
use super::observation::PreparedObservation;
use super::prompts::{PromptKey, UiPrompt};
use super::queue::Edit;
use super::{App, Phase, TITLE_CHARS, scope};
use crate::text::brief;
use crate::tui::model;
use crate::tui::model::Ticket;
use skyhook::display::Sessions;
use skyhook_display::identity::{AgentId, SessionId};
use skyhook_display::interaction::ApprovalMode;
use skyhook_display::session::AgentActivity;
use skyhook_display::session::TitleSource;
use skyhook_display::{AgentGrants, Grants, Rename, SetTitle, Title};
use tokio::sync::mpsc;

/// One open session's place in the host.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SlotKey(u64);
impl SlotKey {
    pub fn next(self) -> Self {
        Self(self.0 + 1)
    }
}

/// What the active session asks of the host that owns every open session.
pub enum HostRequest {
    New,
    Open(SessionId),
    Activate(SlotKey),
    Quit,
}

/// Whether an open session has run here: a reopened one is only viewed until
/// the first call that changes it activates it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Activation {
    Viewed,
    Activated,
}

/// An open session's journal, once one has been observed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PeerSession {
    Draft,
    /// Its journal exists, but none of its activity has been observed yet.
    Started {
        id: SessionId,
        activation: Activation,
    },
    /// `last` is its newest observed activity's time, in epoch milliseconds.
    Open {
        id: SessionId,
        last: i64,
        activation: Activation,
    },
}

impl PeerSession {
    pub fn activated(self) -> bool {
        match self {
            Self::Draft => false,
            Self::Started { activation, .. } | Self::Open { activation, .. } => {
                activation == Activation::Activated
            }
        }
    }
}

/// One open session as the others see it.
#[derive(Clone, PartialEq)]
pub struct Peer {
    pub key: SlotKey,
    pub session: PeerSession,
    /// The session on screen.
    pub current: bool,
    pub state: model::AgentDisplayState,
    pub attention: bool,
    pub working: bool,
}

/// What an agent's grants are read for: the agent, and the newest start or mode change
/// the projection folded.
pub(crate) type GrantsKey = (AgentId, skyhook_display::session::RecordSeq);

/// What a session's peer summary is drawn from: it is summarized again only
/// once this changes.
#[derive(PartialEq)]
pub(super) struct PeerKey {
    session: Option<SessionId>,
    revision: u64,
    prompts: Vec<PromptKey>,
    working: bool,
}

impl App {
    pub fn session_id(&self) -> Option<SessionId> {
        self.facts().map(|facts| facts.id)
    }
    /// Whether this app holds session `id` as it runs: not one that closed under it,
    /// which is opened afresh.
    pub fn holds(&self, id: SessionId) -> bool {
        self.session_id() == Some(id) && !self.closed()
    }
    pub fn root_agent(&self) -> &AgentId {
        self.facts().map_or(&self.selected, |facts| &facts.root)
    }
    /// Show each warning of the session's start the live slice holds that `shown` does
    /// not.
    pub(super) fn show_warnings(&mut self, shown: &[String]) {
        let Some(facts) = self.facts() else {
            return;
        };
        // Configuration and connection warnings describe this installation,
        // not the session: shown in the UI-only status tail, never journaled.
        let root = facts.root.clone();
        let warnings = self.snapshot.warnings.clone();
        for warning in warnings.iter().filter(|warning| !shown.contains(warning)) {
            self.push_local(root.clone(), startup_warning(warning));
        }
    }
    /// What the configuration's loader and the product warned of, then why the saved UI
    /// state could not be read, shown as the session's own warnings are.
    pub fn show_startup(&mut self, warnings: Vec<String>, unreadable: Option<String>) {
        for warning in warnings {
            self.local_notice(startup_warning(&warning));
        }
        if let Some(unreadable) = unreadable {
            self.local_notice(unreadable);
        }
    }
    pub(super) fn set_title(&self, title: &str) {
        let title = brief(title, TITLE_CHARS);
        self.call(SetTitle { title }, |set| {
            let error = set.err()?;
            Some(Work::Notice(format!(
                "Could not save session title: {error}"
            )))
        });
    }
    /// Ask for the session's new title in a prompt of its own. The answer is
    /// kept as brief as an automatic title; an empty one returns the session to
    /// its automatic title.
    pub(super) fn rename_session(&mut self) {
        if self.viewer().is_none() {
            self.toast("Send a message to start the session first");
            return;
        }
        let renaming = |prompt: &UiPrompt| prompt.key() == PromptKey::Rename;
        if self.prompts.iter().any(renaming) {
            return;
        }
        // Only the user's own title is worth editing: an automatic one is what an
        // empty answer returns to.
        let current = (self.title.as_ref())
            .filter(|title| title.source == TitleSource::User)
            .map(|title| brief(&title.text, TITLE_CHARS))
            .unwrap_or_default();
        // Shown at once: input already buffered behind the request answers it.
        self.ask_rename(current);
    }
    pub(super) fn rename(&self, answer: &str) {
        let title = brief(answer, TITLE_CHARS);
        let title = (!title.is_empty()).then_some(title);
        self.call(Rename { title }, |renamed| {
            let error = renamed.err()?;
            Some(Work::Notice(format!("Could not rename session: {error}")))
        });
    }
    /// Ask the session what the viewed agent holds, once for each agent and contract:
    /// the read lands as work.
    pub(crate) fn read_grants(&mut self) {
        if self.asked_grants().is_some() || self.viewer().is_none() {
            return;
        }
        let key = (self.selected.clone(), self.projection.contract);
        self.grants = Some((key.clone(), None));
        let agent = key.0.clone();
        // A read that fails leaves the journaled capabilities shown.
        self.call(Grants { agent }, |read| {
            let grants = read.ok()?;
            Some(Work::Grants { key, grants })
        });
    }
    /// The session answered the read for `key`, which a newer one may have replaced.
    pub(super) fn grants_read(&mut self, key: GrantsKey, grants: AgentGrants) {
        if let Some((read, answer)) = &mut self.grants
            && *read == key
        {
            *answer = Some(grants);
        }
    }
    /// The answer to the read for the viewed agent as it now stands, if the session
    /// was asked: none until it lands.
    fn asked_grants(&self) -> Option<&Option<AgentGrants>> {
        let ((agent, contract), answer) = self.grants.as_ref()?;
        let current = *agent == self.selected && *contract == self.projection.contract;
        current.then_some(answer)
    }
    /// What the session holds of the viewed agent, once it has answered.
    pub(crate) fn grants(&self) -> Option<&AgentGrants> {
        self.asked_grants()?.as_ref()
    }
    /// Read the session's title again; only the newest read is shown.
    pub(super) fn load_title(&mut self) {
        let ticket = Ticket::default();
        self.title_ticket = ticket.clone();
        self.call(Title, |title| Some(Work::Title { ticket, title }));
    }
    /// A draft nobody has typed into: replaced rather than kept alongside.
    pub fn untouched(&self) -> bool {
        self.viewer().is_none() && self.unattended()
    }
    /// A session with nothing to come back for: left rather than kept open, so it
    /// unloads once nobody views it, freeing its lock for the session list.
    pub fn settled(&self) -> bool {
        self.viewer().is_some()
            && self.unattended()
            && self.prompts.is_empty()
            && !self.active_work()
    }
    /// Nothing typed, queued, starting or changed in the scope panel.
    fn unattended(&self) -> bool {
        !self.creating()
            && self.editor.is_empty()
            && matches!(self.edit, Edit::Idle)
            && self.queue.is_empty()
            && !self.sending()
            && self.root_rows().is_empty()
            && !self.scope.as_ref().is_some_and(scope::ScopePanel::edited)
    }
    /// A notice about the interface itself: shown here, never journaled.
    pub fn local_notice(&mut self, message: impl Into<String>) {
        self.push_local(self.selected.clone(), message.into());
    }
    pub(super) fn push_local(&mut self, agent: AgentId, message: String) {
        let entries = self.snapshot.views.entries.get(&agent).copied();
        let after = entries.and_then(|entries| entries.checked_sub(1));
        (self.unsaved_status).push(model::UnsavedStatus {
            agent,
            after,
            message,
        });
        self.dirty = true;
        self.content_dirty = true;
    }
    /// Another session's app, opened from `sessions`, inheriting this one's UI
    /// preferences and draft catalog.
    pub fn sibling(
        &self,
        observation: Option<PreparedObservation>,
        sessions: Sessions,
        tx: mpsc::UnboundedSender<Work>,
    ) -> Self {
        let (workspace, prefs) = (self.workspace.clone(), self.prefs.clone());
        Self::new(
            observation,
            sessions,
            workspace,
            prefs,
            self.drafts.clone(),
            tx,
        )
    }

    /// The approval mode this app shows and switches: its session's, or in a draft the
    /// one a new session opens in; none where it is not a choice.
    pub fn approvals(&self) -> Option<ApprovalMode> {
        match &self.phase {
            Phase::Draft { approvals, .. } => self
                .catalog()
                .approvals
                .map(|default| approvals.unwrap_or(default)),
            Phase::Open { .. } => self.snapshot.views.approvals,
        }
    }

    /// Only a draft holds a local choice. A live session reports its mode to all viewers.
    pub(super) fn choose_approvals(&mut self, mode: ApprovalMode) {
        match &mut self.phase {
            Phase::Draft { approvals, .. } => *approvals = Some(mode),
            Phase::Open { .. } => self.ask(super::line::Ask::Approvals(mode)),
        }
    }
    /// This session as the others see it from `key`.
    pub fn peer(&mut self, key: SlotKey, current: bool) -> Peer {
        let drawn = PeerKey {
            session: self.session_id(),
            revision: self.snapshot.revision,
            prompts: self.prompts.iter().map(UiPrompt::key).collect(),
            working: self.active_work(),
        };
        if let Some((cached, peer)) = &self.peer
            && *cached == drawn
        {
            return Peer {
                key,
                current,
                ..peer.clone()
            };
        }
        let root = self.root_agent();
        let agent = self.projection.agents.iter().find(|a| &a.id == root);
        let activity = self.snapshot.last_activity;
        let activation = match self.snapshot.phase {
            skyhook_display::session::SessionPhase::Viewing => Activation::Viewed,
            _ => Activation::Activated,
        };
        let peer = Peer {
            key,
            session: match (self.session_id(), activity) {
                (Some(id), Some(last)) => PeerSession::Open {
                    id,
                    last,
                    activation,
                },
                (Some(id), None) => PeerSession::Started { id, activation },
                (None, _) => PeerSession::Draft,
            },
            current,
            state: agent.map_or(model::AgentDisplayState::Ready, |a| self.agent_status(a)),
            // A rename is the user's own doing, not the session asking.
            attention: (self.prompts.iter()).any(|prompt| prompt.asked().is_some())
                || matches!(
                    self.snapshot.activity.get(root).map(|activity| &activity.state),
                    Some(AgentActivity::Stopped(failure)) if failure.calls_person()
                ),
            working: self.active_work(),
        };
        self.peer = Some((drawn, peer.clone()));
        peer
    }
}

fn startup_warning(warning: &impl std::fmt::Display) -> String {
    format!("Startup warning: {warning}")
}

#[cfg(test)]
mod tests {
    use super::super::tests::*;
    use super::*;
    use crate::tui::app::events::Hit;
    use crate::tui::editor::TextField;
    use KeyCode::{Char, Enter};
    use crossterm::event::KeyCode;
    use crossterm::event::KeyModifiers as M;

    /// What the configuration's loader and the product warned of at startup shows on the
    /// screen as a startup warning, its controls cleaned, beside the UI state's warning,
    /// and the empty draft still shows the product's placeholder below them.
    #[tokio::test]
    async fn host_startup_warnings_show_on_screen() {
        let (_root, mut app) = draft_fixture().await;
        // A display peer without an account refuses the read, even though this
        // terminal also has an isolated standalone store.
        let remote = served(&app.sessions, std::future::pending()).await;
        let load = crate::state::Prefs::load(
            &remote,
            &app.workspace,
            &app.drafts.product,
            app.rooting(),
            |_| {},
        );
        let (_, unreadable) = bounded(load).await;
        let warning = "/workspace/product.yaml: fixture warning\u{1b}[31m".into();
        app.show_startup(vec![warning], unreadable);
        let screen = draw_sized(&mut app, 120, 24);
        let shown = "Status · Startup warning: /workspace/product.yaml: fixture warning[31m";
        assert!(screen.contains(shown), "{screen}");
        assert!(
            screen.contains("Status · Could not read preferences: "),
            "{screen}"
        );
        assert!(
            screen.contains(crate::tui::theme::look().placeholder),
            "{screen}"
        );
    }

    /// Renaming opens from its key, the palette and the sidebar title, which then
    /// shows the new title; a draft has nothing to rename yet. An open rename
    /// needs no attention from other sessions. Keys typed straight after asking,
    /// before anything else is handled, answer the rename.
    #[tokio::test]
    async fn rename_opens_from_its_entry_points_and_the_sidebar_shows_the_title() {
        let (_root, mut draft) = draft_fixture().await;
        chord(&mut draft, Char('l'));
        let toast = draft.toast.as_ref().map(|(message, _)| message.as_str());
        assert_eq!(toast, Some("Send a message to start the session first"));
        assert!(draft.prompts.is_empty());

        let (_root, mut app) = fixture().await;
        let mut work = capture_work(&mut app);
        let renaming =
            |app: &App| app.prompts.front().map(UiPrompt::key) == Some(PromptKey::Rename);
        key(&mut app, Char('/'), M::NONE);
        press(&mut app, &"rename".chars().map(Char).collect::<Vec<_>>());
        key(&mut app, Enter, M::NONE);
        assert!(renaming(&app) && app.prompt_shown());
        // Asked for by the user, not the session: nothing for peers to announce.
        assert!(!app.peer(SlotKey::default(), false).attention);
        key(&mut app, KeyCode::Esc, M::NONE);

        chord(&mut app, Char('l'));
        press(&mut app, &"Renamed".chars().map(Char).collect::<Vec<_>>());
        key(&mut app, Enter, M::NONE);
        next_title_change(&mut app).await;
        assert!(app.queue.is_empty() && app.prompts.is_empty());
        bounded(async {
            while app.title.as_ref().map(|title| title.text.as_str()) != Some("Renamed") {
                let work = recv(&mut work).await;
                app.work(work);
            }
        })
        .await;
        let buffer = draw_sized_buffer(&mut app, 120, 24);
        let title = app.render.hits.iter().find_map(|(rect, hit)| match hit {
            Hit::SessionTitle => Some(*rect),
            _ => None,
        });
        let title = title.expect("the sidebar shows the title");
        let text: String = (title.x..title.right())
            .map(|x| buffer[(x, title.y)].symbol())
            .collect();
        assert_eq!(text.trim_end(), "Renamed");
        click(&mut app, title);
        assert!(renaming(&app));
        assert_eq!(app.prompt_input().editor.text(), "Renamed");
    }

    /// A draft names only its own starting mode. Neither that nor a later
    /// switch in its session changes another draft or the next one opened.
    #[tokio::test]
    async fn approval_choices_belong_to_one_session() {
        let (_root, mut app) = draft_fixture().await;
        let sibling = app.sibling(None, app.sessions.clone(), app.tx.clone());
        app.choose_approvals(ApprovalMode::Allow);
        assert_eq!(app.approvals(), Some(ApprovalMode::Allow));
        assert_eq!(sibling.approvals(), Some(ApprovalMode::Ask));
        let mut work = capture_work(&mut app);
        app.submit("first".into());
        app.choose_approvals(ApprovalMode::Ask);
        let Work::Started { result } = next_lifecycle(&mut work).await else {
            panic!("the session is created");
        };
        app.session_started(*result.unwrap());
        assert_eq!(app.approvals(), Some(ApprovalMode::Allow));
        bounded(app.flushed()).await;
        let viewer = app.viewer().unwrap().clone();
        let held = bounded(viewer.observe()).await.unwrap().snapshot;
        assert_eq!(held.views.approvals, Some(ApprovalMode::Ask));
        app.choose_approvals(ApprovalMode::Allow);
        bounded(app.flushed()).await;
        let held = bounded(viewer.observe()).await.unwrap().snapshot;
        assert_eq!(held.views.approvals, Some(ApprovalMode::Allow));
        let next = app.sibling(None, app.sessions.clone(), app.tx.clone());
        assert_eq!(sibling.approvals(), Some(ApprovalMode::Ask));
        assert_eq!(next.approvals(), Some(ApprovalMode::Ask));
        shut_down(&app).await;
    }
}
