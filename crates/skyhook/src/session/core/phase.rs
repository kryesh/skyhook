//! What each phase of a session admits.
use std::sync::Arc;

use super::{CoreState, SessionError};
use skyhook_display::session::SessionPhase;

/// What a caller asks of the session, as its phase admits it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Command {
    /// Settle what the process that last ran the session left open.
    Activate,
    /// Start new work: create a job, launch an agent, begin a turn, journal a model
    /// request or an attempt at one, or take input.
    Start,
    /// Record what running work does.
    Journal,
    BeginShutdown,
    Close,
}

/// When an append's entries are dated.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Dated {
    /// When the writer accepts them.
    Now,
    /// At the session's newest activity entry, so they do not advance its last
    /// activity; entry times need not follow sequence order.
    LastActivity,
}

impl CoreState {
    /// The phase the session moves to on `command`, and when what it journals
    /// is dated, unless this phase refuses it. Only a running session that goes
    /// on running journals activity: what a closing one journals is not, as what
    /// a crash leaves is not, nor is what activating a viewed one settles for the
    /// process that stopped. A failed session refuses everything with its
    /// failure.
    pub(crate) fn admits(&self, command: Command) -> Result<(SessionPhase, Dated), SessionError> {
        use Command::*;
        use skyhook_display::session::SessionPhase::*;
        let next = match (self.phase(), command) {
            (Viewing, Activate) => Running,
            // A viewed session never ran, so shutting it down stops nothing and
            // closes it; a closed one has nothing left to stop or close.
            (Viewing | Running | ShuttingDown | Closed, Close)
            | (Viewing | Closed, BeginShutdown) => Closed,
            (Running | ShuttingDown, BeginShutdown) | (ShuttingDown, Journal) => ShuttingDown,
            (Running, Start | Journal) => Running,
            // Closing leaves an interruption suspended, as the journal leaves it for
            // the next process: settling it would let a released owner claim it.
            (Viewing, Start | Journal)
            | (Running, Activate)
            | (ShuttingDown | Closed, Activate | Start)
            | (Closed, Journal)
            | (Failed(_), Activate | Start | Journal | BeginShutdown | Close) => {
                return Err(self.refusal());
            }
        };
        let dated = match (self.phase(), &next) {
            (Running, Running) => Dated::Now,
            _ => Dated::LastActivity,
        };
        Ok((next, dated))
    }

    pub(crate) fn refusal(&self) -> SessionError {
        refusal(self.phase(), self.failure())
    }

    /// What every call reports once the journal failed: its failure.
    pub(crate) fn failed(&self) -> Result<(), SessionError> {
        self.failure().map_or(Ok(()), |_| Err(self.refusal()))
    }
}

/// Why a session in `phase` refuses what the phase does not admit: `failure`, once its
/// journal failed.
pub(crate) fn refusal(phase: &SessionPhase, failure: Option<&Arc<SessionError>>) -> SessionError {
    match failure {
        Some(cause) => SessionError::JournalFailed(cause.clone()),
        None => SessionError::Refused(phase.clone()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{Plan, Schema, SessionStore, tests::host};
    use skyhook_display::session::{SessionEvent, SessionPhase::*};

    /// Each phase admits its commands and moves where they take it: a viewed
    /// session only activates or shuts down, which closes it; a running one does
    /// all but activate; one shutting down only records how its running work
    /// ends; a closed one only shuts down or closes, staying closed. The store
    /// journals what is admitted, except on closing, and nothing it refuses, which
    /// leaves the phase as it was. Only a running session that goes on running
    /// dates what it journals now, the rest at their last activity.
    #[tokio::test]
    async fn the_store_journals_what_its_phase_admits_and_nothing_it_refuses() {
        use Command::*;
        let crate::tests::TestRuntime {
            root, store, agent, ..
        } = crate::tests::TestRuntime::new().await;
        let (sessions, id) = (root.path().join("sessions"), store.id());
        drop(store);
        // Each chain starts from the session reopened to view it.
        let chains: [&[(Command, Option<SessionPhase>)]; 2] = [
            &[
                (Start, None),
                (Activate, Some(Running)),
                (Activate, None),
                (Start, Some(Running)),
                (BeginShutdown, Some(ShuttingDown)),
                (Start, None),
                (Journal, Some(ShuttingDown)),
                (BeginShutdown, Some(ShuttingDown)),
                (Close, Some(Closed)),
                (Journal, None),
                (BeginShutdown, Some(Closed)),
                (Close, Some(Closed)),
            ],
            &[(BeginShutdown, Some(Closed))],
        ];
        for chain in chains {
            let store = SessionStore::open(&sessions, id, &host(), Schema::JOURNAL)
                .await
                .unwrap();
            let mut records = store.records();
            for (command, expected) in chain.iter().cloned() {
                let phase = store.read(|state| state.phase().clone());
                let closes = expected == Some(Closed);
                let journaled = expected.is_some() && !closes;
                if journaled {
                    // Strictly later, so a record dated now would show.
                    crate::tests::past(records.last().unwrap().timestamp_millis).await;
                }
                let before = records.len();
                let status = SessionEvent::Status {
                    message: format!("{command:?}"),
                };
                // A refused command carries its entry, so a write would show.
                let entries = Vec::from_iter((!closes).then(|| (agent.clone(), status)));
                let plan = move |_: &_| Ok::<_, SessionError>(Plan::journal(entries));
                match (store.commit(command, plan).await, &expected) {
                    (Ok(()), Some(_)) => {}
                    (Err(SessionError::Refused(refused)), None) => {
                        assert_eq!(refused, phase, "{command:?}");
                    }
                    (committed, _) => panic!("{phase} {command:?}: {committed:?}"),
                }
                records = store.records();
                assert_eq!(records.len(), before + usize::from(journaled));
                if journaled {
                    let (new, earlier) = records.split_last().unwrap();
                    let activity = earlier.iter().rev().find(|r| r.event.is_activity());
                    let dated_now = new.timestamp_millis != activity.unwrap().timestamp_millis;
                    let now = phase == Running && expected == Some(Running);
                    assert_eq!(dated_now, now, "{phase} {command:?}");
                }
                let next = expected.unwrap_or(phase);
                assert_eq!(store.read(|state| state.phase().clone()), next);
            }
        }
    }
}
