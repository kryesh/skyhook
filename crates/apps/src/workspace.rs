//! The workspace an application runs in: where it keeps the workspace's own files, and
//! what it supplies the sessions it opens there.
use skyhook::agent::{HarnessError, HostInstructions, Root};
use skyhook::launch::{Hosting, LaunchError};
use skyhook::remote::EmbeddedShimCatalog;
use skyhook::tool::builtins::HostSkills;
use skyhook_config::paths::user_config_directories;
use std::path::{Path, PathBuf};

/// The directory `workspace` names, canonical, as the applications run in it. Its name
/// must be text: the server records a workspace, and a root reports one, as text, so a
/// name that is not would stand for another directory.
pub(crate) async fn resolve(workspace: &Path) -> Result<PathBuf, WorkspaceError> {
    let unusable = |path: &Path, problem| WorkspaceError {
        path: path.to_owned(),
        problem,
    };
    let resolved = tokio::fs::canonicalize(workspace).await;
    let resolved = resolved.map_err(|error| unusable(workspace, Unusable::Unresolved(error)))?;
    match resolved.to_str() {
        Some(_) => Ok(resolved),
        None => Err(unusable(&resolved, Unusable::NotText)),
    }
}

/// Why the applications cannot run in the directory named as their workspace.
#[derive(Debug, thiserror::Error)]
#[error("workspace {}: {problem}", path.display())]
pub struct WorkspaceError {
    path: PathBuf,
    pub(crate) problem: Unusable,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum Unusable {
    #[error(transparent)]
    Unresolved(std::io::Error),
    #[error("its name must be valid UTF-8")]
    NotText,
}

/// Skyhook's directory inside a workspace.
pub(crate) fn directory(workspace: &Path) -> PathBuf {
    workspace.join(skyhook_config::paths::WORKSPACE_DIRECTORY)
}

/// A workspace's session history.
pub fn sessions(workspace: &Path) -> PathBuf {
    directory(workspace).join("sessions")
}

/// What the applications supply the sessions of the resolved `workspace`: the user's
/// skills, instruction file and spill directory, and `catalog`'s shims.
pub(crate) async fn hosting(
    workspace: PathBuf,
    catalog: EmbeddedShimCatalog,
) -> Result<Hosting, LaunchError> {
    let instructions = HostInstructions::load(&user_config_directories()).await;
    Ok(Hosting {
        skills: HostSkills::user().await,
        instructions: instructions.map_err(HarnessError::from)?,
        root: Root::Local(workspace),
        catalog,
        spill: skyhook_worker::fs::spill::root(),
        machines: None,
    })
}

#[cfg(test)]
mod tests {
    use std::os::unix::ffi::OsStrExt as _;

    use super::*;

    /// A workspace whose name is not text is refused, though a directory named as its
    /// name would read with its bytes replaced stands beside it; that one resolves.
    #[tokio::test]
    async fn a_workspace_whose_name_is_not_text_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(root.path()).unwrap();
        let chosen = base.join(std::ffi::OsStr::from_bytes(b"a\xff"));
        let sibling = base.join("a\u{FFFD}");
        std::fs::create_dir(&chosen).unwrap();
        std::fs::create_dir(&sibling).unwrap();
        let refused = resolve(&chosen).await.unwrap_err();
        assert!(matches!(refused.problem, Unusable::NotText), "{refused}");
        assert_eq!(resolve(&sibling).await.unwrap(), sibling);
    }
}
