//! What a list row of a session shows beside its counters, as its core holds it.
use skyhook_display::config::mode::ModeName;
use skyhook_display::session::{
    EventRecord, Message, RootTurn, SessionEvent, SessionTitle, UserPart,
};

use super::state::Counters;

/// What a list row of an open session shows beside its counters: the row reads it, and
/// each change of it tells the session's host.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Listed {
    pub(super) root: RootTurn,
    pub(super) mode: Option<ModeName>,
    pub(super) title: Option<SessionTitle>,
    /// Whether a prompt the session asked stands unanswered.
    pub(super) asking: bool,
}

impl Listed {
    /// Whether `record` may give the session another title: one set or cleared, or the
    /// root's prompt with text while it has none.
    pub(super) fn retitled_by(&self, record: &EventRecord) -> bool {
        match &record.event {
            SessionEvent::TitleSet { .. } | SessionEvent::TitleCleared => true,
            SessionEvent::MessageCommitted {
                message: Message::User(parts),
            } => {
                self.title.is_none()
                    && record.agent.parent().is_none()
                    && (parts.iter()).any(|part| matches!(part, UserPart::Text { .. }))
            }
            _ => false,
        }
    }

    /// The row it and `counters` make.
    pub(super) fn summary(&self, counters: &Counters) -> skyhook_display::session::SessionSummary {
        skyhook_display::session::SessionSummary {
            title: self.title.clone(),
            last_millis: counters.last_activity.unwrap_or_default(),
            entries: counters.newest.get(),
            mode: self.mode.clone(),
            turn: self.root.clone(),
            asking: self.asking,
        }
    }
}
