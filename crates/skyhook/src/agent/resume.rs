//! What a session's first work here waits for: what it reads from a root that was not
//! at hand as it opened.

use std::collections::BTreeSet;

use super::{HarnessError, SessionHandle};
use crate::session::{CoreState, SessionStore, Wait};

/// What a session's first work here passes: every call waiting to pass, each until it
/// ends.
#[derive(Default)]
pub(super) struct Gate {
    calls: tokio_util::task::TaskTracker,
}

impl Gate {
    /// Once every call that joined has ended, and with it what it ran here. Shutdown
    /// withdraws them first, so none still waits.
    pub(super) async fn ended(&self) {
        self.calls.close();
        self.calls.wait().await;
    }
}

/// The calls waiting to begin work, each until it is let in or an interrupt or shutdown
/// withdraws it.
#[derive(Default)]
pub(super) struct Waiting {
    next: u64,
    calls: BTreeSet<u64>,
}

#[derive(Clone, Copy)]
struct Waiter(u64);

impl Waiting {
    fn join(&mut self) -> Waiter {
        self.next += 1;
        self.calls.insert(self.next);
        Waiter(self.next)
    }

    /// Let `waiter` in, unless it was withdrawn first.
    fn leave(&mut self, waiter: Waiter) -> bool {
        self.calls.remove(&waiter.0)
    }

    fn withdrawn(&self, waiter: Waiter) -> bool {
        !self.calls.contains(&waiter.0)
    }

    pub(super) fn withdraw(&mut self) -> usize {
        std::mem::take(&mut self.calls).len()
    }
}

/// A call's place among those waiting to begin work, which it leaves however the
/// call ends. Made in the change that joins it, so a caller that abandons the
/// join leaves too.
struct Joined {
    store: SessionStore,
    waiter: Waiter,
    _call: tokio_util::task::task_tracker::TaskTrackerToken,
}

impl Drop for Joined {
    fn drop(&mut self) {
        let waiter = self.waiter;
        self.store.enqueue(move |state| {
            state.agents.resuming_mut().leave(waiter);
        });
    }
}

impl SessionHandle {
    /// Begin the session's work here, as every call that starts work does first: read
    /// what the session reads from its root, where that was not at hand as it opened,
    /// once. A host that prepares work of its own before sending it calls this first. An
    /// interrupt or shutdown withdraws a call waiting here, which returns
    /// [`HarnessError::Interrupted`], up to the moment it is let in: what it waited
    /// for finishing, however it does, and the withdrawal are decided in the
    /// session's order.
    pub async fn resume_work(&self) -> Result<(), HarnessError> {
        let runtime = &self.runtime;
        if runtime.tools.initialized() {
            return Ok(());
        }
        let store = &runtime.store;
        let (joining, calls) = (store.clone(), runtime.gate.calls.clone());
        let join = move |state: &mut CoreState| match state.phase() {
            skyhook_display::session::SessionPhase::Viewing
            | skyhook_display::session::SessionPhase::Running => Ok(Joined {
                waiter: state.agents.resuming_mut().join(),
                store: joining,
                _call: calls.token(),
            }),
            _ => Err(state.refusal()),
        };
        let joined = store.live(join).await?;
        let waiter = joined.waiter;
        let withdrawn =
            move |state: &CoreState| (state.agents.resuming().withdrawn(waiter)).then_some(());
        let begun = tokio::select! {
            biased;
            begun = runtime.tools() => begun.map(drop),
            withdrawn = store.until(Wait::on([], withdrawn)) => {
                withdrawn?;
                return Err(HarnessError::Interrupted);
            }
        };
        // Decided in order with every withdrawal: one that withdrew this call as what
        // it waited for finished keeps it out.
        let enters = move |state: &mut CoreState| state.agents.resuming_mut().leave(waiter);
        match store.live(enters).await {
            true => begun,
            false => Err(HarnessError::Interrupted),
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::tests::new_id;

    use crate::agent::tests::*;
    use futures_util::FutureExt;

    /// A session reopened on a root its host connects, whose reads of the root its next
    /// work waits on until it is withdrawn: the root's instruction file is never read.
    async fn reopened() -> (ServedRoot, SessionHandle) {
        let served = served_root([answer("first"), answer("second")]).await;
        let session = bounded(served.harness.new_session(new_id())).await.unwrap();
        assert_eq!(bounded(session.prompt("go")).await.unwrap(), "first");
        let id = session.id();
        shutdown_session(session).await;
        let session = bounded(served.harness.resume_session(id)).await.unwrap();
        served.connector.hold_reads();
        (served, session)
    }

    fn prompting(session: &SessionHandle) -> tokio::task::JoinHandle<Result<String, HarnessError>> {
        let session = session.clone();
        tokio::spawn(async move { session.prompt("again").await })
    }

    /// An interrupt withdraws a prompt waiting on what the session reads from its root,
    /// and no request starts.
    #[tokio::test]
    async fn an_interrupt_withdraws_a_prompt_waiting_on_the_root() {
        let (served, session) = reopened().await;
        // The root gets the configuration request and both skills' reads even
        // while the workspace instruction file and the first skill are held.
        let second = served.directory.join(".agents/skills/other");
        std::fs::create_dir(&second).unwrap();
        std::fs::write(second.join("SKILL.md"), "Other instructions.").unwrap();
        served.connector.served();
        let prompted = prompting(&session);
        for _ in 0..3 {
            served.connector.read_held().await;
        }
        assert!(served.connector.served().iter().any(|op| op == "RootFile"));
        assert_eq!(session.interrupt().await, 1);
        let withdrawn = bounded(prompted).await.unwrap();
        assert!(
            matches!(withdrawn, Err(HarnessError::Interrupted)),
            "{withdrawn:?}"
        );
        assert_eq!(served.requests.lock().unwrap().len(), 1);
        shutdown_session(session).await;
    }

    /// A call that abandons joining the calls waiting on the root leaves them, so an
    /// interrupt finds none.
    #[tokio::test]
    async fn an_abandoned_resume_leaves_nothing_waiting() {
        let (_served, session) = reopened().await;
        assert!(session.resume_work().now_or_never().is_none());
        // The abandoned join has replied, and so left, once this replies.
        session.runtime.store.drain().await.unwrap();
        assert_eq!(session.interrupt().await, 0);
        shutdown_session(session).await;
    }

    /// Shutdown withdraws a prompt waiting on the root in a session a rename activated.
    #[tokio::test]
    async fn shutdown_withdraws_a_prompt_waiting_on_the_root() {
        let (served, session) = reopened().await;
        session.rename(Some("renamed".into())).await.unwrap();
        let prompted = prompting(&session);
        served.connector.read_held().await;
        bounded(session.shutdown()).await.unwrap();
        let withdrawn = bounded(prompted).await.unwrap();
        assert!(
            matches!(withdrawn, Err(HarnessError::Interrupted)),
            "{withdrawn:?}"
        );
        session.close().await.unwrap();
    }

    /// A session reopened on a root its host connects reaches that root as its work
    /// begins: viewing it and renaming it ask its connector for nothing.
    #[tokio::test]
    async fn a_reopened_session_reaches_its_root_as_its_work_begins() {
        let served = served_root([answer("first"), answer("second")]).await;
        let session = bounded(served.harness.new_session(new_id())).await.unwrap();
        assert_eq!(bounded(session.prompt("go")).await.unwrap(), "first");
        let id = session.id();
        shutdown_session(session).await;
        let connects = served.connector.connects();
        let session = bounded(served.harness.resume_session(id)).await.unwrap();
        bounded(session.rename(Some("renamed".into())))
            .await
            .unwrap();
        assert_eq!(
            session.phase(),
            skyhook_display::session::SessionPhase::Running
        );
        assert_eq!(served.connector.connects(), connects);
        assert_eq!(bounded(session.prompt("again")).await.unwrap(), "second");
        assert_eq!(served.connector.connects(), connects + 1);
        shutdown_session(session).await;
    }
}
