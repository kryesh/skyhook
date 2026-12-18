//! Names in the shim cache, during upload and once installed.
use std::fmt;

use skyhook_base::hex::{Digest, Sha256};
use skyhook_base::host::Os;

const UPLOAD_PREFIX: &str = ".upload-";
type UploadId = Digest<8>;

/// The name a shim built for `os` installs as.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShimName {
    digest: Sha256,
    os: Os,
}

impl ShimName {
    /// The name of the shim built for `os` whose contents are `contents`.
    pub fn of(contents: &[u8], os: Os) -> Self {
        let digest = Sha256::of(contents);
        Self { digest, os }
    }

    /// The temporary name beside the installed shim. Windows needs the executable
    /// suffix to run the upload's self-check.
    pub fn upload(&self, random: [u8; 8]) -> String {
        let id = UploadId::from_bytes(random);
        format!("{UPLOAD_PREFIX}{id}{}", self.os.executable_suffix())
    }

    /// Whether `name` names an installed shim or an upload for `os`.
    pub fn is_cache_name(name: &str, os: Os) -> bool {
        let Some(stem) = name.strip_suffix(os.executable_suffix()) else {
            return false;
        };
        match stem.strip_prefix(UPLOAD_PREFIX) {
            Some(id) => UploadId::from_lowercase_hex(id).is_some(),
            None => Sha256::from_lowercase_hex(stem).is_some(),
        }
    }

    /// The SHA-256 of the shim's contents.
    pub const fn digest(&self) -> &Sha256 {
        &self.digest
    }
}

impl fmt::Display for ShimName {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}{}", self.digest, self.os.executable_suffix())
    }
}
