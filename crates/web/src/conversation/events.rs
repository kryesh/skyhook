//! Notifications in delivery order. A job can resume, so its current output cannot stand
//! for the message or result this agent received.
use std::sync::Arc;

use skyhook_display::job::JobView;
use skyhook_display::session::{EventRecord, JobEvent, Message, SessionEvent, UserPart};
use skyhook_display::tool::hints::{self, Hints, Syntax};

use super::Key;

/// One job-events part. Hold its record rather than copying all its results on each fold.
#[derive(Clone, Debug)]
pub struct Delivery {
    pub(super) record: Arc<EventRecord>,
    pub(super) index: usize,
}

// A committed part is immutable. Comparing it need not walk the results it holds.
impl PartialEq for Delivery {
    fn eq(&self, other: &Self) -> bool {
        self.key() == other.key()
    }
}

impl Delivery {
    pub fn key(&self) -> Key {
        Key::Part(self.record.sequence, self.index)
    }

    pub fn events(&self) -> &[JobEvent] {
        if let SessionEvent::MessageCommitted {
            message: Message::User(parts),
        } = &self.record.event
            && let UserPart::JobEvents { events } = &parts[self.index]
        {
            return events;
        }
        unreachable!("only a job-events part is a delivery")
    }
}

pub fn summary(batches: &[Delivery]) -> String {
    let count: usize = batches.iter().map(|batch| batch.events().len()).sum();
    let noun = if count == 1 {
        "job event"
    } else {
        "job events"
    };
    let Some(latest) = batches.last().and_then(|batch| batch.events().last()) else {
        return String::new();
    };
    format!("{count} {noun} · {}", heading(latest))
}

pub fn heading(event: &JobEvent) -> String {
    let (tool, name, what) = match event {
        JobEvent::Message(message) => (
            "agent",
            message.name.as_ref(),
            format!("Message #{}", message.message),
        ),
        JobEvent::Job(view) => {
            let tool = view.tool().unwrap_or("job");
            let mut what = view.state().word().to_owned();
            if let Some(outcome) = view
                .result
                .as_ref()
                .and_then(|result| hints::outcome(tool, result))
            {
                what.push_str(&format!(" · {outcome}"));
            }
            if view
                .presentation
                .as_ref()
                .is_some_and(|shown| !shown.truncated().is_empty())
            {
                what.push_str(" · Partial result");
            }
            (
                tool,
                view.meta.as_ref().and_then(|meta| meta.name.as_ref()),
                what,
            )
        }
        JobEvent::Host(_) => return "Host event".to_owned(),
        JobEvent::Edited { paths } => {
            return match paths.len() {
                1 => "Saved 1 file".to_owned(),
                count => format!("Saved {count} files"),
            };
        }
    };
    let id = event.job().map_or(String::new(), |id| format!(" #{id}"));
    let name = name.map_or(String::new(), |name| format!(" · {name}"));
    format!("{tool}{id}{name} · {what}")
}

/// Show a child's final reply alongside the earlier messages, leaving other results to Jobs.
pub fn reply(view: &JobView) -> Option<&str> {
    let hints = Hints::new(view.tool()?, &serde_json::Value::Null);
    let (field, ..) = hints
        .texts()
        .find(|(.., syntax)| *syntax == Syntax::Markdown)?;
    view.result.as_ref()?.get(field)?.as_str()
}
