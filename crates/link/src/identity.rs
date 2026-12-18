//! A peer's identity: an Ed25519 key pair it generates once and keeps. A server knows
//! a peer by its public key alone, so whoever holds the private key is that peer.

use std::{
    fmt, io,
    path::{Path, PathBuf},
};

use aws_lc_rs::signature::{ED25519, Ed25519KeyPair, KeyPair as _, UnparsedPublicKey};
use serde::{Deserialize, Serialize};
use skyhook_base::failure::IoKind;
use skyhook_base::hex::Digest;
#[cfg(unix)]
use skyhook_worker::secret::private_file_of;
use skyhook_worker::{
    fs::{CommitMode, PermissionPolicy, StagedFile},
    op::FsError,
    secret::{FileProblem, private_file},
};
use zeroize::Zeroizing;

#[derive(Clone)]
pub struct Identity(Ed25519KeyPair);

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("not an Ed25519 private key in PKCS#8")]
pub struct InvalidKey;

impl Identity {
    pub fn generate() -> Self {
        Self(Ed25519KeyPair::generate().expect("the system's random source is available"))
    }

    /// The key pair whose private key `document` holds, as [`Self::to_pkcs8`] wrote it.
    pub fn from_pkcs8(document: &[u8]) -> Result<Self, InvalidKey> {
        (Ed25519KeyPair::from_pkcs8(document).map(Self)).map_err(|_| InvalidKey)
    }

    /// The private key as an unencrypted PKCS#8 document, for the caller to keep where
    /// only its own user reads it.
    pub fn to_pkcs8(&self) -> Zeroizing<Vec<u8>> {
        let document = self.0.to_pkcs8v1().expect("an Ed25519 key serializes");
        Zeroizing::new(document.as_ref().to_vec())
    }

    pub fn public_key(&self) -> PublicKey {
        let key = self.0.public_key().as_ref().try_into();
        PublicKey(key.expect("an Ed25519 public key is 32 bytes"))
    }

    pub(crate) fn sign(&self, message: &[u8]) -> Signature {
        let signature = self.0.sign(message).as_ref().try_into();
        Signature(signature.expect("an Ed25519 signature is 64 bytes"))
    }

    /// The key pair kept in `file`, as [`Self::keep`] wrote it. A file that others than
    /// its user could read or replace is refused.
    pub async fn kept(file: &Path) -> Result<Self, KeyError> {
        Self::read(file, private_file(file).await)
    }

    /// [`Self::kept`], kept by the user `owner` for itself alone, as the user whose daemon
    /// names the file: one that user does not own is refused, whoever reads it.
    #[cfg(unix)]
    pub(crate) async fn kept_by(file: &Path, owner: u32) -> Result<Self, KeyError> {
        match private_file_of(file, owner).await {
            Err(FileProblem::NotOwned) => Err(KeyError::Foreign(file.to_owned())),
            read => Self::read(file, read),
        }
    }

    fn read(file: &Path, read: Result<Zeroizing<Vec<u8>>, FileProblem>) -> Result<Self, KeyError> {
        let path = file.to_owned();
        match read {
            Ok(document) => {
                Self::from_pkcs8(&document).map_err(|problem| KeyError::Invalid { path, problem })
            }
            Err(problem) => Err(KeyError::File { path, problem }),
        }
    }

    /// Keep this key pair in `file`, over a file already there only as `mode` says, in a
    /// directory made for its user alone where it is missing.
    pub async fn keep(&self, file: &Path, mode: CommitMode) -> Result<(), KeyError> {
        let (key, path) = (self.to_pkcs8(), file.to_owned());
        let written = skyhook_base::blocking(move || write(&path, &key, mode)).await;
        written.map_err(|error| KeyError::Write {
            path: file.to_owned(),
            error,
        })
    }
}

#[derive(Debug, thiserror::Error)]
pub enum KeyError {
    /// The file cannot be read, or others than its user could read or replace it.
    #[error("the key file {} cannot be used: {problem}", path.display())]
    File { path: PathBuf, problem: FileProblem },
    #[error("the key file {} holds no key: {problem}", path.display())]
    Invalid { path: PathBuf, problem: InvalidKey },
    #[error("the key file {} could not be written: {error}", path.display())]
    Write { path: PathBuf, error: io::Error },
    #[error(
        "the key file {} cannot be used: not owned by the user whose daemon names it",
        .0.display()
    )]
    Foreign(PathBuf),
}

impl KeyError {
    pub fn missing(&self) -> bool {
        matches!(
            self,
            Self::File { problem: FileProblem::File(FsError::Os(error)), .. }
                if error.kind == IoKind::NotFound
        )
    }
}

fn write(file: &Path, key: &[u8], mode: CommitMode) -> io::Result<()> {
    if let Some(directory) = file.parent() {
        skyhook_worker::fs::private_directory(directory)?;
    }
    let mut staged = StagedFile::create(file, PermissionPolicy::Private)?;
    staged.write(key)?;
    Ok(staged.commit(mode)?)
}

/// Only the public key is shown.
impl fmt::Debug for Identity {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "Identity({})", self.public_key())
    }
}

/// A peer's public key: all a server keeps of a peer's identity. Written as lowercase
/// hexadecimal.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Deserialize, Serialize)]
#[serde(transparent)]
pub struct PublicKey(#[serde(with = "serde_bytes")] pub(crate) [u8; 32]);

impl PublicKey {
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    pub(crate) fn signed(&self, message: &[u8], signature: &Signature) -> bool {
        let key = UnparsedPublicKey::new(&ED25519, self.0);
        key.verify(message, &signature.0).is_ok()
    }
}

impl fmt::Display for PublicKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        Digest::from_bytes(self.0).fmt(formatter)
    }
}

impl fmt::Debug for PublicKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, formatter)
    }
}

#[derive(Deserialize, Serialize)]
#[serde(transparent)]
pub(crate) struct Signature(#[serde(with = "serde_bytes")] pub(crate) [u8; 64]);

/// `N` bytes nobody can guess.
pub(crate) fn random<const N: usize>() -> [u8; N] {
    let mut bytes = [0; N];
    aws_lc_rs::rand::fill(&mut bytes).expect("the system's random source is available");
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A stored private key is the same identity again: it signs what the first key's
    /// public key verifies, and no other key's signature or message passes.
    #[test]
    fn a_stored_key_is_the_same_identity() {
        let identity = Identity::generate();
        let stored = identity.to_pkcs8();
        let restored = Identity::from_pkcs8(&stored).unwrap();
        assert_eq!(restored.public_key(), identity.public_key());
        let signature = restored.sign(b"message");
        assert!(identity.public_key().signed(b"message", &signature));
        assert!(!identity.public_key().signed(b"another", &signature));
        let other = Identity::generate().sign(b"message");
        assert!(!identity.public_key().signed(b"message", &other));
        assert_eq!(Identity::from_pkcs8(&stored[1..]).unwrap_err(), InvalidKey);
    }

    /// A kept key is written where only its user reads it, in a directory made as
    /// private, and read back as the same identity; it is written over only when it is
    /// replaced; named by another user's daemon, it is refused as not that user's, and so
    /// is a file that other users can read, and a directory they can enter.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_key_is_kept_private_and_a_shared_one_is_refused() {
        use std::os::unix::fs::PermissionsExt as _;

        let home = tempfile::tempdir().unwrap();
        let state = home.path().join("state");
        let file = state.join("peer.key");
        assert!(Identity::kept(&file).await.unwrap_err().missing());
        let identity = Identity::generate();
        identity.keep(&file, CommitMode::NoClobber).await.unwrap();
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!((mode(&state), mode(&file)), (0o700, 0o600));
        let kept = Identity::kept(&file).await.unwrap();
        assert_eq!(kept.public_key(), identity.public_key());
        let over = Identity::generate()
            .keep(&file, CommitMode::NoClobber)
            .await;
        assert!(matches!(over, Err(KeyError::Write { .. })), "{over:?}");
        let replacing = Identity::generate();
        replacing.keep(&file, CommitMode::Replace).await.unwrap();
        let kept = Identity::kept(&file).await.unwrap();
        assert_eq!(kept.public_key(), replacing.public_key());
        assert_eq!(mode(&file), 0o600);
        // Named by another user's daemon, it is not that user's.
        // SAFETY: geteuid has no preconditions and does not mutate process state.
        let another = unsafe { libc::geteuid() } + 1;
        let foreign = Identity::kept_by(&file, another).await;
        assert!(matches!(foreign, Err(KeyError::Foreign(_))), "{foreign:?}");

        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o640)).unwrap();
        let shared = Identity::kept(&file).await;
        let refused = |problem: &FileProblem| *problem == FileProblem::Shared;
        assert!(
            matches!(&shared, Err(KeyError::File { problem, .. }) if refused(problem)),
            "{shared:?}"
        );

        std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o777)).unwrap();
        let entered = state.join("other.key");
        let entered = identity.keep(&entered, CommitMode::NoClobber).await;
        assert!(
            matches!(entered, Err(KeyError::Write { .. })),
            "{entered:?}"
        );
    }
}
