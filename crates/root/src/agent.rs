use serde::{Deserialize, Serialize};
use skyhook_worker::{
    local::Local,
    op::{Events, Never, Operation},
    origin::{ProcessEnvironment, error::TransportError},
};

use crate::Root;

/// The environment naming the SSH agent this machine offers a process it runs: none
/// where it inherited an agent, which its processes inherit too, otherwise its private
/// agent's, started if need be, and none where `ssh-agent` is not there to run. The
/// connections this machine starts as an origin use the same agent, so a key a process
/// loads there reaches them.
#[derive(Debug, Deserialize, Serialize)]
pub struct Agent;

impl Operation for Agent {
    type On = Root;
    type Event = Never;
    type End = ProcessEnvironment;
    type Error = TransportError;

    async fn perform(
        self,
        root: &Root,
        _: Events<Never>,
    ) -> Result<ProcessEnvironment, TransportError> {
        let local: &Local = root.as_ref();
        local.authentication().agent_environment().await
    }
}
