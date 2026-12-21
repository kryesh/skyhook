//! Notifications in delivery order. A job can resume, so its current output cannot stand
//! for the message or result this agent received.
use std::sync::Arc;

use serde_json::Value;
use skyhook_display::session::{EventRecord, JobEvent, Message, SessionEvent, UserPart};

use super::Key;
use super::tools::{self, OutputPart};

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
    let description = event.description();
    let Some(source) = event.source() else {
        return description;
    };
    let id = source.id.map_or(String::new(), |id| format!(" #{id}"));
    let name = source
        .name
        .map_or(String::new(), |name| format!(" · {name}"));
    format!("{}{id}{name} · {description}", source.tool)
}

/// The recorded view carries the tool name but not its arguments. Use the same
/// result and preview hints as a call without looking up its current job.
pub fn output(event: &JobEvent) -> Vec<OutputPart> {
    match event {
        JobEvent::Job(view) => tools::shown(view.tool().unwrap_or_default(), &Value::Null, view),
        JobEvent::Message(message) => vec![OutputPart::Markdown(message.text.clone())],
        JobEvent::Host(host) => vec![OutputPart::Data(Value::Object(host.view.fields().clone()))],
        JobEvent::Edited { paths } => vec![OutputPart::Data(serde_json::json!(paths))],
    }
}

/// Copy the original payload, including presentation details, not the rendered parts.
pub fn json(event: &JobEvent) -> String {
    match event {
        JobEvent::Job(view) => serde_json::to_string_pretty(view),
        JobEvent::Message(message) => serde_json::to_string_pretty(message),
        JobEvent::Host(host) => serde_json::to_string_pretty(&host.view),
        JobEvent::Edited { paths } => serde_json::to_string_pretty(paths),
    }
    .expect("event payload is JSON")
}

#[cfg(test)]
mod tests {
    use super::*;
    use OutputPart::*;
    use serde_json::json;

    #[test]
    fn a_completion_shows_the_recorded_result_and_copies_the_original_view() {
        let recorded = json!({
            "id": 7, "meta": {"tool": "exec", "name": "check", "parent": 2},
            "result": {"exit": {"code": 3}, "stdout": "[1, 2]", "stderr": "missing"}
        });
        let event = JobEvent::Job(serde_json::from_value(recorded.clone()).unwrap());
        assert_eq!(heading(&event), "exec #7 · check · Completed");
        assert_eq!(
            output(&event),
            [
                Data(json!({"exit": {"code": 3}})),
                Label("stdout".into()),
                Data(json!([1, 2])),
                Label("stderr".into()),
                Text {
                    text: "missing".into(),
                    language: None
                },
            ]
        );
        assert_eq!(
            serde_json::from_str::<Value>(&json(&event)).unwrap(),
            recorded
        );
    }

    #[test]
    fn presentations_show_questions_and_partial_output_even_without_a_result() {
        let questions = json!([{
            "header": "Choice", "prompt": "Which?",
            "options": [{"label": "One", "description": "First option"}]
        }]);
        let waiting = serde_json::from_value(json!({
            "kind": "job", "id": 1, "meta": {"tool": "agent"}, "state": "waiting_input",
            "presentation": {"question": {"questions": questions}}
        }))
        .unwrap();
        assert_eq!(
            output(&waiting),
            [Label("Questions".into()), Data(questions)]
        );
        let partial = serde_json::from_value(json!({
            "kind": "job", "id": 2, "state": "failed", "error": "stopped",
            "presentation": {"preview": {
                "field": "/result/stdout", "lines": ["first"], "total_lines": 7, "next_start": 2
            }}
        }))
        .unwrap();
        assert_eq!(
            output(&partial),
            [
                Error("stopped".into()),
                Label("/result/stdout".into()),
                Text {
                    text: "first".into(),
                    language: None
                },
            ]
        );
    }
}
