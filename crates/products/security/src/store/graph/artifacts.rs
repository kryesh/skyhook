//! A test's artifacts as its record names them: files below the run's artifacts
//! directory, each by a portable relative path.

use schemars::JsonSchema;
use serde::Deserialize;
use skyhook_base::string_newtype;

use crate::store::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("artifact references are portable relative paths below the run's artifacts directory")]
pub(crate) struct InvalidArtifactReference;

string_newtype! {
    /// A file relative to `<run-directory>/artifacts/`, never a workspace/absolute path; `.` and
    /// `..` components are rejected
    #[derive(PartialOrd, Ord)]
    pub(crate) struct ArtifactReference(InvalidArtifactReference) = |reference| {
        let valid_component = |part: &str| {
            !part.is_empty()
                && !matches!(part, "." | "..")
                && part.len() <= 240
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
        };
        if reference.len() > 1024 || !reference.split('/').all(valid_component) {
            Err(InvalidArtifactReference)
        } else {
            Ok(())
        }
    }, schema = schemars::json_schema!({
        "type": "string",
        "pattern": "^[A-Za-z0-9._-]{1,240}(/[A-Za-z0-9._-]{1,240})*$",
        "maxLength": 1024
    });
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct TestArtifact {
    /// Must be a regular file
    pub(crate) reference: ArtifactReference,
    pub(crate) role: ArtifactRole,
}

/// Maximum number of run-owned artifact references accepted by one test.
pub(crate) const MAX_ARTIFACTS: usize = 64;

#[cfg(test)]
mod tests {
    use super::*;

    /// A reference stepping out of the artifacts directory never parses.
    #[test]
    fn references_name_only_paths_below_the_artifacts_directory() {
        assert!("dir/kept.txt".parse::<ArtifactReference>().is_ok());
        assert!("dir/../../escape".parse::<ArtifactReference>().is_err());
        assert!("/etc/passwd".parse::<ArtifactReference>().is_err());
    }
}
