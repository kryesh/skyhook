//! A session's root as its host's own code reaches it: its files alone, through the
//! operations the built-in tools run there. These are no tool's call: they create no
//! job and ask nobody, so a host's tool runs them on its caller's authority.

use skyhook_root::Digest;
use skyhook_worker::{
    diagnostic::Failure,
    op::{self, Answer, Content, Input, PathKind, RemoveKind, TargetPath, Written},
    target::Target as _,
};

use super::ToolError;
use crate::{
    job::CancellationToken,
    target::{RootMachine, files},
};

pub use crate::target::files::Sought;

/// The files of a session's root, in the session's own process or where its host's
/// connector reaches it. Each operation reaches the root anew, so one whose connection
/// failed runs over the next, and only dropping it stops its wait for a connection.
#[derive(Clone)]
pub struct RootFiles(std::sync::Arc<RootMachine>);

impl RootFiles {
    pub(crate) fn new(root: std::sync::Arc<RootMachine>) -> Self {
        Self(root)
    }

    /// Each of `paths` as the root resolves it in the session's workspace there, as
    /// its kind is used. The other operations take the paths this resolves.
    pub async fn resolve(
        &self,
        paths: Vec<(TargetPath, PathKind)>,
    ) -> Result<Vec<Sought>, ToolError> {
        let machine = self.0.machine();
        let workspace = machine.facts(&CancellationToken::new()).await?;
        let workspace = workspace.authorization_root;
        Ok(files::resolve_as(&machine, &workspace, paths).await?)
    }

    /// [`resolve`](Self::resolve), of as many paths as are known in advance.
    pub async fn resolve_each<const N: usize>(
        &self,
        paths: [(TargetPath, PathKind); N],
    ) -> Result<[Sought; N], ToolError> {
        let machine = self.0.machine();
        let workspace = machine.facts(&CancellationToken::new()).await?;
        let workspace = workspace.authorization_root;
        Ok(files::resolve_each(&machine, &workspace, paths).await?)
    }

    /// Create or replace the file at `path` with `bytes`, creating its missing
    /// parents. The bytes are streamed to the root, whatever their size.
    pub async fn write(
        &self,
        path: TargetPath,
        bytes: Vec<u8>,
    ) -> Answer<Written, Failure, ToolError> {
        let streamed = Input::new(std::io::Cursor::new(bytes));
        self.put(path, Content::Streamed(streamed)).await
    }

    /// Create or replace the file at `path` with the regular file `source` holds on
    /// the root, whose bytes never leave it.
    pub async fn copy(
        &self,
        source: TargetPath,
        path: TargetPath,
    ) -> Answer<Written, Failure, ToolError> {
        self.put(path, Content::Copy(source)).await
    }

    async fn put(&self, path: TargetPath, content: Content) -> Answer<Written, Failure, ToolError> {
        let write = op::Write {
            path,
            content,
            mode: None,
        };
        Ok(self.0.machine().call(write).await?)
    }

    /// Remove the file, link or directory at `path`, a tree only when `recursive`.
    pub async fn remove(
        &self,
        path: TargetPath,
        recursive: bool,
    ) -> Answer<RemoveKind, Failure, ToolError> {
        let remove = op::Remove { path, recursive };
        Ok(self.0.machine().call(remove).await?)
    }

    /// The SHA-256 of each of the regular files `files`, in their order, taken on the
    /// root, which their bytes never leave.
    pub async fn digest(
        &self,
        files: Vec<TargetPath>,
    ) -> Answer<Vec<[u8; 32]>, Failure, ToolError> {
        Ok(self.0.run(Digest { files }).await?.end().await?)
    }
}
