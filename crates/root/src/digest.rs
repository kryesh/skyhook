use std::{io::Read as _, path::Path};

use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use skyhook_worker::{
    diagnostic::{Failure, Operation as Step, Subject},
    fs::open_regular_blocking,
    op::{CHUNK_BYTES, Events, FsError, Never, Operation, TargetPath},
};

use crate::Root;

/// Take the SHA-256 of each of `files`, resolved regular files, where this machine
/// holds them: only their digests leave it.
#[derive(Debug, Deserialize, Serialize)]
pub struct Digest {
    pub files: Vec<TargetPath>,
}

impl Operation for Digest {
    type On = Root;
    type Event = Never;
    /// Each file's digest, in the order the files were named.
    type End = Vec<[u8; 32]>;
    /// The first file that could not be read, and why.
    type Error = Failure;

    fn answers(&self) -> impl Fn(&Vec<[u8; 32]>) -> bool + Send + 'static {
        let asked = self.files.len();
        move |digests| digests.len() == asked
    }

    async fn perform(self, _: &Root, events: Events<Never>) -> Result<Vec<[u8; 32]>, Failure> {
        skyhook_base::blocking(move || digests(&self.files, || events.is_closed())).await
    }
}

/// The digest of each of `files` in turn, the batch failing at the first that cannot
/// be read or is read when `stopped`, after which none is opened.
fn digests(files: &[TargetPath], stopped: impl Fn() -> bool) -> Result<Vec<[u8; 32]>, Failure> {
    let digest = |file: &TargetPath| {
        digest(file.native(), &stopped)
            .map_err(|error| Failure::at(Step::Read, Subject::path(file), error))
    };
    files.iter().map(digest).collect()
}

/// A broken pipe once `stopped`, as a read nobody waits for is.
fn digest(path: &Path, stopped: impl Fn() -> bool) -> Result<[u8; 32], FsError> {
    let mut file = open_regular_blocking(path, u64::MAX)?;
    let (mut hasher, mut chunk) = (Sha256::new(), vec![0; CHUNK_BYTES]);
    loop {
        if stopped() {
            return Err(std::io::Error::from(std::io::ErrorKind::BrokenPipe).into());
        }
        match file.read(&mut chunk)? {
            0 => return Ok(hasher.finalize().into()),
            read => hasher.update(&chunk[..read]),
        }
    }
}

#[cfg(test)]
mod tests {
    use skyhook_worker::{diagnostic::Fault, op::IoKind};

    use super::*;
    use crate::tests::{bounded, root};

    /// A batch is answered only by one digest for each file asked, neither fewer nor
    /// more.
    #[test]
    fn a_digest_is_answered_by_one_digest_for_each_file() {
        let files = vec![TargetPath::new("/a"), TargetPath::new("/b")];
        let answers = Digest { files }.answers();
        let counts = [1, 2, 3].map(|count| answers(&vec![[7; 32]; count]));
        assert_eq!(counts, [false, true, false]);
    }

    /// Files are hashed where they are, and the first that cannot be read is named
    /// with why.
    #[tokio::test]
    async fn files_are_hashed_in_place_and_one_that_cannot_be_read_is_named() {
        let (root, directory) = root();
        let path = |name: &str| TargetPath::new(directory.path().join(name).to_str().unwrap());
        let large = vec![7; 3 * CHUNK_BYTES + 1];
        std::fs::write(path("large").native(), &large).unwrap();
        std::fs::write(path("small").native(), "small").unwrap();
        let digest = async |files: &[&str]| {
            let files = files.iter().map(|name| path(name)).collect();
            let Ok(answer) = bounded(root.run(Digest { files }).end()).await;
            answer
        };
        let of = |bytes: &[u8]| -> [u8; 32] { Sha256::digest(bytes).into() };
        assert_eq!(
            digest(&["large", "small"]).await,
            Ok(vec![of(&large), of(b"small")])
        );
        let Err(missing) = digest(&["small", "gone", "large"]).await else {
            panic!("a file that is not there has no digest");
        };
        assert_eq!(
            missing.operation,
            Some((Step::Read, Subject::Path(path("gone"))))
        );
        assert!(matches!(missing.fault, Fault::Os(error) if error.kind == IoKind::NotFound));
    }

    /// A batch stopped while one file is read fails there, as stopped, and opens none
    /// after it: the next, which is not there, is not the failure.
    #[test]
    fn a_stopped_batch_fails_where_it_stopped() {
        let directory = tempfile::tempdir().unwrap();
        let path = |name: &str| TargetPath::new(directory.path().join(name).to_str().unwrap());
        std::fs::write(path("first").native(), "first").unwrap();
        let begun = std::cell::Cell::new(false);
        let stopped = digests(&[path("first"), path("gone")], || begun.replace(true));
        let stopped = stopped.unwrap_err();
        assert_eq!(
            stopped.operation,
            Some((Step::Read, Subject::Path(path("first"))))
        );
        assert!(matches!(stopped.fault, Fault::Os(error) if error.kind == IoKind::BrokenPipe));
    }
}
