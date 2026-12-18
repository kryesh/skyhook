//! Stage a complete tree beside its destination on the session's root.

use std::{fs, io};

use serde::{Deserialize, Serialize};
use skyhook_base::{
    failure::{Effects, Failure, Fault, Operation as Step, Subject},
    path::TargetPath,
};
use skyhook_worker::{
    fs::reserve_tree,
    op::{Events, Never, Operation},
};

use crate::Root;

/// Create a fresh staging directory on the destination's filesystem.
#[derive(Debug, Deserialize, Serialize)]
pub struct Stage {
    pub path: TargetPath,
}

impl Operation for Stage {
    type On = Root;
    type Event = Never;
    type End = TargetPath;
    type Error = Failure;

    async fn perform(self, _: &Root, _: Events<Never>) -> Result<TargetPath, Failure> {
        skyhook_base::blocking(move || {
            let parent = self.path.native().parent().ok_or(Fault::EmptyPath)?;
            let create =
                |error| Failure::at(Step::Create, Subject::StagingFile(self.path.clone()), error);
            fs::create_dir_all(parent).map_err(create)?;
            let stage = tempfile::Builder::new()
                .prefix(".skyhook-stage-")
                .tempdir_in(parent)
                .map_err(create)?;
            let path = TargetPath::new(stage.path().to_str().ok_or(Fault::NotUnicode)?);
            let _ = stage.keep();
            Ok(path)
        })
        .await
    }
}

/// Remove the previous directory, if any, then install the prepared sibling.
#[derive(Debug, Deserialize, Serialize)]
pub struct Publish {
    pub path: TargetPath,
    pub staged: TargetPath,
}

impl Operation for Publish {
    type On = Root;
    type Event = Never;
    type End = ();
    type Error = Failure;

    async fn perform(self, _: &Root, _: Events<Never>) -> Result<(), Failure> {
        skyhook_base::blocking(move || {
            let staged = &self.staged;
            directory(staged).map_err(|error| Failure::unchanged(Step::Inspect, staged, error))?;
            let _reservation = reserve_tree(staged.native())
                .map_err(|error| Failure::unchanged(Step::Rename, staged, error))?;
            let result = self.install();
            // Only the root knows whether the move ran if the reply is lost.
            if result.is_err() {
                let _ = fs::remove_dir_all(staged.native());
            }
            result
        })
        .await
    }
}

/// Neither end of the move may be a link to a directory.
fn directory(path: &TargetPath) -> io::Result<()> {
    if !fs::symlink_metadata(path.native())?.is_dir() {
        return Err(io::ErrorKind::NotADirectory.into());
    }
    Ok(())
}

impl Publish {
    fn install(&self) -> Result<(), Failure> {
        let Self { path, staged } = self;
        let previous = match directory(path) {
            Ok(()) => Some(
                reserve_tree(path.native())
                    .map_err(|error| Failure::unchanged(Step::Remove, path, error))?,
            ),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(Failure::unchanged(Step::Inspect, path, error)),
        };
        let effects = if previous.is_some() {
            fs::remove_dir_all(path.native()).map_err(|error| {
                Failure::at(Step::Remove, Subject::path(path), error)
                    .effects(Effects::PartialChange)
            })?;
            Effects::PartialChange
        } else {
            Effects::Unchanged
        };
        fs::rename(staged.native(), path.native())
            .map_err(|error| Failure::at(Step::Rename, Subject::path(path), error).effects(effects))
    }
}
