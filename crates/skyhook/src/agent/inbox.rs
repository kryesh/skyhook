//! An agent's wake window: how long what arrives for it from elsewhere coalesces
//! before it takes that, and the count of the input it was sent.

use std::collections::HashMap;
use std::time::Duration;

use crate::job::WaitFloor;
use crate::session::{Key, SessionStore, Wait};
use skyhook_base::job::JobId;
use skyhook_display::identity::AgentId;

/// One bounded coalescing window per agent for its wakes, the deliveries that
/// arrive from elsewhere, so a burst of them is taken as one batch. Its timer runs
/// outside the core. Input owes no window: what takes it takes what is pending.
#[derive(Default)]
pub(super) struct Window {
    /// Counts every wake; ahead of `released` while a window is open.
    pub(super) scheduled: u64,
    pub(super) released: u64,
    /// Counts the input sent to the agent.
    pub(super) inputs: u64,
    /// `inputs` as of the agent's latest request, so between-turn inbox commands
    /// do not repeatedly wake it before the driver can take them.
    pub(super) observed_inputs: u64,
    /// Each script's cursor offered to one wait, until it takes or drops the reply.
    pub(super) offered: HashMap<JobId, WaitFloor>,
}

impl Window {
    pub(super) fn schedule(&mut self) {
        self.scheduled += 1;
    }

    pub(super) fn input(&mut self) {
        self.inputs += 1;
    }

    fn release(&mut self) {
        self.released = self.scheduled;
    }

    pub(super) fn settled(&self) -> bool {
        self.released == self.scheduled
    }
}

/// A burst ends `quiet` after the latest wake, but a steady stream cannot
/// postpone a waiting agent past `cap` from the first wake.
#[derive(Clone)]
pub(super) struct Coalescing {
    quiet: Duration,
    cap: Duration,
}

impl Default for Coalescing {
    fn default() -> Self {
        Self {
            quiet: Duration::from_millis(100),
            cap: Duration::from_millis(500),
        }
    }
}

/// The newest revision `agent` scheduled once its window passes `since`, if
/// any; None once the agent is gone.
async fn scheduled(store: &SessionStore, agent: &AgentId, since: Option<u64>) -> Option<u64> {
    let (key, agent) = (Key::Agent(agent.clone()), agent.clone());
    let next = Wait::on([key], move |state| match state.agents.get(&agent) {
        None => Some(None),
        Some(facts) => {
            let window = &facts.window;
            let since = since.unwrap_or(window.released);
            (window.scheduled > since).then_some(Some(window.scheduled))
        }
    });
    store.until(next).await.ok().flatten()
}

/// Release each burst of `agent`'s wakes, until the agent is gone.
pub(super) async fn coalesce(store: SessionStore, agent: AgentId, window: Coalescing) {
    let more = |since| scheduled(&store, &agent, Some(since));
    while let Some(opened) = scheduled(&store, &agent, None).await {
        if !window.burst(more, opened).await {
            return;
        }
        release(&store, &agent).await;
    }
}

/// Release everything pending together, including wakes since the timer fired.
pub(super) async fn release(store: &SessionStore, agent: &AgentId) {
    let agent = agent.clone();
    store
        .live(move |state| {
            if let Some(facts) = state.agents.get_mut(&agent) {
                facts.window.release();
            }
        })
        .await;
}

impl Coalescing {
    /// Wait out the burst that opened at revision `seen`. False once `more`
    /// finds the agent gone.
    async fn burst<F>(&self, mut more: impl FnMut(u64) -> F, mut seen: u64) -> bool
    where
        F: Future<Output = Option<u64>>,
    {
        let cap = tokio::time::sleep(self.cap);
        tokio::pin!(cap);
        loop {
            tokio::select! {
                () = &mut cap => return true,
                next = tokio::time::timeout(self.quiet, more(seen)) => match next {
                    Ok(Some(next)) => seen = next,
                    Ok(None) => return false,
                    Err(_) => return true,
                },
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    impl Coalescing {
        pub(in crate::agent) const NONE: Self = Self {
            quiet: Duration::ZERO,
            cap: Duration::ZERO,
        };

        /// Keep deliveries pending until the test releases them. Pausing time
        /// around a whole session races the core thread and provider gates.
        pub(in crate::agent) const OPEN: Self = Self {
            quiet: Duration::MAX,
            cap: Duration::MAX,
        };
    }

    #[tokio::test(start_paused = true)]
    async fn a_burst_releases_after_quiet_or_at_the_cap() {
        let window = Coalescing::default();
        let gap = Duration::from_millis(80);
        for arrivals in 0..=7u32 {
            let more = |seen| async move {
                if seen == u64::from(arrivals) {
                    return std::future::pending().await;
                }
                tokio::time::sleep(gap).await;
                Some(seen + 1)
            };
            let start = tokio::time::Instant::now();
            assert!(crate::tests::bounded(window.burst(more, 0)).await);
            let expected = window.quiet + gap * arrivals;
            assert_eq!(start.elapsed(), expected.min(window.cap));
        }
    }
}
