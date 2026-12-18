//! The binaries the server carries for each platform: shims for bootstrapping targets,
//! read when a connection first needs one, and daemon downloads, read at startup.

use std::{
    borrow::Cow,
    io::{self, Read as _},
    path::{Path, PathBuf},
};

use axum::body::Bytes;
use flate2::read::MultiGzDecoder;
use skyhook::remote::{EmbeddedShimCatalog, ShimArtifact};
use skyhook_base::{hex::Sha256, host::Platform};

#[derive(Debug, thiserror::Error)]
#[error("{}: {source}", path.display())]
pub struct Unlisted {
    path: PathBuf,
    source: io::Error,
}

/// Files named for their platform (no aliases). Where gzip is allowed, a plain
/// file takes precedence over a `.gz` so each platform has exactly one download.
fn listed(directory: &Path, gzip: bool) -> Result<Vec<(Platform, PathBuf)>, Unlisted> {
    let unread = |source| Unlisted {
        path: directory.to_owned(),
        source,
    };
    let mut listed = Vec::new();
    for entry in std::fs::read_dir(directory).map_err(unread)? {
        let entry = entry.map_err(unread)?;
        let name = entry.file_name();
        if name.as_encoded_bytes().starts_with(b".") {
            continue;
        }
        let path = entry.path();
        let named = name.to_str().and_then(|name| {
            let platform = if gzip {
                name.strip_suffix(".gz").unwrap_or(name)
            } else {
                name
            };
            Platform::parse(platform).filter(|parsed| parsed.to_string() == platform)
        });
        // Followed through a link, as the file is when it is read.
        match named {
            Some(platform) if path.is_file() => {
                if path.extension().is_none() || !path.with_extension("").is_file() {
                    listed.push((platform, path));
                }
            }
            _ => tracing::warn!(
                directory = %directory.display(), entry = %name.display(),
                "skipped what is not a file named for a platform"
            ),
        }
    }
    Ok(listed)
}

/// The shims in `directory`. It blocks.
pub(crate) fn shims(directory: PathBuf) -> Result<EmbeddedShimCatalog, Unlisted> {
    let artifacts = listed(&directory, false)?.into_iter().map(|(platform, _)| {
        let name = platform.to_string();
        (name.parse::<ShimArtifact>()).expect("a platform's own spelling names a shim")
    });
    let load = move |name: &str| std::fs::read(directory.join(name)).ok().map(Cow::Owned);
    Ok(EmbeddedShimCatalog::from_artifacts(artifacts, load))
}

/// Keep the bytes and their validator together: replacing or writing the file after
/// startup must not change what a download with this tag delivers.
pub(crate) struct Daemon {
    platform: Platform,
    pub(crate) etag: String,
    pub(crate) bytes: Bytes,
    pub(crate) gzip: bool,
}

fn unpack(bytes: &[u8]) -> io::Result<Bytes> {
    let mut plain = Vec::new();
    MultiGzDecoder::new(bytes).read_to_end(&mut plain)?;
    Ok(plain.into())
}

impl Daemon {
    fn read(platform: Platform, path: &Path) -> io::Result<Self> {
        let bytes = Bytes::from(std::fs::read(path)?);
        let gzip = path.extension().is_some();
        let digest = if gzip {
            Sha256::of(unpack(&bytes)?)
        } else {
            Sha256::of(&bytes)
        };
        Ok(Self {
            platform,
            etag: format!("\"sha256-{digest}\""),
            bytes,
            gzip,
        })
    }

    pub(crate) async fn plain(&self) -> io::Result<Bytes> {
        let bytes = self.bytes.clone();
        if self.gzip {
            skyhook_base::blocking(move || unpack(&bytes)).await
        } else {
            Ok(bytes)
        }
    }
}

#[derive(Default)]
pub(crate) struct Daemons(Vec<Daemon>);

impl Daemons {
    /// The daemons in `directory`. It blocks.
    pub(crate) fn listed(directory: PathBuf) -> Result<Self, Unlisted> {
        let mut daemons = Vec::new();
        for (platform, path) in listed(&directory, true)? {
            let daemon =
                Daemon::read(platform, &path).map_err(|source| Unlisted { path, source })?;
            daemons.push(daemon);
        }
        Ok(Self(daemons))
    }

    pub(crate) fn platforms(&self) -> impl Iterator<Item = Platform> {
        self.0.iter().map(|daemon| daemon.platform)
    }

    pub(crate) fn get(&self, platform: Platform) -> Option<&Daemon> {
        self.0.iter().find(|daemon| daemon.platform == platform)
    }
}

#[cfg(test)]
mod tests {
    /// What a directory holds for a platform is each of its files named `<os>-<arch>` as
    /// the platform spells itself, but for hidden ones.
    #[test]
    fn a_directorys_binaries_are_its_visible_files_named_for_a_platform() {
        let directory = tempfile::tempdir().unwrap();
        let names = [
            "linux-x86_64",
            "windows-x86_64",
            "linux-x86_64.gz",
            ".staged",
            "README",
            "linux-x86_64.old",
            "linux-amd64",
        ];
        for name in names {
            std::fs::write(directory.path().join(name), b"binary").unwrap();
        }
        std::fs::create_dir(directory.path().join("linux-aarch64")).unwrap();
        let daemons = super::Daemons::listed(directory.path().to_owned()).unwrap();
        let mut platforms: Vec<_> = daemons.platforms().map(|p| p.to_string()).collect();
        platforms.sort();
        assert_eq!(platforms, ["linux-x86_64", "windows-x86_64"]);
    }
}
