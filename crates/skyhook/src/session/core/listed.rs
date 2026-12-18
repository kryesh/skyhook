//! What a list row of a session shows beside its counters, as its core holds it.
use skyhook_display::config::mode::ModeName;
use skyhook_display::product::Presentation;
use skyhook_display::provider::protocol::visible_text;
use skyhook_display::session::{
    Asking, EventRecord, FirstPrompt, Message, ReplyLine, RootTurn, SessionEvent, SessionTitle,
    UserPart,
};

use super::state::Counters;

/// What a list row of an open session shows beside its counters: the row reads it, and
/// each change of it tells the session's host.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Listed {
    pub(super) root: RootTurn,
    pub(super) mode: Option<ModeName>,
    pub(super) title: Option<SessionTitle>,
    pub(super) asking: Asking,
    pub(super) reply: Reply,
    /// The first text the root was sent, which its host is told apart
    /// from the row, as no row shows it.
    pub(super) prompt: Option<FirstPrompt>,
}

/// The start of the root's newest answer, as a session presented as a chat keeps it: one
/// presented as work keeps none, as its rows show none.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) enum Reply {
    #[default]
    Unshown,
    Shown(Option<ReplyLine>),
}

impl Reply {
    /// The reply a session presented as `presentation` keeps, whose newest answer's line
    /// is `line`, where it keeps one.
    pub(super) fn of(presentation: Presentation, line: Option<ReplyLine>) -> Self {
        match presentation {
            Presentation::Chat => Self::Shown(line),
            Presentation::Workbench => Self::Unshown,
        }
    }
}

impl Listed {
    /// Take the line of `record` as the reply, where it is an answer of the root's and
    /// the session keeps one: a response with no text leaves the newest answer's.
    pub(super) fn answered(&mut self, record: &EventRecord) {
        if let Reply::Shown(reply) = &mut self.reply
            && let SessionEvent::MessageCommitted {
                message: Message::Assistant(items),
            } = &record.event
            && record.agent.parent().is_none()
            && let Some(line) = ReplyLine::of(&visible_text(items))
        {
            *reply = Some(line);
        }
    }

    /// Take the opening of `record`'s first text as the prompt's, where it is the first
    /// text the root is sent, as the journal reads it.
    pub(super) fn prompted(&mut self, record: &EventRecord) {
        if let SessionEvent::MessageCommitted {
            message: Message::User(parts),
        } = &record.event
            && self.prompt.is_none()
            && record.agent.parent().is_none()
        {
            self.prompt = parts.iter().find_map(|part| match part {
                UserPart::Text { text } => Some(FirstPrompt::of(text)),
                _ => None,
            });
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
            reply: match &self.reply {
                Reply::Shown(reply) => reply.clone(),
                Reply::Unshown => None,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::session::tests::{committed, host, start_child};
    use crate::session::{CoreState, Schema, SessionStore};
    use crate::tests::TestRuntime;
    use skyhook_display::provider::protocol::AssistantItem;
    use skyhook_display::session::Message;

    /// A chat's row's reply is the line of the root's newest answer with one, live and as
    /// the journal reads it, from its text items in order: an answer without text, and a
    /// child's answer, leave it. A session presented as work has none.
    #[tokio::test]
    async fn the_roots_newest_answer_is_a_chats_reply() {
        use skyhook_display::product::Presentation;
        for presentation in [Presentation::Chat, Presentation::Workbench] {
            let root = tempfile::tempdir().unwrap();
            let (sessions, product) = (root.path().join("sessions"), host());
            let schema = Schema::JOURNAL.presented(presentation);
            let created = SessionStore::create(&sessions, crate::tests::new_id(), host(), schema);
            let store = created.await.unwrap();
            let agent = crate::session::tests::started(&store, root.path()).await;
            let child = start_child(&store, &agent, 0, None, root.path()).await;
            let reply = async || {
                let live = store.read(CoreState::summary).reply;
                let read = SessionStore::summary(&sessions, store.id(), &product, schema);
                assert_eq!(read.await.unwrap().reply, live);
                live.map(String::from)
            };
            let answer = |text| Message::Assistant(vec![AssistantItem::text("answer", 0, text)]);
            let items = vec![
                AssistantItem::reasoning("thought", 0, "Thinking", None),
                AssistantItem::text("gap", 1, "\n\n"),
                AssistantItem::text("first", 2, "First line"),
                AssistantItem::text("rest", 3, " goes on\nand on"),
            ];
            assert_eq!(reply().await, None);
            for (agent, message, line) in [
                (&agent, Message::Assistant(items), "First line goes on"),
                (&agent, answer(" \n\n"), "First line goes on"),
                (&child, answer("A child's"), "First line goes on"),
                (&agent, answer("Newest"), "Newest"),
            ] {
                store
                    .append(agent.clone(), committed(message))
                    .await
                    .unwrap();
                let line = (presentation == Presentation::Chat).then_some(line);
                assert_eq!(reply().await.as_deref(), line, "{presentation:?}");
            }
        }
    }

    /// The first prompt is the whole first text the root is sent, live and as the
    /// journal reads it: a child's text, a message with no text and the root's later
    /// texts leave it.
    #[tokio::test]
    async fn the_first_text_the_root_is_sent_opens_its_prompt() {
        use skyhook_display::session::UserPart;
        let TestRuntime {
            root, store, agent, ..
        } = TestRuntime::new().await;
        let (sessions, product) = (root.path().join("sessions"), host());
        let child = start_child(&store, &agent, 0, None, root.path()).await;
        let prompt = async || {
            let live = store.read(CoreState::prompt);
            let read = SessionStore::found(&sessions, store.id(), &product, Schema::JOURNAL);
            assert_eq!(read.await.unwrap().1, live);
            live.map(String::from)
        };
        let sent = |parts| Message::User(parts);
        let text = |text: &str| UserPart::Text {
            text: text.to_owned(),
        };
        let long = "é\0é".repeat(200);
        let spaced = long.replace('\0', " ");
        assert_eq!(prompt().await, None);
        for (agent, message, opening) in [
            (&child, sent(vec![text("a child's")]), None),
            (&agent, sent(Vec::new()), None),
            (
                &agent,
                sent(vec![text(&long), text("second")]),
                Some(&spaced),
            ),
            (&agent, sent(vec![text("later")]), Some(&spaced)),
        ] {
            store
                .append(agent.clone(), committed(message))
                .await
                .unwrap();
            assert_eq!(prompt().await.as_ref(), opening);
        }
    }
}
