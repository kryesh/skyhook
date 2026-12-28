//! A compaction checkpoint in the conversation: what triggered it, opening onto the
//! parts it holds.

use super::super::tool_view::{Document, Role, Run, Section, Wrap};
use super::{Entry, EntryKey};
use skyhook_display::session::{CheckpointBody, CompactionCheckpoint, TodoItem, TodoStatus};

/// A todo's mark in the agent tree's status vocabulary, then the roles of the mark and of
/// its text.
pub fn todo_mark(status: TodoStatus) -> (&'static str, Role, Role) {
    match status {
        TodoStatus::Pending => ("·", Role::Muted, Role::Muted),
        TodoStatus::InProgress => ("●", Role::Indicator, Role::Plain),
        TodoStatus::Completed => ("✓", Role::Success, Role::Muted),
    }
}

pub(super) fn checkpoint_entry(
    key: EntryKey,
    checkpoint: &CompactionCheckpoint,
    open: bool,
) -> Entry {
    let header = vec![Run::new(checkpoint.trigger.status(), Role::Muted)];
    let body = open.then(|| {
        let mut body = Document::default();
        for (index, part) in checkpoint.parts().into_iter().enumerate() {
            if index > 0 {
                body.line("", Role::Plain);
            }
            body.line(part.title, Role::Heading);
            match part.body {
                // Each entry is Markdown of its own, a blank line apart as a model reads them.
                CheckpointBody::Entries(entries) => {
                    for (index, entry) in entries.iter().enumerate() {
                        if index > 0 {
                            body.line("", Role::Plain);
                        }
                        body.markdown(entry, 2);
                    }
                }
                CheckpointBody::Todos(todos) => {
                    for todo in todos {
                        listed_todo(&mut body, todo);
                    }
                }
                CheckpointBody::Lines(lines) => {
                    for line in lines {
                        listed(&mut body, 2, vec![Run::new(line, Role::Plain)]);
                    }
                }
            }
        }
        body
    });
    Entry::card(key, header, body)
}

fn listed_todo(body: &mut Document, todo: &TodoItem) {
    let (mark, marked, role) = todo_mark(todo.status);
    for (index, line) in todo.text.as_str().split('\n').enumerate() {
        let text = Run::new(line, role);
        if index == 0 {
            listed(body, 2, vec![Run::new(format!("{mark} "), marked), text]);
        } else {
            listed(body, 4, vec![text]);
        }
    }
}

/// A line under a part's title, wrapped at words.
fn listed(body: &mut Document, indent: usize, runs: Vec<Run>) {
    body.sections.push(Section::Text {
        indent,
        runs,
        wrap: Wrap::Words,
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_multiline_todo_keeps_its_lines_under_one_mark() {
        let todo = TodoItem {
            text: "Check the build\n\nthen test".parse().unwrap(),
            status: TodoStatus::InProgress,
        };
        let mut body = Document::default();
        listed_todo(&mut body, &todo);
        let lines: Vec<_> = body.lines(None).iter().map(ToString::to_string).collect();
        assert_eq!(lines, ["  ● Check the build", "    ", "    then test"]);
    }
}
