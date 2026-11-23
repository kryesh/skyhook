//! A machine's files as the harness reads them for itself, with the operations its tools
//! run there: the root's, and what the session host keeps on its own machine. These reads
//! are no tool's call: they create no job and ask nobody.

use std::ffi::OsString;

use crate::tool::ToolError;
use skyhook_worker::diagnostic::{Failure, Fault, Operation, Subject};
use skyhook_worker::local::Local;
use skyhook_worker::op::{self, Answer, IoKind, ResolvedPath, TargetPath};
use skyhook_worker::target::Target;

/// This machine working in `directory`, for what the session host keeps there: none when
/// there is no such directory.
pub(crate) async fn here(directory: &std::path::Path) -> Result<Option<Local>, ToolError> {
    match tokio::fs::canonicalize(directory).await {
        Ok(directory) => Ok(Some(Local::new(directory))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => {
            let subject = Subject::path(directory.to_string_lossy().as_ref());
            Err(ToolError::io(error).operation(Operation::Resolve, subject))
        }
    }
}

/// Whether the resolved `directory` of this machine lists an entry named exactly `name`,
/// whichever names its file system takes for that entry. No entry is inspected.
pub(crate) async fn lists(directory: &TargetPath, name: &str) -> Result<bool, ToolError> {
    let (path, name) = (directory.native().to_owned(), OsString::from(name));
    let listed = skyhook_base::blocking(move || {
        for entry in std::fs::read_dir(path)? {
            if entry?.file_name() == name {
                return Ok(true);
            }
        }
        Ok(false)
    });
    listed.await.map_err(|error| {
        ToolError::io(error).operation(Operation::ReadDirectory, Subject::path(directory))
    })
}

/// A path asked of a machine: as the request spelled it, made absolute, and what its
/// machine resolved it to as its kind is used, or why it resolved to nothing: an
/// existing entry, the entry a removal names, or the file a write makes.
#[derive(Clone, Debug)]
pub struct Sought {
    pub spelled: TargetPath,
    pub found: Result<ResolvedPath, Failure>,
}

pub(crate) fn absent(failure: &Failure) -> bool {
    matches!(&failure.fault, Fault::Os(error) if error.kind == IoKind::NotFound)
}

/// Each of `paths` as `target` resolves it in `directory`, as an entry that exists.
pub(crate) async fn resolve<T: Target>(
    target: &T,
    directory: &TargetPath,
    paths: impl IntoIterator<Item = impl Into<TargetPath>>,
) -> Result<Vec<Sought>, T::Unreachable> {
    let paths = (paths.into_iter())
        .map(|path| (path.into(), op::PathKind::Existing))
        .collect();
    resolve_as(target, directory, paths).await
}

/// Each of `paths` as `target` resolves it in `directory`, as its kind is used.
pub(crate) async fn resolve_as<T: Target>(
    target: &T,
    directory: &TargetPath,
    paths: Vec<(TargetPath, op::PathKind)>,
) -> Result<Vec<Sought>, T::Unreachable> {
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    let workspace = directory.clone();
    let Ok(resolved) = target.call(op::Resolve { workspace, paths }).await?;
    Ok(resolved.into_iter().map(sought).collect())
}

/// What `target` answers resolving each of `paths` in `workspace`, as its kind is used.
pub(crate) async fn resolved_each<T: Target, const N: usize>(
    target: &T,
    workspace: TargetPath,
    paths: [(TargetPath, op::PathKind); N],
) -> Result<[op::Resolved; N], T::Unreachable> {
    let paths = paths.into();
    let Ok(resolved) = target.call(op::Resolve { workspace, paths }).await?;
    // A remote target's reply holding another count is refused as it is decoded.
    Ok((resolved.try_into())
        .unwrap_or_else(|_| unreachable!("a target answers each path it resolves")))
}

/// Each of `paths` as `target` resolves it in `directory`, as its kind is used.
pub(crate) async fn resolve_each<T: Target, const N: usize>(
    target: &T,
    directory: &TargetPath,
    paths: [(TargetPath, op::PathKind); N],
) -> Result<[Sought; N], T::Unreachable> {
    Ok(resolved_each(target, directory.clone(), paths)
        .await?
        .map(sought))
}

fn sought(resolved: op::Resolved) -> Sought {
    Sought {
        found: match resolved.resolution {
            Ok(op::Resolution::Resolved(path)) => Ok(path),
            Ok(op::Resolution::Unresolved(_, failure)) | Err(failure) => Err(failure),
            // Only a job's workspace resolves as one to create.
            Ok(op::Resolution::MissingWorkspace(path)) => Err(Failure::at(
                Operation::Resolve,
                Subject::Path(path.path),
                std::io::Error::from(std::io::ErrorKind::NotFound),
            )),
        },
        spelled: resolved.spelled,
    }
}

/// `path` as `target` resolves it in `directory`, as an entry that exists.
pub(crate) async fn find<T: Target>(
    target: &T,
    directory: &TargetPath,
    path: impl Into<TargetPath>,
) -> Answer<ResolvedPath, Failure, T::Unreachable> {
    let path = (path.into(), op::PathKind::Existing);
    let [found] = resolve_each(target, directory, [path]).await?;
    Ok(found.found)
}

/// The entries of the resolved `directory`, each classified by its own metadata.
pub async fn list<T: Target>(
    target: &T,
    directory: &TargetPath,
) -> Answer<Vec<op::Entry>, Failure, T::Unreachable> {
    let read = op::Read {
        path: directory.clone(),
        workspace: directory.clone(),
        mode: op::ReadMode::Entry { counts: u64::MAX },
        from: op::ReadFrom::Start,
    };
    let mut running = target.run(read).await?;
    let mut entries = Vec::new();
    while let Some(event) = running.event().await {
        match event {
            op::ReadEvent::Entries(listed) => entries.extend(listed),
            // A file is there instead; dropping the read stops it.
            op::ReadEvent::Opened { .. } | op::ReadEvent::Bytes(_) => {
                let subject = Subject::path(directory);
                let fault = Fault::NotDirectory;
                return Ok(Err(Failure::at(Operation::ReadDirectory, subject, fault)));
            }
        }
    }
    Ok(running.end().await?.map(|_| entries))
}

/// The bytes of the resolved regular file `path`, when it holds at most `limit`: none
/// of a longer one is sent.
pub(crate) async fn read_regular<T: Target>(
    target: &T,
    path: &TargetPath,
    limit: u64,
) -> Answer<Vec<u8>, Failure, T::Unreachable> {
    let read = op::Read {
        path: path.clone(),
        workspace: path.clone(),
        mode: op::ReadMode::File,
        from: op::ReadFrom::Start,
    };
    let too_large = || {
        Failure::at(
            Operation::Read,
            Subject::path(path),
            Fault::TooLarge { limit },
        )
    };
    let mut running = target.run(read).await?;
    let mut bytes = Vec::new();
    while let Some(event) = running.event().await {
        match event {
            op::ReadEvent::Opened { length, .. } if length > limit => return Ok(Err(too_large())),
            op::ReadEvent::Bytes(chunk) => {
                bytes.extend(chunk);
                // The file grew as it was read.
                if bytes.len() as u64 > limit {
                    return Ok(Err(too_large()));
                }
            }
            op::ReadEvent::Opened { .. } | op::ReadEvent::Entries(_) => {}
        }
    }
    Ok(running.end().await?.map(|_| bytes))
}
