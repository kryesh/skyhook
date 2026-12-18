//! What a host reads of a root for its front end outside any session.
use skyhook_base::failure::{Fault, IoKind};
use skyhook_base::files::ReadFrom;
use skyhook_base::path::TargetPath;
use skyhook_config::file::{self, FILE_BYTES, Problem, Unread};
use skyhook_display::Place;
use skyhook_display::identity::HostName;
use skyhook_worker::op::{FsError, Read, ReadEnd, ReadEvent, ReadMode};

use super::Sessions;
use crate::config::workspace::Got;
use crate::remote::Sessionless;

/// What a host may read of a root for its front end outside any session: on the front
/// end's one [sessionless](Sessions::sessionless) connection at a time, each read refused
/// as a launch there would be.
#[derive(Clone, Copy)]
pub struct Aside<'a>(pub(crate) &'a Sessions);

impl Aside<'_> {
    /// The configuration file of the workspace a new session of `product` in `place` would
    /// be rooted in, read there as every configuration file is; or why its root could not
    /// be reached for it.
    pub async fn workspace(self, product: &HostName, place: &Place) -> Got {
        match self.0.sessionless(product, place).await {
            Ok(Ok(connection)) => workspace(&connection).await,
            Ok(Err(unreachable)) => unreached(unreachable),
            Err(refusal) => unreached(refusal),
        }
    }
}

/// `read`, of the workspace's file of a session being reopened, given up past
/// [`SESSIONLESS`](super::SESSIONLESS): the session then runs in the mode it last ran in.
pub async fn reopening(read: impl Future<Output = Got>) -> Got {
    let timed_out = || unreached("the machine did not answer in time");
    let read = tokio::time::timeout(super::SESSIONLESS, read);
    read.await.unwrap_or_else(|_| timed_out())
}

/// The configuration file of the workspace `connection` serves, read whole there as a
/// regular file of at most [`FILE_BYTES`].
async fn workspace(connection: &Sessionless) -> Got {
    let workspace = connection.facts().authorization_root.clone();
    let path = file::workspace_file(workspace.native());
    let unread = |problem| Unread {
        path: path.clone(),
        problem,
    };
    let read = Read {
        path: TargetPath::new(path.to_string_lossy()),
        workspace,
        mode: ReadMode::File,
        from: ReadFrom::Start,
    };
    let mut running = match connection.run(read) {
        Ok(running) => running,
        Err(error) => return unreached(error),
    };
    let mut bytes = Vec::new();
    while let Some(event) = running.event().await {
        let length = match &event {
            ReadEvent::Opened { length, .. } => *length,
            ReadEvent::Bytes(chunk) => (bytes.len() + chunk.len()) as u64,
            ReadEvent::Entries(_) => 0,
        };
        // Dropping the read stops it there.
        if length > FILE_BYTES {
            let limit = FILE_BYTES;
            return Got::Read(Err(unread(Problem::Read(FsError::TooLarge { limit }))));
        }
        if let ReadEvent::Bytes(chunk) = event {
            bytes.extend(chunk);
        }
    }
    Got::Read(match running.end().await {
        Err(error) => return unreached(error),
        Ok(Ok(ReadEnd::File { .. })) => file::parse(&path, bytes).map(Some),
        Ok(Ok(_)) => Err(unread(Problem::Read(FsError::NotRegular))),
        Ok(Err(failure)) => match failed(failure.fault) {
            None => Ok(None),
            Some(error) => Err(unread(Problem::Read(error))),
        },
    })
}

/// That the root could not be reached for the file, for `why`.
fn unreached(why: impl std::fmt::Display) -> Got {
    Got::Unreached(file::unloaded([why]))
}

/// Why a read of a regular file failed, as the root's `fault` says: none where there is
/// no file.
fn failed(fault: Fault) -> Option<FsError> {
    Some(match fault {
        Fault::Os(error) if error.kind == IoKind::NotFound => return None,
        Fault::Os(error) => FsError::Os(error),
        Fault::TooLarge { limit } => FsError::TooLarge { limit },
        Fault::Live => FsError::Live(skyhook_worker::fs::LiveDatabase),
        // What else a root answers of a regular file's read is of no regular file.
        _ => FsError::NotRegular,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::display::local::tests::machined;
    use crate::launch::tests::skyhook;
    use crate::tests::bounded;
    use std::path::Path;

    /// What a workspace whose `.skyhook` holds what `place` puts there is read as.
    async fn got(place: impl FnOnce(&Path)) -> Got {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join(".skyhook")).unwrap();
        place(&root.path().join(".skyhook/config.yaml"));
        let (sessions, _, at) = machined(root.path());
        let product = skyhook().profile().host;
        bounded(Aside(&sessions).workspace(&product, &at)).await
    }

    /// Why `got` is refused.
    fn refused(got: Got) -> String {
        match got {
            Got::Read(Err(unread)) => unread.problem.to_string(),
            Got::Read(Ok(_)) => panic!("the file is read"),
            Got::Unreached(said) => panic!("the root is not reached: {said}"),
        }
    }

    /// The file is read through the root: none where there is none, and else what it
    /// holds, or that it is no regular file or larger than a configuration file is read.
    #[tokio::test]
    async fn a_workspaces_file_is_read_through_its_root() {
        assert!(matches!(got(|_| {}).await, Got::Read(Ok(None))));
        let written = |path: &Path| std::fs::write(path, "default_mode: look\n").unwrap();
        assert!(matches!(got(written).await, Got::Read(Ok(Some(_)))));
        let directory = |path: &Path| std::fs::create_dir(path).unwrap();
        let irregular = "could not read configuration: not a regular file";
        assert_eq!(refused(got(directory).await), irregular);
        let large = |path: &Path| {
            let file = std::fs::File::create(path).unwrap();
            file.set_len(FILE_BYTES + 1).unwrap();
        };
        let limit =
            format!("could not read configuration: file exceeds the {FILE_BYTES}-byte limit");
        assert_eq!(refused(got(large).await), limit);
    }
}
