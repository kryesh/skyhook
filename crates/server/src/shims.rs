//! The shims the targets of the server's sessions are bootstrapped with: the files of
//! the directory a deployment names, each named `<os>-<arch>` and read when a
//! connection first needs it.

use std::{borrow::Cow, io, path::PathBuf};

use skyhook::remote::{EmbeddedShimCatalog, ShimArtifact};

#[derive(Debug, thiserror::Error)]
#[error("{}: {source}", path.display())]
pub struct ShimsError {
    path: PathBuf,
    source: io::Error,
}

/// The shims in `directory`. Hidden files are passed over, and any other file not
/// named `<os>-<arch>` is skipped with a warning. It blocks.
pub(crate) fn catalog(directory: PathBuf) -> Result<EmbeddedShimCatalog, ShimsError> {
    let unread = |source| ShimsError {
        path: directory.clone(),
        source,
    };
    let mut artifacts = Vec::new();
    for entry in std::fs::read_dir(&directory).map_err(unread)? {
        let name = entry.map_err(unread)?.file_name();
        if name.as_encoded_bytes().starts_with(b".") {
            continue;
        }
        match name.to_str().map(str::parse::<ShimArtifact>) {
            Some(Ok(artifact)) => artifacts.push(artifact),
            Some(Err(_)) | None => tracing::warn!(
                directory = %directory.display(), entry = %name.display(),
                "skipped a file of the shims directory not named <os>-<arch>"
            ),
        }
    }
    let load = move |name: &str| std::fs::read(directory.join(name)).ok().map(Cow::Owned);
    Ok(EmbeddedShimCatalog::from_artifacts(artifacts, load))
}

#[cfg(test)]
mod tests {
    /// The shims of a directory are its files named `<os>-<arch>`, but for hidden ones.
    #[test]
    fn a_directorys_shims_are_its_visible_files_named_for_a_platform() {
        let shims = tempfile::tempdir().unwrap();
        let names = [
            "linux-x86_64",
            "windows-x86_64",
            ".staged",
            "README",
            "linux-x86_64.old",
        ];
        for name in names {
            std::fs::write(shims.path().join(name), b"shim").unwrap();
        }
        let catalog = super::catalog(shims.path().to_owned()).unwrap();
        let platforms = catalog.platforms().map(|platform| platform.to_string());
        let mut platforms: Vec<_> = platforms.collect();
        platforms.sort();
        assert_eq!(platforms, ["linux-x86_64", "windows-x86_64"]);
    }
}
