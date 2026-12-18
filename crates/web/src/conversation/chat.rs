//! A chat's conversation: the same items, each run of folded reasoning and finished tool
//! calls folded into one row of steps that opens onto them. Reasoning that ended as a line
//! of its own stays in the conversation, between the rows of steps before and after it. A
//! run of tool calls still waiting on a person is left out, as the card that asks shows it.
use super::tools::{Ran, RowState};
use super::{Item, Kind, Reasoning, ReasoningShown};

/// Whether a row's steps are still running, and since when the longest running of them
/// has, where that is known. The last row runs while its agent works, whatever its steps
/// do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Progress {
    Done,
    Running { since: Option<i64> },
}

impl Progress {
    fn running(&mut self, began: Option<i64>) {
        let earlier = match *self {
            Self::Done => None,
            Self::Running { since } => since,
        };
        *self = Self::Running {
            since: earlier.into_iter().chain(began).min(),
        };
    }
}

/// A line still streaming may yet gain a body and fold, so it is a step until it ends.
pub(super) fn step(item: &Item) -> bool {
    match &item.kind {
        Kind::Reasoning(Reasoning { shown, live, .. }) => {
            *live || matches!(shown, ReasoningShown::Folded { .. })
        }
        Kind::Tools(_) => true,
        _ => false,
    }
}

/// Each run of steps as one item, named by its first step. The card that asks a person
/// shows the tools waiting on them, which leave no break between steps.
pub fn fold(items: Vec<Item>, working: bool) -> Vec<Item> {
    let mut shown = Vec::new();
    let mut items = items.into_iter().peekable();
    while let Some(first) = items.peek() {
        if !step(first) {
            shown.extend(items.next());
            continue;
        }
        let mut steps = Vec::new();
        let mut count = 0;
        let mut progress = Progress::Done;
        while let Some(item) = items.next_if(step) {
            if let Kind::Tools(rows) = &item.kind {
                if rows
                    .iter()
                    .any(|row| matches!(row.state, RowState::Waiting(_)))
                {
                    continue;
                }
                count += rows.len();
                for row in rows {
                    if matches!(row.state, RowState::Queued | RowState::Running) {
                        progress.running(match row.ran {
                            Ran::Since(since) => Some(since),
                            _ => None,
                        });
                    }
                }
            } else if let Kind::Reasoning(reasoning) = &item.kind {
                count += 1;
                if reasoning.live {
                    progress.running(reasoning.began);
                }
            }
            steps.push(item);
        }
        if let Some(first) = steps.first() {
            if working && items.peek().is_none() {
                progress.running(None);
            }
            shown.push(Item {
                key: first.key.clone(),
                kind: Kind::Steps {
                    count,
                    progress,
                    steps,
                },
            });
        }
    }
    shown
}

/// `1 step`, `3 steps`.
pub fn steps(count: usize) -> String {
    match count {
        1 => "1 step".to_owned(),
        count => format!("{count} steps"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conversation::Key;
    use crate::conversation::tools::{ToolRow, Waiting};
    use skyhook_display::session::RecordSeq;

    /// A chat folds each run of folded reasoning and tool rows not waiting on a person into
    /// one row of steps, counting each row; reasoning that ended as a line of its own
    /// stays in the conversation, between two rows, and is a step while it streams; a run
    /// still waiting on a person is left out. A row of steps runs while any of its steps
    /// does, since the longest running began, and the last row while its agent works.
    #[test]
    fn a_chat_folds_reasoning_and_calls_into_steps_running_while_any_runs() {
        let reasoning = |at, shown, began: Option<i64>| Item {
            key: Key::Part(RecordSeq::new(at), 0),
            kind: Kind::Reasoning(Reasoning {
                shown,
                live: began.is_some(),
                began,
                ended: None,
            }),
        };
        let folded = || ReasoningShown::Folded {
            title: "title".into(),
            suffix: None,
            body: "x".into(),
        };
        let call = serde_json::json!({"id": "c", "name": "read", "arguments": {}});
        let call = serde_json::from_value(call).unwrap();
        let rows = |at, state, ran| {
            let mut row = ToolRow::call(RecordSeq::new(at).message(), &call, None);
            row.state = state;
            row.ran = ran;
            Item {
                key: Key::Tools(row.key.clone()),
                kind: Kind::Tools(vec![row.clone(), row]),
            }
        };
        let text = |at| Item {
            key: Key::Part(RecordSeq::new(at), 0),
            kind: Kind::Text("answer".into()),
        };
        let waiting = RowState::Waiting(Waiting::Approval);
        let took = || Ran::Took { since: 0, ms: 1 };
        let items = vec![
            reasoning(1, folded(), None),
            rows(2, RowState::Done, took()),
            reasoning(3, ReasoningShown::Inline("x".into()), None),
            rows(4, RowState::Done, took()),
            text(5),
            rows(6, waiting, Ran::Since(0)),
            text(7),
            reasoning(8, ReasoningShown::Inline("x".into()), Some(9)),
            rows(10, RowState::Running, Ran::Since(4)),
        ];
        let told = |items: &[Item], working| -> (Vec<String>, Vec<Option<Progress>>) {
            (fold(items.to_vec(), working).into_iter())
                .map(|item| match item.kind {
                    Kind::Steps {
                        count, progress, ..
                    } => (steps(count), Some(progress)),
                    _ => (format!("{:?}", item.key), None),
                })
                .unzip()
        };
        let at = |seq| format!("{:?}", Key::Part(RecordSeq::new(seq), 0));
        let (shown, progress) = told(&items, false);
        let (three, two) = ("3 steps".to_owned(), "2 steps".to_owned());
        assert_eq!(shown, [three.clone(), at(3), two, at(5), at(7), three]);
        let (done, running) = (Progress::Done, Progress::Running { since: Some(4) });
        let rested = [Some(done), None, Some(done), None, None, Some(running)];
        assert_eq!(progress, rested);
        assert_eq!(told(&items, true).1, rested);
        let last = |working| told(&items[..4], working).1.pop().flatten();
        let working = Progress::Running { since: None };
        assert_eq!((last(false), last(true)), (Some(done), Some(working)));
    }
}
