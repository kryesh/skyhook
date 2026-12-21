//! What sending a message to a session's root does, which names the composer's button and
//! what its box says before anything is typed; whether a message holds anything to send;
//! and the root's usage under it.
use skyhook_display::provider::protocol::UsageTotals;
use skyhook_display::session::{AgentActivity, ObservedActivity};
use skyhook_media::Attachment;

use skyhook_display::words::{count, input};

/// A selection may contain several files. Even with earlier attachments or
/// text to send, the message isn't ready until every selection has settled.
#[derive(Default)]
pub struct Attachments {
    pub files: Vec<Attachment>,
    /// A read failure belongs to this message, not to a send or queue operation.
    refused: Option<String>,
    reading: usize,
    /// While a new session opens, later files append after this prefix.
    submitted: usize,
}

impl Attachments {
    pub fn submit(&mut self) {
        self.submitted = self.files.len();
    }

    pub fn remove(&mut self, at: usize) {
        self.files.remove(at);
        if at < self.submitted {
            self.submitted -= 1;
        }
    }

    pub fn accepted(&mut self) {
        self.files.drain(..std::mem::take(&mut self.submitted));
    }

    pub fn begin(&mut self) {
        self.refused = None;
        self.reading += 1;
    }

    pub fn read(&mut self, result: Result<Attachment, String>) {
        match result {
            Ok(file) => self.files.push(file),
            Err(error) => self.refused = Some(error),
        }
    }

    pub fn finish(&mut self) {
        self.reading -= 1;
    }

    pub fn ready(&self) -> Option<&[Attachment]> {
        (self.reading == 0).then_some(&self.files)
    }
}

/// File errors and a refused submission can both need attention at once.
pub fn notes(attachments: &Attachments, refused: Option<String>) -> Vec<String> {
    [attachments.refused.clone(), refused]
        .into_iter()
        .flatten()
        .filter(|note| !note.is_empty())
        .collect()
}

/// Interrupt belongs to the running turn, even while Save replaces Queue.
pub fn interruptible(activity: Option<&ObservedActivity>) -> bool {
    activity.is_some_and(|root| root.state.is_busy())
}

/// What sending does now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sending {
    /// The root is busy: a message queues for its next request, and it can be interrupted.
    Queue,
    /// Saving an edit replaces a message without resuming a stopped turn.
    Save,
    /// The root's turn stopped holding messages: a message runs after them.
    AfterHeld,
    /// The root's turn stopped: a message starts it again.
    Stopped,
    Send,
}

impl Sending {
    /// An edit of a paused message waits with the other messages while the stop holds.
    pub fn of(activity: Option<&ObservedActivity>, editing: bool) -> Self {
        match activity {
            _ if editing => Self::Save,
            _ if interruptible(activity) => Self::Queue,
            Some(activity) if activity.holds() => Self::AfterHeld,
            Some(ObservedActivity {
                state: AgentActivity::Stopped(_),
                ..
            }) => Self::Stopped,
            _ => Self::Send,
        }
    }

    /// The button that sends.
    pub fn primary(self) -> &'static str {
        match self {
            Self::Queue => "Queue",
            Self::Save => "Save",
            Self::AfterHeld | Self::Stopped | Self::Send => "Send",
        }
    }

    /// Whether sending is the quiet choice beside continuing what stopped.
    pub fn quiet(self) -> bool {
        matches!(self, Self::AfterHeld | Self::Stopped)
    }

    /// What the box says before anything is typed, `idle` where sending starts a turn.
    pub fn placeholder(self, idle: &'static str) -> &'static str {
        match self {
            Self::Queue => "Queue a message…",
            Self::Save => "Edit queued message…",
            Self::AfterHeld => "Runs after what is held",
            Self::Stopped | Self::Send => idle,
        }
    }
}

/// Whether a message holds nothing to send: no words and nothing attached.
pub fn blank(text: &str, attached: &[Attachment]) -> bool {
    text.trim().is_empty() && attached.is_empty()
}

/// Output, input and uncached input reported by the root's requests.
pub fn usage(totals: &UsageTotals) -> String {
    format!("{} · {}", count(totals.output_tokens), input(totals))
}

#[cfg(test)]
mod tests {
    use super::*;
    use skyhook_display::agent::RowId;
    use skyhook_display::session::{QueuedRow, TurnFailure};

    fn activity(state: AgentActivity, held: bool) -> ObservedActivity {
        let row = QueuedRow {
            id: RowId(1),
            text: "later".into(),
            attachments: 0,
            choice: None,
            mode: None,
            state: skyhook_display::session::QueueState::Waiting,
        };
        ObservedActivity {
            state,
            since: 0,
            queued: vec![row],
            held,
        }
    }

    /// A message holds something to send where it has words or an attachment alone.
    #[test]
    fn an_attachment_alone_is_something_to_send() {
        let note = Attachment::Text {
            file: None,
            content: "notes".into(),
        };
        assert!(blank(" \n", &[]));
        assert!(!blank(" \n", &[note]));
        assert!(!blank("hi", &[]));
    }

    #[test]
    fn a_message_waits_for_all_attachment_selections() {
        let mut attachments = Attachments::default();
        let sendable =
            |files: &Attachments| files.ready().is_some_and(|files| !blank("hello", files));
        assert!(sendable(&attachments));
        attachments.begin();
        attachments.begin();
        attachments.read(Ok(Attachment::Text {
            file: None,
            content: "first".into(),
        }));
        assert!(!sendable(&attachments));
        // A second selection fails while the first still has files to read.
        attachments.read(Err("unreadable".into()));
        attachments.finish();
        assert!(!sendable(&attachments));
        attachments.read(Ok(Attachment::Text {
            file: None,
            content: "last".into(),
        }));
        attachments.finish();
        assert_eq!(attachments.ready().unwrap().len(), 2);
        assert!(sendable(&attachments));
        let refused = Some("not sent".to_owned());
        assert_eq!(
            notes(&attachments, refused.clone()),
            ["unreadable", "not sent"]
        );
        attachments.submit();
        attachments.begin();
        assert_eq!(notes(&attachments, refused), ["not sent"]);
        // The opening answers while a later selection is still being read.
        attachments.remove(0);
        let later = Attachment::Text {
            file: None,
            content: "later".into(),
        };
        attachments.read(Ok(later.clone()));
        attachments.accepted();
        assert!(attachments.ready().is_none());
        attachments.finish();
        assert_eq!(attachments.ready().unwrap(), [later]);
    }

    /// A busy root queues a message; a stopped root runs it after what it holds,
    /// or starts again; an idle one sends it.
    #[test]
    fn sending_follows_the_roots_state() {
        let stopped = AgentActivity::Stopped(TurnFailure::Interrupted);
        let paused = activity(stopped.clone(), true);
        assert_eq!(Sending::of(Some(&paused), true), Sending::Save);
        assert!(!interruptible(Some(&paused)));
        let working = activity(AgentActivity::Working, false);
        assert_eq!(Sending::of(Some(&working), true), Sending::Save);
        assert!(interruptible(Some(&working)));
        let cases = [
            (Some(activity(AgentActivity::Tools, false)), Sending::Queue),
            (
                Some(activity(AgentActivity::Working, false)),
                Sending::Queue,
            ),
            (Some(activity(stopped.clone(), true)), Sending::AfterHeld),
            (Some(activity(stopped, false)), Sending::Stopped),
            (Some(activity(AgentActivity::Idle, false)), Sending::Send),
            (None, Sending::Send),
        ];
        for (activity, sending) in cases {
            assert_eq!(Sending::of(activity.as_ref(), false), sending);
        }
    }
}
