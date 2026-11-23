use serde::{Deserialize, Serialize};
use skyhook_config::target::FileTargets;
use skyhook_worker::op::{Events, Never, Operation};

use crate::Root;

/// The targets of the configuration file this machine was given as a root, as it
/// decoded them when it started: none where it was given none, or the file does not
/// exist.
#[derive(Debug, Deserialize, Serialize)]
pub struct Targets;

impl Operation for Targets {
    type On = Root;
    type Event = Never;
    type End = FileTargets;
    type Error = Never;

    async fn perform(self, root: &Root, _: Events<Never>) -> Result<FileTargets, Never> {
        Ok(root.0.targets.clone())
    }
}
