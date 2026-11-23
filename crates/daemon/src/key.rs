//! The daemon's key pair, by which its server knows the machine: generated when the
//! daemon first starts, and kept in its state directory for its user alone.

use std::path::{Path, PathBuf};

use skyhook_link::{Identity, KeyError};
use skyhook_worker::fs::CommitMode;

pub(crate) fn path(state: &Path) -> PathBuf {
    state.join("daemon.key")
}

/// The key pair kept in `state`: the one a daemon wrote there before, or else a new
/// one, written there now.
pub(crate) async fn identity(state: &Path) -> Result<Identity, KeyError> {
    let path = path(state);
    match Identity::kept(&path).await {
        Err(error) if error.missing() => {}
        kept => return kept,
    }
    Identity::generate()
        .keep(&path, CommitMode::NoClobber)
        .await?;
    // Read as a kept key is: on Windows the file is only as private as its directory
    // makes it, so one written where others can read it is refused from the start, and
    // removed, so that a key others could read is never enrolled.
    let kept = Identity::kept(&path).await;
    if kept.is_err() {
        let _ = std::fs::remove_file(&path);
    }
    kept
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A daemon's first start writes its key in its state directory, and later starts
    /// are the same machine by it.
    #[tokio::test]
    async fn a_daemon_keeps_its_first_key() {
        let home = tempfile::tempdir().unwrap();
        let state = home.path().join("state");
        let first = identity(&state).await.unwrap();
        assert!(path(&state).is_file());
        let kept = identity(&state).await.unwrap();
        assert_eq!(kept.public_key(), first.public_key());
    }
}
