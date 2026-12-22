//! A session's root as its host's own code reaches it: its files alone, through the
//! operations the root serves. These are no tool's call: they create no
//! job and ask nobody, so a host's tool runs them on its caller's authority.

use skyhook_base::{
    failure::{Effects, Failure, Operation, Subject},
    files::{Expected, ReadFrom},
    path::TargetPath,
    workspace::{Diffed, Found, Listing, MAX_LINES, Refusal},
};
use skyhook_config::target::TargetRef;
use skyhook_display::identity::AgentId;
use skyhook_display::session::{ChangeAuthor, ChangeKind, FileChange, SessionEvent};
use skyhook_display::tool::policy::Capability;
use skyhook_display::{FileRead, PageEnd, WorkspaceEdit};
use skyhook_root::{Base, Diff, Digest, Find, Tree};
use skyhook_worker::{
    op::{self, Answer, Content, Input, PathKind, RemoveKind, Written},
    target::Target as _,
};
use tokio::io::AsyncRead;

use super::admission::path_permission;
use super::policy::{Policy, ViewerBound};
use super::{ToolError, target_tools::ExecutionTarget};
use crate::{
    job::CancellationToken,
    mcp::RootUnreachable,
    remote::{Caller, RemoteError},
    session::{SessionError, SessionStore},
    target::{RootMachine, files},
};

pub use crate::target::files::Sought;

/// The files of a session's root, in the session's own process or where its host's
/// connector reaches it. Each operation reaches the root anew, so one whose connection
/// failed runs over the next, and only dropping it stops its wait for a connection.
/// What a write, copy, publication or removal may have changed is journaled as the host's, and what a
/// viewer's edit may have changed as the viewer's, in the journal of the agent the files
/// were handed for, once the root answers, unless its answer proves the path unchanged.
#[derive(Clone)]
pub struct RootFiles(std::sync::Arc<Handed>);

/// The root, the journal its files' changes go to, and the session's policy, which bounds
/// what its viewers reach outside the root where it says so.
struct Handed {
    root: std::sync::Arc<RootMachine>,
    store: SessionStore,
    agent: AgentId,
    policy: std::sync::Arc<dyn Policy>,
}

impl RootFiles {
    pub(crate) fn new(
        root: std::sync::Arc<RootMachine>,
        store: SessionStore,
        agent: AgentId,
        policy: std::sync::Arc<dyn Policy>,
    ) -> Self {
        let handed = Handed {
            root,
            store,
            agent,
            policy,
        };
        Self(std::sync::Arc::new(handed))
    }

    /// Each of `paths` as the root resolves it in the session's workspace there, as
    /// its kind is used. The other operations take the paths this resolves.
    pub async fn resolve(
        &self,
        paths: Vec<(TargetPath, PathKind)>,
    ) -> Result<Vec<Sought>, ToolError> {
        let machine = self.0.root.machine();
        let workspace = machine.facts(&CancellationToken::new()).await?;
        let workspace = workspace.authorization_root;
        Ok(files::resolve_as(&machine, &workspace, paths).await?)
    }

    /// [`resolve`](Self::resolve), of as many paths as are known in advance.
    pub async fn resolve_each<const N: usize>(
        &self,
        paths: [(TargetPath, PathKind); N],
    ) -> Result<[Sought; N], ToolError> {
        let machine = self.0.root.machine();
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
            path: path.clone(),
            content,
            mode: None,
            expected: None,
        };
        let written = self.0.root.machine().call(write).await;
        self.changed(&written, ChangeAuthor::Host, [(path, ChangeKind::Written)])
            .await?;
        written.map_err(ToolError::from)
    }

    /// Remove the file, link or directory at `path`, a tree only when `recursive`.
    pub async fn remove(
        &self,
        path: TargetPath,
        recursive: bool,
    ) -> Answer<RemoveKind, Failure, ToolError> {
        let remove = op::Remove {
            path: path.clone(),
            recursive,
        };
        let removed = self.0.root.machine().call(remove).await;
        self.changed(&removed, ChangeAuthor::Host, [(path, ChangeKind::Removed)])
            .await?;
        removed.map_err(ToolError::from)
    }

    /// Journal the paths together unless the answer proves the root left them as they were.
    async fn changed<T>(
        &self,
        answer: &Answer<T, Failure, RemoteError>,
        by: ChangeAuthor,
        changes: impl IntoIterator<Item = (TargetPath, ChangeKind)>,
    ) -> Result<(), crate::session::SessionError> {
        let unchanged = match answer {
            Ok(Ok(_)) => false,
            Ok(Err(failed)) => failed.effects.is_some_and(Effects::unchanged),
            Err(unanswered) => {
                let failed = ToolError::from(unanswered.clone());
                failed.diagnostic().context.effects.unchanged()
            }
        };
        if unchanged {
            return Ok(());
        }
        let changed = SessionEvent::FilesChanged {
            by,
            target: TargetRef::Root,
            changes: changes
                .into_iter()
                .map(|(path, kind)| FileChange { path, kind })
                .collect(),
        };
        self.0.store.append(self.0.agent.clone(), changed).await?;
        Ok(())
    }

    /// Make a new staging directory beside `path` for a tree to publish.
    pub async fn stage(&self, path: TargetPath) -> Answer<TargetPath, Failure, ToolError> {
        let stage = skyhook_root::Stage { path };
        Ok(self.0.root.run(stage, Caller::Session).await?.end().await?)
    }

    /// Replace the entire destination with the staged tree. The root disposes
    /// of the stage once it knows the outcome. A journal failure stops
    /// the session, not a publication the root has already confirmed.
    pub async fn publish(
        &self,
        path: TargetPath,
        staged: TargetPath,
    ) -> Answer<(), Failure, ToolError> {
        let publish = skyhook_root::Publish {
            path: path.clone(),
            staged,
        };
        let published = self.0.root.run(publish, Caller::Session).await?.end().await;
        // On a confirmed failure only the removal could have changed the destination.
        let kind = match published {
            Ok(Err(_)) => ChangeKind::Removed,
            _ => ChangeKind::Written,
        };
        let recorded = self
            .changed(&published, ChangeAuthor::Host, [(path, kind)])
            .await;
        match (published, recorded) {
            // The core has already stopped the session and reported its journal
            // failure to observers. The root's commit is not in that transaction.
            (Ok(Ok(())), Err(SessionError::JournalFailed(_))) => Ok(Ok(())),
            // A refused append need not stop the session. Report what failed
            // and what the root confirmed, not a failed installation.
            (Ok(Ok(())), Err(error)) => Err(ToolError::from(error)
                .operation(Operation::Save, Subject::Label("publication record".into()))
                .effects(Effects::DestinationReplaced)),
            (_, Err(error)) => Err(error.into()),
            (answer, Ok(())) => answer.map_err(ToolError::from),
        }
    }

    /// The SHA-256 of each of the regular files `files`, in their order, taken on the
    /// root, which their bytes never leave.
    pub async fn digest(
        &self,
        files: Vec<TargetPath>,
    ) -> Answer<Vec<[u8; 32]>, Failure, ToolError> {
        let digest = Digest { files };
        Ok(self
            .0
            .root
            .run(digest, Caller::Session)
            .await?
            .end()
            .await?)
    }

    /// Replace the file `path` with what `content` reads to its end, as a viewer saves it,
    /// where it holds what `expected` says, as the write judges it as it commits. These
    /// calls run on the session's connection and fail at once while the root is offline.
    /// The display runs this to completion under the session once it has the last piece,
    /// even if the viewer leaves. A save is journaled once its write was sent, unless the file
    /// is known to be unchanged: a save of the expected bytes leaves it as it was, and
    /// one whose content failed before its end cannot have committed. A path outside the
    /// root is refused where the session's policy keeps its viewers from it. Only the
    /// journal failing is an error.
    pub async fn save(
        &self,
        path: TargetPath,
        content: impl AsyncRead + Send + 'static,
        expected: Option<Expected>,
    ) -> Result<Answer<(), Failure, Unviewed>, crate::session::SessionError> {
        let reached = self.reached([(path, PathKind::Writable)], Capability::Write);
        let (target, [path]) = match reached.await {
            Ok(Ok(found)) => found,
            Ok(Err(failure)) => return Ok(Ok(Err(failure))),
            Err(refusal) => return Ok(Err(refusal)),
        };
        let ended = std::sync::Arc::new(std::sync::OnceLock::new());
        let hasher = matches!(expected, Some(Expected::Digest(_))).then(Default::default);
        let content = Input::new(Watched {
            reader: Box::pin(content),
            hasher,
            ended: ended.clone(),
        });
        let write = op::Write {
            path: path.clone(),
            content: Content::Streamed(content),
            mode: None,
            expected,
        };
        let saved = target.call(write).await;
        match (&saved, ended.get()) {
            (Ok(Ok(_)), Some(Some(digest))) if expected == Some(Expected::Digest(*digest)) => {}
            (Err(_), None) => {}
            _ => {
                self.changed(&saved, ChangeAuthor::Viewer, [(path, ChangeKind::Written)])
                    .await?;
            }
        }
        Ok(saved.map(|saved| saved.map(drop)).map_err(Unviewed::from))
    }

    /// Apply one viewer edit. Both names of a rename resolve in one call, under the
    /// same policy and on the same connection that performs the move.
    pub(crate) async fn edit(
        &self,
        edit: WorkspaceEdit,
    ) -> Result<Answer<(), Failure, Unviewed>, SessionError> {
        use PathKind::{NewEntry, Removable};
        match edit {
            WorkspaceEdit::CreateFile { path } => {
                self.modify([(path, NewEntry)], |[path]| op::Write {
                    path,
                    content: Content::Inline(Vec::new()),
                    mode: None,
                    expected: Some(Expected::Absent),
                })
                .await
            }
            WorkspaceEdit::CreateFolder { path } => {
                self.modify([(path, NewEntry)], |[path]| op::CreateDir { path })
                    .await
            }
            WorkspaceEdit::Rename { path, to } => {
                self.modify([(path, Removable), (to, NewEntry)], |[path, to]| {
                    op::Rename { path, to }
                })
                .await
            }
            WorkspaceEdit::Delete { path } => {
                self.modify([(path, Removable)], |[path]| op::Remove {
                    path,
                    recursive: true,
                })
                .await
            }
        }
    }

    async fn modify<
        const N: usize,
        O: skyhook_worker::protocol::Wire<Event = op::Never, Error = Failure>,
    >(
        &self,
        paths: [(TargetPath, PathKind); N],
        operation: impl FnOnce([TargetPath; N]) -> O,
    ) -> Result<Answer<(), Failure, Unviewed>, SessionError> {
        let kinds = paths
            .each_ref()
            .map(|(_, kind)| super::admission::change_kind(*kind));
        let (target, paths) = match self.reached(paths, Capability::Write).await {
            Ok(Ok(found)) => found,
            Ok(Err(failure)) => return Ok(Ok(Err(failure))),
            Err(refusal) => return Ok(Err(refusal)),
        };
        let answer = target.call(operation(paths.clone())).await;
        self.changed(&answer, ChangeAuthor::Viewer, paths.into_iter().zip(kinds))
            .await?;
        Ok(answer
            .map(|answer| answer.map(drop))
            .map_err(Unviewed::from))
    }

    /// The directory `dir`, as [`Tree`] lists it: a viewer's read, as a
    /// [`save`](Self::save) is.
    pub async fn tree(&self, dir: TargetPath) -> Answer<Listing, Refusal, Unviewed> {
        let dir = self.within(dir).await?;
        self.viewed(Tree { dir }).await
    }

    /// How the workspace differs from `base`, as [`Diff`] answers it.
    pub async fn diff(
        &self,
        base: Base,
        extra: std::collections::BTreeMap<TargetPath, skyhook_base::bounded::Bounded<0, MAX_LINES>>,
    ) -> Answer<Diffed, Refusal, Unviewed> {
        self.viewed(Diff { base, extra }).await
    }

    /// The files below the directory `dir` that the glob `pattern` matches, as [`Find`]
    /// answers them.
    pub async fn find(&self, dir: TargetPath, pattern: String) -> Answer<Found, Refusal, Unviewed> {
        let dir = self.within(dir).await?;
        self.viewed(Find { dir, pattern }).await
    }

    /// At most `limit` bytes of the regular file `path` from `from` on, as a page of
    /// [`ReadFile`](skyhook_display::ReadFile) holds them: the read stops once it has
    /// them.
    pub async fn read(
        &self,
        path: TargetPath,
        from: ReadFrom,
        limit: u64,
    ) -> Answer<FileRead, Failure, Unviewed> {
        let read = async {
            let reached = self.reached([(path, PathKind::Existing)], Capability::Read);
            let (target, [path]) = match reached.await? {
                Ok(found) => found,
                Err(failure) => return Ok(Err(failure)),
            };
            let read = op::Read {
                path: path.clone(),
                workspace: path,
                mode: op::ReadMode::File(op::ReadRange {
                    from,
                    ..Default::default()
                }),
            };
            let mut running = target.run(read).await?;
            let mut page = Page::new(limit);
            while let Some(event) = running.event().await {
                match event {
                    op::ReadEvent::Opened { length, offset, .. } => {
                        (page.stated, page.offset) = (length, offset)
                    }
                    op::ReadEvent::Bytes(chunk) => {
                        if page.taken(chunk) {
                            return Ok(Ok(page.more()));
                        }
                    }
                    op::ReadEvent::Entries(_) => {}
                }
            }
            Ok(running.end().await?.map(|_| page.ended()))
        };
        read.await
    }

    /// What the root answers `operation`, a viewer's read.
    async fn viewed<O: skyhook_root::Wire<Error = Refusal>>(
        &self,
        operation: O,
    ) -> Answer<O::End, Refusal, Unviewed> {
        let asked = async {
            let running = self.0.root.run(operation, Caller::Viewer).await?;
            running.end().await
        };
        Ok(asked.await?)
    }

    /// `dir`, for a viewer's read the root resolves itself: as it resolves, where the
    /// session's policy bounds its viewers and admits it, and else as asked.
    async fn within(&self, dir: TargetPath) -> Result<TargetPath, Unviewed> {
        if self.bound().is_none() {
            return Ok(dir);
        }
        let found = self.reached([(dir.clone(), PathKind::Existing)], Capability::Read);
        Ok(found.await?.map_or(dir, |(_, [path])| path))
    }

    /// Resolve every path on the viewer's connection before acting on any of them.
    /// The session's policy bounds what the viewer reaches outside the workspace.
    async fn reached<const N: usize>(
        &self,
        paths: [(TargetPath, PathKind); N],
        capability: Capability,
    ) -> Answer<(ExecutionTarget, [TargetPath; N]), Failure, Unviewed> {
        let machine = self.0.root.machine();
        let target = machine
            .reached(&CancellationToken::new(), Caller::Viewer)
            .await?;
        let workspace = target.facts().authorization_root;
        let resolved = files::resolved_each(&target, workspace, paths).await?;
        let found = resolved.map(skyhook_base::path::Resolved::found);
        for result in &found {
            let path = match result {
                Ok(path) => path,
                Err(failure) => return Ok(Err(failure.clone())),
            };
            if path.outside
                && let Some(bound) = self.bound()
            {
                let permission = path_permission(capability.clone(), &TargetRef::Root, path);
                bound(&permission).map_err(Unviewed::Refused)?;
            }
        }
        let paths = found.map(|result| result.expect("each path resolved").path);
        Ok(Ok((target, paths)))
    }

    /// What the session's policy lets its viewers use outside the root, where it bounds
    /// them.
    fn bound(&self) -> Option<ViewerBound<'_>> {
        self.0.policy.viewers(self.0.agent.session())
    }
}

/// Why a viewer's call of the root got no answer.
#[derive(Debug)]
pub enum Unviewed {
    /// The root could not be reached, or its connection failed.
    Unreachable(RootUnreachable),
    /// The session's policy keeps its viewers from the path, for this reason.
    Refused(String),
}

impl From<RemoteError> for Unviewed {
    fn from(error: RemoteError) -> Self {
        Self::Unreachable(RootUnreachable(error))
    }
}

/// A page of a file as its read arrives: where it begins, the length the file stated as it
/// opened, and its bytes, up to a chunk past its limit. Where the file ends is where its
/// read ended, whatever it stated: a file made as it is read states another length than
/// it holds.
struct Page {
    limit: u64,
    offset: u64,
    stated: u64,
    bytes: Vec<u8>,
}

impl Page {
    fn new(limit: u64) -> Self {
        let (offset, stated, bytes) = (0, 0, Vec::new());
        Self {
            limit,
            offset,
            stated,
            bytes,
        }
    }

    /// Take `chunk`: whether the page now holds more than its limit, so more of the file
    /// follows it.
    fn taken(&mut self, chunk: Vec<u8>) -> bool {
        self.bytes.extend(chunk);
        self.bytes.len() as u64 > self.limit
    }

    /// The page, more of the file following it: cut to its limit, then where a page cut
    /// short ends.
    fn more(mut self) -> FileRead {
        self.bytes.truncate(self.limit as usize);
        self.bytes.truncate(page_end(&self.bytes));
        let end = PageEnd::More {
            length: self.stated,
        };
        self.read(end)
    }

    /// The page, the file's read having ended with it.
    fn ended(self) -> FileRead {
        self.read(PageEnd::File)
    }

    fn read(self, end: PageEnd) -> FileRead {
        let (bytes, offset) = (self.bytes.into(), self.offset);
        FileRead { bytes, offset, end }
    }
}

/// Where a page cut short of its file's end ends: just after its last line end, or, where
/// it holds none, before the character its end splits; at its end where that would leave
/// nothing of it.
fn page_end(page: &[u8]) -> usize {
    if let Some(end) = page.iter().rposition(|byte| *byte == b'\n') {
        return end + 1;
    }
    // The last character begins at the last byte that continues none, and the leading ones
    // of a first byte of two to four count its bytes.
    let last = page.iter().rposition(|byte| byte & 0xC0 != 0x80);
    match last.map(|at| (at, page[at].leading_ones() as usize)) {
        Some((at, bytes @ 2..=4)) if at > 0 && bytes > page.len() - at => at,
        _ => page.len(),
    }
}

/// What a save's `reader` reads, hashed as it passes where `hasher` is given: once it
/// reached its end, `ended` holds the SHA-256 of all of it, or none where nothing hashed.
struct Watched {
    reader: std::pin::Pin<Box<dyn AsyncRead + Send>>,
    hasher: Option<sha2::Sha256>,
    ended: std::sync::Arc<std::sync::OnceLock<Option<[u8; 32]>>>,
}

impl AsyncRead for Watched {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        context: &mut std::task::Context<'_>,
        buffer: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        use sha2::Digest as _;
        let (before, room) = (buffer.filled().len(), buffer.remaining());
        std::task::ready!(self.reader.as_mut().poll_read(context, buffer))?;
        let Self { hasher, ended, .. } = &mut *self;
        let read = &buffer.filled()[before..];
        match (read.is_empty(), hasher) {
            (true, hasher) if room > 0 => {
                let digest = hasher
                    .as_ref()
                    .map(|hasher| hasher.clone().finalize().into());
                let _ = ended.set(digest);
            }
            (_, Some(hasher)) => hasher.update(read),
            (_, None) => {}
        }
        std::task::Poll::Ready(Ok(()))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Every change is one entry for one file, under the agent handed the files.
    fn journaled(
        store: &SessionStore,
        agent: &AgentId,
        author: ChangeAuthor,
    ) -> Vec<(TargetPath, ChangeKind)> {
        let mut journaled = Vec::new();
        for record in store.records() {
            if let SessionEvent::FilesChanged {
                by,
                target,
                changes,
            } = &record.event
            {
                assert_eq!(
                    (&record.agent, *by, target),
                    (agent, author, &TargetRef::Root)
                );
                let [file] = changes.as_slice() else {
                    panic!("expected one change: {changes:?}")
                };
                journaled.push((file.path.clone(), file.kind));
            }
        }
        journaled
    }

    /// What the host writes, copies or removes on the root is journaled as its own, at
    /// the path it named, among the records of the agent its files were handed for, a
    /// child here, and so is a removal that stops partway; one the root refuses, leaving
    /// its path unchanged, journals nothing.
    #[tokio::test]
    async fn the_hosts_changes_are_journaled_as_its_own() {
        let runtime = crate::tests::TestRuntime::new().await;
        let policy = std::sync::Arc::new(crate::tool::policy::AllowAll);
        let router = crate::target::TargetRouter::over(&runtime.jobs, runtime.root.path(), policy);
        let (store, workspace) = (&runtime.store, runtime.root.path());
        let child = crate::session::tests::start_child(store, &runtime.agent, 0, None, workspace);
        let child = child.await;
        let files = router.root_files(&child);
        let path = |name: &str| crate::tests::text(runtime.root.path().join(name));
        files
            .write(path("a"), b"a".to_vec())
            .await
            .unwrap()
            .unwrap();
        files.copy(path("a"), path("b")).await.unwrap().unwrap();
        files.remove(path("a"), false).await.unwrap().unwrap();
        assert!(files.remove(path("a"), false).await.unwrap().is_err());
        let tree = crate::tests::LockedTree::new(runtime.root.path());
        if tree.is_some() {
            assert!(files.remove(path("tree"), true).await.unwrap().is_err());
        }
        let mut expected = vec![
            (path("a"), ChangeKind::Written),
            (path("b"), ChangeKind::Written),
            (path("a"), ChangeKind::Removed),
        ];
        expected.extend(tree.map(|_| (path("tree"), ChangeKind::Removed)));
        assert_eq!(journaled(store, &child, ChangeAuthor::Host), expected);
    }

    /// Publication journals a write on success and a removal if installation
    /// failed after starting to delete the previous tree. A refusal before
    /// then leaves the tree alone and journals nothing.
    #[tokio::test]
    async fn publication_journals_what_installation_changed() {
        use Effects::{PartialChange, Unchanged};
        use Operation::{Remove, Rename};

        let runtime = crate::tests::TestRuntime::new().await;
        let policy = std::sync::Arc::new(crate::tool::policy::AllowAll);
        let router = crate::target::TargetRouter::over(&runtime.jobs, runtime.root.path(), policy);
        let files = router.root_files(&runtime.agent);
        let path = |name: &str| crate::tests::text(runtime.root.path().join(name));
        let stage = async |name: &str| files.stage(path(name)).await.unwrap().unwrap();
        let failed = async |name: &str, staged, step, effects| {
            let published = files.publish(path(name), staged).await.unwrap();
            let failure = published.unwrap_err();
            assert_eq!(failure.operation.as_ref().unwrap().0, step);
            assert_eq!(failure.effects, Some(effects));
        };
        let mut expected = Vec::new();
        if let Some(_locked) = crate::tests::LockedTree::new(runtime.root.path()) {
            let staged = stage("tree").await;
            failed("tree", staged.clone(), Remove, PartialChange).await;
            assert!(!staged.native().exists());
            assert!(path("tree/locked/entry").native().exists());
            expected.push((path("tree"), ChangeKind::Removed));
        }

        // No destination parent: the first rename fails without changing anything.
        failed("absent/export", stage("export").await, Rename, Unchanged).await;
        let staged = stage("export").await;
        files
            .publish(path("export"), staged)
            .await
            .unwrap()
            .unwrap();
        expected.push((path("export"), ChangeKind::Written));
        let staged = stage("export").await;
        let db = staged.native().join("live.db");
        let live = skyhook_worker::fs::live::Held::new(&db, std::time::Duration::ZERO).unwrap();
        failed("export", staged, Rename, Unchanged).await;
        assert!(path("export").native().is_dir());
        drop(live);

        // Nest the stage in the old tree so it disappears just before the rename.
        failed("export", stage("export/page").await, Rename, PartialChange).await;
        assert!(!path("export").native().exists());
        expected.push((path("export"), ChangeKind::Removed));
        assert_eq!(
            journaled(&runtime.store, &runtime.agent, ChangeAuthor::Host),
            expected
        );
    }

    /// A refused change record names the committed effect. If the append instead
    /// fails the journal, observers see that failure and the publisher still sees
    /// the confirmed publication.
    #[tokio::test]
    async fn a_confirmed_publication_survives_a_failed_journal() {
        let runtime = crate::tests::TestRuntime::new().await;
        let policy = std::sync::Arc::new(crate::tool::policy::AllowAll);
        let router = crate::target::TargetRouter::over(&runtime.jobs, runtime.root.path(), policy);
        let files = router.root_files(&runtime.agent);
        let path = crate::tests::text(runtime.root.path().join("published"));
        let publish = async |publisher: RootFiles, bytes: &[u8]| {
            let stage = files.stage(path.clone()).await.unwrap().unwrap();
            std::fs::write(stage.native().join("page"), bytes).unwrap();
            publisher.publish(path.clone(), stage).await
        };
        let read = || std::fs::read(path.native().join("page")).unwrap();
        let unknown = router.root_files(&runtime.agent.child(0));
        let refused = publish(unknown, b"first").await.unwrap_err().diagnostic();
        assert_eq!(refused.context.operation, Operation::Save);
        assert_eq!(refused.context.effects, Effects::DestinationReplaced);
        assert_eq!(read(), b"first");
        let _fault = crate::session::tests::refuse(&runtime.store, "BEFORE INSERT ON entry");
        publish(files.clone(), b"second").await.unwrap().unwrap();
        assert!(runtime.store.observe().snapshot.phase.failure().is_some());
        assert_eq!(read(), b"second");
    }

    /// A host change the root never answers is journaled unless it was never sent: one
    /// whose root could not be connected journals nothing, one whose connection was cut
    /// under it is journaled.
    #[tokio::test]
    async fn an_unanswered_host_change_is_journaled_unless_it_was_never_sent() {
        let runtime = crate::tests::TestRuntime::new().await;
        let served = tempfile::tempdir().unwrap();
        let connector = crate::remote::tests::ServingConnector::serving(served.path());
        let policy = std::sync::Arc::new(crate::tool::policy::AllowAll);
        let router =
            crate::target::TargetRouter::connected(&runtime.jobs, connector.clone(), policy);
        let files = router.root_files(&runtime.agent);
        let served = std::fs::canonicalize(served.path()).unwrap();
        let path = |name: &str| crate::tests::text(served.join(name));
        let bounded = crate::tests::bounded;
        connector.fail(true);
        assert!(
            bounded(files.write(path("a"), b"a".to_vec()))
                .await
                .is_err()
        );
        connector.fail(false);
        let written = bounded(files.write(path("b"), b"b".to_vec())).await;
        written.unwrap().unwrap();
        connector.cut();
        assert!(
            bounded(files.write(path("c"), b"c".to_vec()))
                .await
                .is_err()
        );
        router.shutdown().await;
        let changed = journaled(&runtime.store, &runtime.agent, ChangeAuthor::Host);
        assert_eq!(
            changed,
            ["b", "c"].map(|name| (path(name), ChangeKind::Written))
        );
    }

    /// A viewer's save is journaled as the viewer's, at the path the root resolved. One
    /// the file no longer matches is refused as changed and journals nothing, and saved
    /// again expecting nothing replaces it; one of the bytes it expected the file to hold
    /// leaves the file as it was, and journals nothing.
    #[tokio::test]
    async fn a_viewers_save_is_journaled_unless_it_changed_nothing() {
        use sha2::Digest as _;
        let runtime = crate::tests::TestRuntime::new().await;
        let policy = std::sync::Arc::new(crate::tool::policy::AllowAll);
        let router = crate::target::TargetRouter::over(&runtime.jobs, runtime.root.path(), policy);
        let files = router.root_files(&runtime.agent);
        let path = |name: &str| crate::tests::text(runtime.root.path().join(name));
        let digest = |bytes: &[u8]| Some(Expected::Digest(sha2::Sha256::digest(bytes).into()));
        let save = |path, bytes: &'static [u8], expected| {
            files.save(path, std::io::Cursor::new(bytes), expected)
        };
        std::fs::write(path("a").native(), "one").unwrap();
        let saved = save(path("a"), b"two", digest(b"one")).await;
        assert_eq!(saved.unwrap().unwrap(), Ok(()));
        let stale = save(path("a"), b"three", digest(b"one")).await;
        let changed = skyhook_base::failure::Fault::Changed;
        assert!(
            matches!(&stale, Ok(Ok(Err(failed))) if failed.fault == changed),
            "{stale:?}"
        );
        let same = save(path("a"), b"two", digest(b"two")).await;
        assert_eq!(same.unwrap().unwrap(), Ok(()));
        assert_eq!(std::fs::read(path("a").native()).unwrap(), b"two");
        let overwritten = save(path("a"), b"four", None).await;
        assert_eq!(overwritten.unwrap().unwrap(), Ok(()));
        let changed = journaled(&runtime.store, &runtime.agent, ChangeAuthor::Viewer);
        assert_eq!(
            changed,
            ["a", "a"].map(|name| (path(name), ChangeKind::Written))
        );
    }

    /// A save the root may have taken is journaled as the viewer's: one whose connection
    /// failed once its write was sent. One whose content failed before its end, which no
    /// commit takes, journals nothing, though its connection says it may have run.
    #[tokio::test]
    async fn a_save_the_root_may_have_taken_is_journaled() {
        let runtime = crate::tests::TestRuntime::new().await;
        let served = tempfile::tempdir().unwrap();
        let connector = crate::remote::tests::ServingConnector::serving(served.path());
        let policy = std::sync::Arc::new(crate::tool::policy::AllowAll);
        let router =
            crate::target::TargetRouter::connected(&runtime.jobs, connector.clone(), policy);
        let files = router.root_files(&runtime.agent);
        let served = std::fs::canonicalize(served.path()).unwrap();
        let path = |name: &str| crate::tests::text(served.join(name));
        let failing = tokio_util::io::StreamReader::new(futures_util::stream::iter([
            Ok(bytes::Bytes::from_static(b"part")),
            Err(std::io::Error::from(std::io::ErrorKind::UnexpectedEof)),
        ]));
        let failed = crate::tests::bounded(files.save(path("failed"), failing, None)).await;
        let failed = failed.unwrap();
        assert!(
            matches!(failed, Err(Unviewed::Unreachable(_))),
            "{failed:?}"
        );
        assert!(!served.join("failed").exists());
        connector.hold_writes();
        let cut = tokio::spawn({
            let (files, path) = (files.clone(), path("cut"));
            async move { files.save(path, std::io::Cursor::new(b"cut"), None).await }
        });
        crate::tests::bounded(connector.write_held()).await;
        connector.cut();
        let cut = crate::tests::bounded(cut).await.unwrap().unwrap();
        assert!(cut.is_err(), "{cut:?}");
        let changed = journaled(&runtime.store, &runtime.agent, ChangeAuthor::Viewer);
        assert_eq!(changed, [(path("cut"), ChangeKind::Written)]);
        router.shutdown().await;
    }

    /// A viewer reads a file wherever it is, by pages: from the line asked, each told
    /// where it begins and whether the file goes on past it.
    #[tokio::test]
    async fn a_viewer_reads_a_file_wherever_it_is_by_pages() {
        let runtime = crate::tests::TestRuntime::new().await;
        let policy = std::sync::Arc::new(crate::tool::policy::AllowAll);
        let router = crate::target::TargetRouter::over(&runtime.jobs, runtime.root.path(), policy);
        let files = router.root_files(&runtime.agent);
        let page = |bytes: &[u8], offset, end| FileRead {
            bytes: bytes.to_vec().into(),
            offset,
            end,
        };
        let elsewhere = tempfile::tempdir().unwrap();
        std::fs::write(elsewhere.path().join("a"), "one\ntwo\nsix\n").unwrap();
        let file = crate::tests::text(elsewhere.path().join("a"));
        let read = files
            .read(file.clone(), ReadFrom::Line(2), 4)
            .await
            .unwrap();
        let more = PageEnd::More { length: 12 };
        assert_eq!(read, Ok(page(b"two\n", 4, more)));
        let read = files.read(file, ReadFrom::Byte(8), 4).await.unwrap();
        assert_eq!(read, Ok(page(b"six\n", 8, PageEnd::File)));
    }

    /// A page ends where its read found the file's end, whatever the file stated as it
    /// opened: one stating more than it holds ends with the page, and one stating less
    /// goes on past a page its limit cut short.
    #[test]
    fn a_page_ends_where_its_read_does_whatever_its_file_stated() {
        let opened = |stated| {
            let mut page = Page::new(8);
            page.stated = stated;
            page
        };
        let mut long = opened(4096);
        assert!(!long.taken(b"0-3\n".to_vec()));
        let long = long.ended();
        assert_eq!((long.end, long.next()), (PageEnd::File, None));
        let mut short = opened(0);
        assert!(short.taken(b"abc\ndefgh\n".to_vec()));
        let short = short.more();
        assert_eq!(short.bytes.as_slice(), b"abc\n");
        assert_eq!(short.next(), Some(ReadFrom::Byte(4)));
    }

    /// A page cut short of its file's end ends after its last line end, or, holding none,
    /// before the character its end splits, unless that would leave nothing of it.
    #[test]
    fn a_page_cut_short_ends_on_a_line_or_a_character() {
        for (page, end) in [
            (&b"one\ntw"[..], 4),
            ("aé".as_bytes(), 3),
            (&"aé".as_bytes()[..2], 1),
            (&"é".as_bytes()[..1], 1),
            (&[0xff, 0xfe][..], 2),
        ] {
            assert_eq!(page_end(page), end, "{page:?}");
        }
    }

    /// The reads of the workspace fail at once while the root is offline, where a write
    /// would wait for it: none asks the root's connector to wait.
    #[tokio::test]
    async fn the_workspace_reads_never_wait_for_an_offline_root() {
        let runtime = crate::tests::TestRuntime::new().await;
        let connector = std::sync::Arc::new(crate::remote::tests::Offline::default());
        let policy = std::sync::Arc::new(crate::tool::policy::AllowAll);
        let router =
            crate::target::TargetRouter::connected(&runtime.jobs, connector.clone(), policy);
        let files = router.root_files(&runtime.agent);
        let path = || TargetPath::new("/work/a");
        assert!(crate::tests::bounded(files.tree(path())).await.is_err());
        assert!(
            crate::tests::bounded(files.diff(Base::Head(Default::default()), Default::default()))
                .await
                .is_err()
        );
        assert!(
            crate::tests::bounded(files.read(path(), ReadFrom::Start, 1))
                .await
                .is_err()
        );
        assert!(
            crate::tests::bounded(files.find(path(), "*".to_owned()))
                .await
                .is_err()
        );
        let asked = std::sync::atomic::Ordering::SeqCst;
        assert_eq!(connector.waiting.load(asked), 0);
        assert_eq!(connector.refused.load(asked), 4);
        router.shutdown().await;
    }
}
