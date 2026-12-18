//! Job notifications as the model received them, headed by the job's current state, host
//! events as the host gave them, and the files a person saved.

use super::super::tool_view::{Document, Role, Run};
use super::jobs::{HEADER_DETAIL, state_role};
use super::{Entry, EntryKey};
use crate::text::brief;
use crate::tui::format::clean;
use serde_json::Value;
use skyhook_display::job::{JobEnvelope, JobRole};
use skyhook_display::session::JobEvent;
use skyhook_display::tool::hints::Hints;

/// Show the events where the model received them, using their historical payload
/// rather than the job's latest output (the same job may have since resumed). A
/// job card's header shows the job's current state, so a question it asked reads
/// as answered once the job moves on.
pub(super) fn job_event_entry(
    key: EntryKey,
    event: &JobEvent,
    job: Option<&JobEnvelope>,
    open: bool,
) -> Entry {
    let mut header = vec![
        Run::new("Job event", Role::Plain),
        Run::new(" · ", Role::Muted),
    ];
    // A notification key is never a job key: output refresh must not
    // replace historical content with a live job card.
    let mut body = open.then(Document::default);
    match event {
        JobEvent::Message(message) => {
            let tool = job.map_or(JobRole::Agent.as_str(), |job| job.spec.tool.as_str());
            header.push(Run::new(tool, Role::ToolName));
            header.push(Run::new(format!(" #{}", message.id), Role::Muted));
            let name = (message.name.as_ref())
                .or_else(|| job.and_then(|job| job.spec.name.as_ref()))
                .map(|name| name.as_str());
            if let Some(name) = name {
                header.push(Run::new(" · ", Role::Muted));
                header.push(Run::new(brief(&clean(name), HEADER_DETAIL), Role::Detail));
            }
            header.push(Run::new(" · ", Role::Muted));
            header.push(Run::new(
                format!("message #{}", message.message),
                Role::Plain,
            ));
            if let Some(body) = &mut body {
                body.line("Agent message received by model", Role::Muted);
                body.markdown(&message.text, 0);
            }
        }
        JobEvent::Job(job_view) => {
            let id = job_view.id;
            let tool = job_view
                .tool()
                .or_else(|| job.map(|job| job.spec.tool.as_str()))
                .unwrap_or("job");
            let state = job.map_or(job_view.state(), |job| job.state);
            header.push(Run::new(tool, Role::ToolName));
            header.push(Run::new(
                id.map_or(String::new(), |id| format!(" #{id}")),
                Role::Muted,
            ));
            header.push(Run::new(" · ", Role::Muted));
            header.push(Run::new(state.word(), state_role(state)));
            if let Some(body) = &mut body {
                body.line("Notification received by model", Role::Muted);
                let args = job.map_or(&Value::Null, |job| &job.spec.arguments);
                body.output(Hints::new(tool, args), Some(job_view), &[]);
            }
        }
        JobEvent::Host(host) => {
            header.push(Run::new("host", Role::ToolName));
            if let Some(body) = &mut body {
                body.line("Host event received by model", Role::Muted);
                let view = Value::Object(host.view.fields().clone());
                body.historical_output(Hints::new("host", &Value::Null), &view);
            }
        }
        JobEvent::Edited { paths } => {
            header.push(Run::new("saved", Role::ToolName));
            header.push(Run::new(" · ", Role::Muted));
            let files = match paths.len() {
                1 => "1 file".to_owned(),
                files => format!("{files} files"),
            };
            header.push(Run::new(files, Role::Plain));
            if let Some(body) = &mut body {
                body.line("Files a person saved, received by model", Role::Muted);
                for path in paths {
                    body.line(clean(path.as_str()), Role::Plain);
                }
            }
        }
    }
    Entry::card(key, header, body)
}

#[cfg(test)]
mod tests {
    use super::super::{Surface, tests::job};
    use super::*;
    use serde_json::json;
    use skyhook_display::job::JobState;
    use skyhook_display::session::RecordSeq;

    #[test]
    fn intermediate_agent_messages_are_historical_expandable_job_events() {
        let mut owner = job(1, JobRole::Agent, JobState::WaitingInput);
        std::sync::Arc::make_mut(&mut owner.spec).name = Some("current-name".parse().unwrap());
        let job = owner.id;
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
        let card = job_event_entry(key.clone(), &reply, None, false);
        assert!(card.expandable() && card.job_id().is_none());
        assert_eq!(card.surface, Surface::Tool);
        let header = format!("Job event · agent #{job} · implement-native-replay · message #0");
        assert!(card.text().contains(&header));
        let expanded = job_event_entry(key.clone(), &reply, None, true).text();
        assert!(expanded.contains(message));

        // A job card is headed by the job's current state over the question it asked.
        let question = json!({"id": job, "state": "waiting_input",
            "presentation": {"question": {"questions": [{"header": "pick", "prompt": "Which one?"}]}}});
        let question = JobEvent::Job(serde_json::from_value(question).unwrap());
        for state in [JobState::WaitingInput, JobState::Completed] {
            owner.state = state;
            let card = job_event_entry(key.clone(), &question, Some(&owner), true);
            let text = card.text();
            assert!(
                text.contains(&format!("agent #{job} · {}\n", state.word())),
                "{text}"
            );
            assert!(text.contains("Which one?"));
        }
        // Its terminal snapshot, under another name, must not relabel or replace
        // the historical message.
        let after = job_event_entry(key, &reply, Some(&owner), true);
        assert_eq!(after.text(), expanded);
    }
}
