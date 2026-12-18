use serde::{Deserialize, Serialize};
use skyhook_worker::op::{Events, Never, Operation};

use crate::Root;

/// What this machine keeps of its own configuration file as a root, as it decoded the file
/// when it started: nothing where it was given none, or the file does not exist.
#[derive(Debug, Deserialize, Serialize)]
pub struct RootFile;

impl Operation for RootFile {
    type On = Root;
    type Event = Never;
    type End = skyhook_config::file::RootFile;
    type Error = Never;

    async fn perform(self, root: &Root, _: Events<Never>) -> Result<Self::End, Never> {
        Ok(root.0.file.clone())
    }
}
