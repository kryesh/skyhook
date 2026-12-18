//! Durable per-agent advisory checklists.

use std::collections::BTreeMap;

use crate::session::{Command, Plan, SessionError, SessionStore};
use skyhook_display::identity::AgentId;
use skyhook_display::session::{EventRecord, RecordSeq, SessionEvent};
use skyhook_display::session::{TodoItem, TodoStatus};

/// One agent's list as the core folds it.
#[derive(Default)]
pub(crate) struct AgentTodos {
    items: Vec<TodoItem>,
    /// The record that last set the list.
    set: RecordSeq,
}

/// Fold one committed record into every agent's list.
pub(crate) fn apply(agents: &mut BTreeMap<AgentId, AgentTodos>, record: &EventRecord) {
    let items = match &record.event {
        SessionEvent::TodosReplaced { items } => items,
        SessionEvent::Compaction { checkpoint } => &checkpoint.todos,
        _ => return,
    };
    let state = agents.entry(record.agent.clone()).or_default();
    state.items.clone_from(items);
    state.set = record.sequence;
}

/// Whether `agent`'s list changed after `frontier`, which makes the list a summary up
/// to it reconciled stale.
pub(crate) fn changed_after(
    agents: &BTreeMap<AgentId, AgentTodos>,
    agent: &AgentId,
    frontier: RecordSeq,
) -> bool {
    agents.get(agent).is_some_and(|state| state.set > frontier)
}

/// A new list, or new statuses for the current one's items in order.
pub(crate) enum TodoUpdate {
    Items(Vec<TodoItem>),
    Statuses(Vec<TodoStatus>),
}

impl From<Vec<TodoItem>> for TodoUpdate {
    fn from(items: Vec<TodoItem>) -> Self {
        Self::Items(items)
    }
}

/// Why a replacement was not applied.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ReplaceError {
    #[error(
        "status gives {given} statuses for a list of {listed} items: give one per item, in order"
    )]
    Statuses { given: usize, listed: usize },
    #[error(transparent)]
    Session(#[from] SessionError),
}

impl SessionStore {
    /// Replace the list or update the statuses of its current items in order.
    pub(crate) async fn replace_todos(
        &self,
        agent: &AgentId,
        update: impl Into<TodoUpdate>,
    ) -> Result<(), ReplaceError> {
        let (agent, update) = (agent.clone(), update.into());
        self.commit(Command::Journal, move |state| {
            let items = match update {
                TodoUpdate::Items(items) => items,
                TodoUpdate::Statuses(statuses) => {
                    let listed = state.todos.get(&agent).map_or(&[][..], |list| &list.items);
                    if statuses.len() != listed.len() {
                        return Err(ReplaceError::Statuses {
                            given: statuses.len(),
                            listed: listed.len(),
                        });
                    }
                    let restatus = |(item, status): (&TodoItem, TodoStatus)| TodoItem {
                        text: item.text.clone(),
                        status,
                    };
                    listed.iter().zip(statuses).map(restatus).collect()
                }
            };
            let replaced = SessionEvent::TodosReplaced { items };
            Ok(Plan::journal(vec![(agent, replaced)]))
        })
        .await
    }

    /// `agent`'s list.
    pub(crate) fn inspect_todos(&self, agent: &AgentId) -> Vec<TodoItem> {
        self.read(|state| {
            (state.todos.get(agent)).map_or_else(Vec::new, |state| state.items.clone())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn statuses_restatus_the_list_in_order_and_must_cover_it() {
        let fixture = crate::tests::TestRuntime::new().await;
        let (store, agent) = (&fixture.store, &fixture.agent);
        let item = |text: &str, status| TodoItem {
            text: text.parse().unwrap(),
            status,
        };
        let listed = vec![
            item("Inspect", TodoStatus::InProgress),
            item("Change", TodoStatus::Pending),
        ];
        store.replace_todos(agent, listed.clone()).await.unwrap();
        let short = TodoUpdate::Statuses(vec![TodoStatus::Completed]);
        let short = store.replace_todos(agent, short).await.unwrap_err();
        assert!(matches!(
            short,
            ReplaceError::Statuses {
                given: 1,
                listed: 2
            }
        ));
        assert_eq!(store.inspect_todos(agent), listed);
        let statuses = TodoUpdate::Statuses(vec![TodoStatus::Completed, TodoStatus::InProgress]);
        store.replace_todos(agent, statuses).await.unwrap();
        assert_eq!(
            store.inspect_todos(agent),
            [
                item("Inspect", TodoStatus::Completed),
                item("Change", TodoStatus::InProgress)
            ]
        );
    }
}
