//! A root's paths as its worker resolves them: one that is not absolute, in the workspace,
//! the directory its worker serves.

use skyhook_base::failure::Failure;
use skyhook_base::path::{Resolved, ResolvedPath, TargetPath};
use skyhook_worker::{
    local::Local,
    op::{PathKind, Resolve},
    target::Target as _,
};

/// Each of `paths` as `local` resolves it in its workspace, as its kind is used.
pub(crate) async fn resolve(local: &Local, paths: Vec<(TargetPath, PathKind)>) -> Vec<Resolved> {
    let workspace = TargetPath::new(local.authorization_root().to_string_lossy());
    let Ok(Ok(resolved)) = local.call(Resolve { workspace, paths }).await;
    resolved
}

/// The entry `path` names, as `local` resolves it in its workspace, or why it names none.
pub(crate) async fn existing(local: &Local, path: TargetPath) -> Result<ResolvedPath, Failure> {
    let resolved = resolve(local, vec![(path, PathKind::Existing)]).await;
    let [resolved]: [_; 1] = resolved
        .try_into()
        .expect("a path is resolved for each asked");
    resolved.found()
}
