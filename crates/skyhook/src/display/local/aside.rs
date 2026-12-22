//! What a host reads of a root for its front end outside any session.
use skyhook_base::failure::{Fault, IoKind};
use skyhook_base::path::TargetPath;
use skyhook_config::file::{self, FILE_BYTES, Problem, Unread};
use skyhook_display::identity::HostName;
use skyhook_display::{Place, Refusal};
use skyhook_worker::op::{FsError, Read, ReadEnd, ReadEvent, ReadMode};

use super::Sessions;
use crate::config::workspace::Got;
use crate::remote::{Initial, Lent, Sessionless};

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

/// The workspace reader for a new session only. A draft or a resume gets an
/// [`Aside`] instead: its stream always ends with the read.
#[non_exhaustive]
pub struct ForLaunch<'a> {
    pub product: &'a HostName,
    pub place: &'a Place,
}

impl ForLaunch<'_> {
    /// Read for an actual launch, on its own fresh stream. Return it with the host's
    /// evidence of its origin only when the workspace read succeeded. The host must
    /// readmit it before handing it to that same session.
    pub async fn workspace<T>(
        self,
        opening: impl Future<Output = Result<(Lent, T), Refusal>>,
    ) -> (Got, Option<(T, Initial)>) {
        let (lent, origin) = match opening.await {
            Ok(opened) => opened,
            Err(error) => return (unreached(error), None),
        };
        let (got, initial) = match Initial::read(lent, workspace).await {
            Ok(opened) => opened,
            Err(error) => return (unreached(error), None),
        };
        let ready = matches!(got, Got::Read(Ok(_))).then_some((origin, initial));
        (got, ready)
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
        mode: ReadMode::File(Default::default()),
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

    /// A launch cannot hold a revoked stream while the host configures a product,
    /// or pass on a stream that serves a different directory by the time it opens.
    #[tokio::test]
    async fn a_launch_releases_a_stream_taken_back_or_no_longer_serving_its_workspace() {
        use crate::remote::{Caller, Closing, Lender, RootConnector};
        let root = tempfile::tempdir().unwrap();
        let (_, connector, place) = machined(root.path());
        let product = skyhook().profile().host;
        let read = async || {
            let lender = Lender::default();
            let (signal, released) = tokio::sync::oneshot::channel::<()>();
            let opening = async {
                let mut lent = connector.connect(Caller::Viewer).await.unwrap();
                lent.closing = lender.closing();
                lent.transport.owner = Box::new((lent.transport.owner, signal));
                Ok((lent, ()))
            };
            let launch = ForLaunch {
                product: &product,
                place: &place,
            };
            let (_, ready) = bounded(launch.workspace(opening)).await;
            (lender, ready.unwrap().1, released)
        };
        let (lender, initial, released) = read().await;
        lender.take_back(Closing::Lost);
        bounded(released).await.unwrap_err();
        let path = TargetPath::new(crate::tests::text(root.path()));
        assert!(bounded(initial.serving(path)).await.is_none());

        let (_lender, initial, released) = read().await;
        let moved = tempfile::tempdir().unwrap();
        let path = TargetPath::new(crate::tests::text(moved.path()));
        assert!(bounded(initial.serving(path)).await.is_none());
        bounded(released).await.unwrap_err();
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
