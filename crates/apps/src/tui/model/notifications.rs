//! Notifications as the model received them, even after a job resumes.

use super::super::tool_view::{Document, Role, Run};
use super::jobs::{HEADER_DETAIL, state_role};
use super::{Entry, EntryKey};
use crate::text::brief;
use crate::tui::format::clean;
use serde_json::Value;
use skyhook_display::session::JobEvent;
use skyhook_display::tool::hints::Hints;

pub(super) fn job_event_entry(key: EntryKey, event: &JobEvent, args: &Value, open: bool) -> Entry {
    let mut header = vec![
        Run::new("Job event", Role::Plain),
        Run::new(" · ", Role::Muted),
    ];
    if let Some(source) = event.source() {
        header.push(Run::new(source.tool, Role::ToolName));
        if let Some(id) = source.id {
            header.push(Run::new(format!(" #{id}"), Role::Muted));
        }
        if let Some(name) = source.name {
            header.push(Run::new(" · ", Role::Muted));
            header.push(Run::new(brief(name.as_str(), HEADER_DETAIL), Role::Detail));
        }
        header.push(Run::new(" · ", Role::Muted));
    }
    let role = match event {
        JobEvent::Job(view) => state_role(view.state()),
        JobEvent::Message(_) => Role::Plain,
        JobEvent::Host(_) | JobEvent::Edited { .. } => Role::ToolName,
    };
    header.push(Run::new(event.description(), role));
    let body = open.then(|| {
        let mut body = Document::default();
        match event {
            JobEvent::Message(message) => {
                body.line("Agent message received by model", Role::Muted);
                body.markdown(&message.text, 0);
            }
            JobEvent::Job(view) => {
                body.line("Notification received by model", Role::Muted);
                let hints = Hints::new(view.tool().unwrap_or_default(), args);
                body.output(hints, Some(view), &[]);
            }
            JobEvent::Host(host) => {
                body.line("Host event received by model", Role::Muted);
                let view = Value::Object(host.view.fields().clone());
                body.historical_output(Hints::new("host", &Value::Null), &view);
            }
            JobEvent::Edited { paths } => {
                body.line("Paths changed by a person", Role::Muted);
                for path in paths {
                    body.line(clean(path.as_str()), Role::Plain);
                }
            }
        }
        body
    });
    Entry::card(key, header, body)
}

#[cfg(test)]
mod tests {
    use super::super::Surface;
    use super::*;
    use serde_json::json;
    use skyhook_base::job::JobId;
    use skyhook_display::session::RecordSeq;

    #[test]
    fn intermediate_agent_messages_are_historical_expandable_job_events() {
        let job = JobId::new(1).unwrap();
        let message = "Both reviewer gaps are fixed.\nChecking \"native\" replay — next.";
        let reply = JobEvent::Message(skyhook_display::job::AgentMessage {
            id: job,
            name: Some("implement-native-replay".parse().unwrap()),
            message: RecordSeq::default().message(),
            text: message.into(),
        });
        let key = EntryKey::Notification {
            record: RecordSeq::default(),
            block: 0,
            event: 0,
        };
        let card = job_event_entry(key.clone(), &reply, &Value::Null, false);
        assert!(card.expandable() && card.job_id().is_none());
        assert_eq!(card.surface, Surface::Tool);
        let header = format!("Job event · agent #{job} · implement-native-replay · Message #0");
        assert!(card.text().contains(&header));
        let expanded = job_event_entry(key.clone(), &reply, &Value::Null, true).text();
        assert!(expanded.contains(message));

        let question = json!({"id": job, "state": "waiting_input",
            "meta": {"tool": "agent", "name": "review"},
            "presentation": {"question": {"questions": [{"header": "pick", "prompt": "Which one?"}]}}});
        let question = JobEvent::Job(serde_json::from_value(question).unwrap());
        let text = job_event_entry(key, &question, &Value::Null, true).text();
        assert!(
            text.contains(&format!("agent #{job} · review · Input requested")),
            "{text}"
        );
        assert!(text.contains("Which one?"));
    }
}
