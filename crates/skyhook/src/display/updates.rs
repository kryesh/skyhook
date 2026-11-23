//! Observing a session: its live part, and the stream of what follows it.
use super::local;
use skyhook_display::identity::AgentId;
use skyhook_display::session::ObservationSnapshot;
use skyhook_display::{Missed, Streamed, Update, remote};

/// A session's live part and the stream of what follows it, with no gap between them.
pub struct Observation {
    pub snapshot: ObservationSnapshot,
    pub updates: Updates,
}

/// One viewer's stream of its session's updates. Where a response streams for the
/// agent the viewer watches, the stream reads it and yields what streamed into it since
/// the viewer was last sent it; for any other agent it reads nothing until that agent
/// is watched. However often the session tells of one response, the stream takes that in
/// once, so what a response's deltas cost a viewer stays bounded whatever it and the
/// session's other viewers read.
pub enum Updates {
    Local(local::Updates),
    Remote(remote::Updates),
}

impl Updates {
    /// The next update, once there is one. Cancelling it loses nothing.
    pub async fn recv(&mut self) -> Result<Update, Missed> {
        match self {
            Self::Local(updates) => updates.recv().await,
            Self::Remote(updates) => updates.recv().await,
        }
    }

    pub fn try_recv(&mut self) -> Result<Option<Update>, Missed> {
        match self {
            Self::Local(updates) => updates.try_recv(),
            Self::Remote(updates) => updates.try_recv(),
        }
    }

    /// Present `agent`'s responses, or none while no conversation is in view. Returns
    /// the responses of a newly watched agent that streamed while it was not, as far
    /// as this end can read them now, so the frame that first shows the agent is not
    /// behind; over a connection that is none, and they follow as updates.
    pub fn watch(&mut self, agent: Option<&AgentId>) -> Vec<Streamed> {
        match self {
            Self::Local(updates) => updates.watch(agent),
            Self::Remote(updates) => {
                updates.watch(agent);
                Vec::new()
            }
        }
    }
}
