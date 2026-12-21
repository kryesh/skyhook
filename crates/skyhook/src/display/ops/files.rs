//! What a viewer reads of its session's root's files, followed as they change, and what it
//! saves there.
use crate::agent::{HarnessError, SessionHandle};
use crate::display::local::{Open, Viewer};
use crate::display::subscription;
use crate::mcp::RootUnreachable;
use crate::tool::Unviewed;
use bytes::Bytes;
use skyhook_base::failure::Failure;
use skyhook_base::files::Expected;
use skyhook_base::path::TargetPath;
use skyhook_display::session::{ObservedEvent, RuntimeEvent};
use skyhook_display::{Base, Diff, Edits, Find, ReadFile, Rest, Save, SaveId, SavePiece, Saved};
use skyhook_display::{
    Closure, Differences, FilesPush, Missed, Perform, Refusal, Tree, WorkspaceEdit,
};
use skyhook_tools::spec::TargetTool as _;
use std::collections::HashMap;
use std::sync::{Arc, Weak};
use tokio::sync::broadcast::{self, error::RecvError, error::TryRecvError};
use tokio::sync::{mpsc, watch};
use tokio_util::task::AbortOnDropHandle;

impl Perform<Viewer> for Tree {
    async fn perform(self, on: &Viewer) -> Result<Self::Reply, Refusal> {
        let files = on.session().root_files();
        Ok(files.tree(self.dir).await?)
    }
}

impl Perform<Viewer> for ReadFile {
    async fn perform(self, on: &Viewer) -> Result<Self::Reply, Refusal> {
        let files = on.session().root_files();
        Ok(files.read(self.path, self.from, self.limit.into()).await?)
    }
}

impl Perform<Viewer> for Find {
    async fn perform(self, on: &Viewer) -> Result<Self::Reply, Refusal> {
        let files = on.session().root_files();
        Ok(files.find(self.dir, self.pattern).await?)
    }
}

impl Perform<Viewer> for Diff {
    async fn perform(self, on: &Viewer) -> Result<Self::Reply, Refusal> {
        differences(on.session(), &self).await
    }
}

/// How `session`'s workspace differs from `HEAD` as `diff` asks.
async fn differences(
    session: &SessionHandle,
    diff: &Diff,
) -> Result<<Diff as skyhook_display::Operation>::Reply, Refusal> {
    let base = match diff.base {
        Base::Head => skyhook_root::Base::Head,
        Base::Session => skyhook_root::Base::HeadLimitedTo(session.store().root_changes().await?),
    };
    Ok(session.root_files().diff(base, diff.extra.clone()).await?)
}

/// What an open session's subscriptions read of its workspace, for all of them: each diff
/// followed, with its latest answer and the revision of the session it is as of. One read
/// runs at a time, which answers every subscription to its diff whose moves came before
/// it began, so the subscriptions together read once per change, and a person's own calls
/// never wait behind them. A read the root did not answer answers every subscription whose
/// moves came before it began, whatever its diff: the root is what failed, and asking it
/// again for each would ask it once per subscription.
#[derive(Default)]
pub(in crate::display) struct Followed {
    reading: tokio::sync::Mutex<()>,
    diffs: std::sync::Mutex<HashMap<Diff, Follow>>,
    /// The latest read that failed, and the revision it was as of.
    failed: std::sync::Mutex<Option<(u64, Refusal)>>,
}

#[derive(Default)]
struct Follow {
    subscribers: usize,
    read: Option<(u64, Arc<Differences>)>,
}

type Reply = <Diff as skyhook_display::Operation>::Reply;

impl Followed {
    fn follow(&self, diff: &Diff) {
        let mut diffs = self.diffs.lock().unwrap();
        diffs.entry(diff.clone()).or_default().subscribers += 1;
    }

    /// A turn of the one read the session's subscriptions make at a time, for one read
    /// of a subscription of another kind.
    pub(in crate::display) async fn turn(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.reading.lock().await
    }

    fn unfollow(&self, diff: &Diff) {
        let mut diffs = self.diffs.lock().unwrap();
        if let Some(follow) = diffs.get_mut(diff) {
            follow.subscribers -= 1;
            if follow.subscribers == 0 {
                diffs.remove(diff);
            }
        }
    }

    /// How `session`'s workspace differs from `HEAD` as `diff` asks, as of revision `seen`
    /// at least: the answer of a read begun since, the failure of any read begun since, or
    /// a read of its own.
    async fn read(
        &self,
        session: &SessionHandle,
        diff: &Diff,
        seen: u64,
    ) -> Result<Arc<Differences>, Refusal> {
        let _reading = self.reading.lock().await;
        if let Some((as_of, answer)) = self
            .diffs
            .lock()
            .unwrap()
            .get(diff)
            .and_then(|follow| follow.read.as_ref())
            && *as_of >= seen
        {
            return Ok(answer.clone());
        }
        if let Some((as_of, refusal)) = self.failed.lock().unwrap().as_ref()
            && *as_of >= seen
        {
            return Err(refusal.clone());
        }
        // Whatever the session publishes from here on comes after what this read shows.
        let as_of = session.store().revision();
        let answer = differences(session, diff)
            .await
            .map(Differences::of)
            .map(Arc::new);
        match &answer {
            Ok(answer) => {
                if let Some(follow) = self.diffs.lock().unwrap().get_mut(diff) {
                    follow.read = Some((as_of, answer.clone()));
                }
            }
            Err(refusal) => *self.failed.lock().unwrap() = Some((as_of, refusal.clone())),
        }
        answer
    }
}

/// One subscription's following of a diff, given up as it is dropped.
struct Following {
    open: Weak<Open>,
    diff: Diff,
}

impl Drop for Following {
    fn drop(&mut self) {
        if let Some(open) = self.open.upgrade() {
            open.followed.unfollow(&self.diff);
        }
    }
}

/// A subscription to how the workspace of a session open in this process differs from
/// `HEAD`, after its first answer: the workspace is read again once the session journals
/// a change of files, an `exec` job ends or a turn completes, and what changed of the
/// answer is yielded. Whatever of these the session publishes while it reads is answered
/// by one more read, which the session's other subscriptions to the same diff share. It
/// holds nothing of the session, and ends as the session closes.
pub struct FilesSubscription {
    following: Following,
    /// None after an unanswered read, until a fresh answer clears it.
    held: Option<Arc<Differences>>,
    /// The revision of the latest move taken, which the next read is as of at least.
    seen: u64,
    /// Set once moves were missed: the next read is as of the session's revision then.
    lagged: bool,
    published: broadcast::Receiver<ObservedEvent>,
    ending: watch::Receiver<Option<Closure>>,
    /// Set once something the answer may show moved and the workspace is not read since,
    /// so a read that was cancelled is made again.
    due: bool,
}

impl Viewer {
    /// Subscribe to how the workspace differs from `HEAD` as `diff` asks: its answer, and
    /// what changes of it as files change.
    pub async fn subscribe_files(&self, diff: Diff) -> Result<(Reply, FilesSubscription), Refusal> {
        self.ended()?;
        let open = self.open();
        open.followed.follow(&diff);
        let following = Following {
            open: Arc::downgrade(open),
            diff,
        };
        // Followed before the first read, so whatever moves while it reads is read again.
        let published = open.session.store().published();
        let seen = open.session.store().revision();
        let first = (open.followed)
            .read(&open.session, &following.diff, seen)
            .await?;
        let subscription = FilesSubscription {
            following,
            held: Some(first.clone()),
            seen,
            lagged: false,
            published,
            ending: open.ending.clone(),
            due: false,
        };
        Ok((first.answer().clone(), subscription))
    }
}

impl FilesSubscription {
    /// What changed of the answer next, once something has. Cancelling it loses nothing.
    pub async fn recv(&mut self) -> Result<FilesPush, Missed> {
        loop {
            if !self.due {
                self.moved().await?;
                self.due = true;
            }
            // One read answers every move told so far.
            loop {
                match self.published.try_recv() {
                    Ok(event) if changes_files(&event.event) => {
                        self.seen = self.seen.max(event.revision);
                    }
                    Ok(_) => {}
                    Err(TryRecvError::Lagged(_)) => self.lagged = true,
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Closed) => return Err(subscription::closed(&self.ending)),
                }
            }
            let open = self
                .following
                .open
                .upgrade()
                .ok_or_else(|| subscription::closed(&self.ending))?;
            if std::mem::take(&mut self.lagged) {
                self.seen = self.seen.max(open.session.store().revision());
            }
            let read = open
                .followed
                .read(&open.session, &self.following.diff, self.seen);
            let read = read.await;
            drop(open);
            self.due = false;
            let pushed = match read {
                Ok(answer) => {
                    let push = answer.since(self.held.as_deref());
                    self.held = Some(answer);
                    push
                }
                // A read the session's closing cut short ends the subscription with it.
                Err(_) if self.ending.borrow().is_some() => {
                    return Err(subscription::closed(&self.ending));
                }
                Err(refusal) => {
                    self.held = None;
                    Some(FilesPush::Unanswered(refusal))
                }
            };
            if let Some(pushed) = pushed {
                return Ok(pushed);
            }
        }
    }

    /// Once the session journaled a change of files, ended an `exec` job or completed a
    /// turn, or why the session ended.
    async fn moved(&mut self) -> Result<(), Missed> {
        let Self {
            published,
            ending,
            seen,
            lagged,
            ..
        } = self;
        let moved = async {
            loop {
                match published.recv().await {
                    Ok(ObservedEvent { revision, event }) if changes_files(&event) => {
                        *seen = (*seen).max(revision);
                        return Ok(());
                    }
                    Err(RecvError::Lagged(_)) => {
                        *lagged = true;
                        return Ok(());
                    }
                    Ok(_) => {}
                    Err(RecvError::Closed) => return Err(()),
                }
            }
        };
        tokio::select! {
            missed = subscription::ending(ending) => Err(missed),
            moved = moved => moved.map_err(|()| subscription::closed(&self.ending)),
        }
    }
}

/// Whether `event` may have changed the workspace's files: a change the session journals,
/// a command that ended, whose writes nothing declares, or a turn completed.
fn changes_files(event: &RuntimeEvent) -> bool {
    match event {
        RuntimeEvent::Record(record) => record.event.root_changes().is_some(),
        RuntimeEvent::Job(job) => {
            job.state.is_terminal() && job.spec.tool == skyhook_tools::builtins::RunCommand::NAME
        }
        RuntimeEvent::TurnCompleted { .. } => true,
        _ => false,
    }
}

impl Perform<Viewer> for Edits {
    async fn perform(self, on: &Viewer) -> Result<Self::Reply, Refusal> {
        Ok(on.session().store().edits(self.page, self.limit).await?)
    }
}

impl Perform<Viewer> for WorkspaceEdit {
    async fn perform(self, on: &Viewer) -> Result<Self::Reply, Refusal> {
        let session = on.session().clone();
        let edit = on.session().jobs().supervisor().spawn(async move {
            let files = session.editing().await?;
            Ok(files.edit(self).await??)
        });
        settled(on, edit).await
    }
}

impl Perform<Viewer> for Save {
    async fn perform(self, on: &Viewer) -> Result<Self::Reply, Refusal> {
        let Self {
            path,
            content,
            expected,
            rest,
        } = self;
        let content = content.into_vec();
        if rest == Rest::Last {
            let write = start(on, path, std::io::Cursor::new(content), expected);
            return replaced(on, write).await;
        }
        let (pieces, received) = mpsc::channel(1);
        pieces
            .try_send((Bytes::from(content), rest))
            .expect("a new channel has room for one piece");
        let content = stream(received, on.open().ending.clone());
        let write = start(on, path, content, expected);
        // A refusal before the first piece is taken closes the channel and answers
        // this call, rather than asking the viewer for more of a refused save.
        if pieces.reserve().await.is_ok() {
            return Ok(Ok(Saved::Taken(
                on.saves().begin(Pending { write, pieces }),
            )));
        }
        replaced(on, write).await
    }
}

impl Perform<Viewer> for SavePiece {
    async fn perform(self, on: &Viewer) -> Result<Self::Reply, Refusal> {
        let Self {
            save,
            content,
            rest,
        } = self;
        // Out of its viewer's saves while its piece is handed over, so a call dropped
        // meanwhile drops the save with it, replacing nothing.
        let pending = on.saves().take(save).ok_or(Refusal::NoSave)?;
        let sent = pending.pieces.send((Bytes::from(content.into_vec()), rest));
        match (sent.await, rest) {
            (Ok(()), Rest::More) => {
                on.saves().put(save, pending);
                Ok(Ok(Saved::Taken(save)))
            }
            // The last piece was taken, or the write ended before it took this one.
            _ => replaced(on, pending.write).await,
        }
    }
}

type Written = Result<Result<Saved, Failure>, Refusal>;
type Writing = AbortOnDropHandle<Option<Written>>;

fn start(
    on: &Viewer,
    path: TargetPath,
    content: impl tokio::io::AsyncRead + Send + 'static,
    expected: Option<Expected>,
) -> Writing {
    let session = on.session().clone();
    let write = on.session().jobs().supervisor().spawn(async move {
        let saved = session.save(path, content, expected).await??;
        Ok(saved.map(|()| Saved::Replaced))
    });
    AbortOnDropHandle::new(write)
}

async fn replaced(on: &Viewer, write: Writing) -> Written {
    settled(on, write.detach()).await
}

/// Once the viewer hands over the edit or the last piece of a save, the session
/// settles it even if the viewer stops waiting for the reply.
async fn settled<T>(
    on: &Viewer,
    edit: tokio::task::JoinHandle<Option<Result<T, Refusal>>>,
) -> Result<T, Refusal> {
    match edit.await {
        Ok(Some(written)) => written,
        Ok(None) => Err(on.session().store().read(|state| state.refusal()).into()),
        Err(panicked) => std::panic::resume_unwind(panicked.into_panic()),
    }
}

/// The content `pieces` receives, as one stream that ends with the last piece: one whose
/// pieces stop before it, or whose session closes first, fails.
fn stream(
    pieces: mpsc::Receiver<(Bytes, Rest)>,
    ending: watch::Receiver<Option<Closure>>,
) -> impl tokio::io::AsyncRead + Send + 'static {
    let pieces = futures_util::stream::unfold(Some((pieces, ending)), |held| async move {
        let (mut pieces, mut ending) = held?;
        let piece = tokio::select! {
            biased;
            piece = pieces.recv() => piece,
            _ = ending.wait_for(Option::is_some) => None,
        };
        Some(match piece {
            Some((bytes, Rest::More)) => (Ok(bytes), Some((pieces, ending))),
            Some((bytes, Rest::Last)) => (Ok(bytes), None),
            None => (
                Err(std::io::Error::from(std::io::ErrorKind::UnexpectedEof)),
                None,
            ),
        })
    });
    tokio_util::io::StreamReader::new(Box::pin(pieces))
}

/// A viewer's saves in progress, each sent in pieces, which it gives up as it goes.
#[derive(Default)]
pub(in crate::display) struct Saves {
    pending: std::sync::Mutex<HashMap<SaveId, Pending>>,
}

/// The next save's id, counted across every viewer of the process, so a front end that
/// goes on with a save after it rejoined names no other viewer's.
static NEXT_SAVE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// A save whose pieces are still to come: the write on the root that takes them.
struct Pending {
    /// Stopped as this is dropped.
    write: Writing,
    pieces: mpsc::Sender<(Bytes, Rest)>,
}

impl Saves {
    fn begin(&self, pending: Pending) -> SaveId {
        let save = SaveId(NEXT_SAVE.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
        self.put(save, pending);
        save
    }

    fn take(&self, save: SaveId) -> Option<Pending> {
        self.pending.lock().unwrap().remove(&save)
    }

    fn put(&self, save: SaveId, pending: Pending) {
        self.pending.lock().unwrap().insert(save, pending);
    }
}

impl From<RootUnreachable> for Refusal {
    fn from(unreachable: RootUnreachable) -> Self {
        HarnessError::Unreachable(unreachable).into()
    }
}

/// A path the session's policy keeps its viewers from is refused as its own tools are
/// told of one.
impl From<Unviewed> for Refusal {
    fn from(unviewed: Unviewed) -> Self {
        match unviewed {
            Unviewed::Unreachable(unreachable) => unreachable.into(),
            Unviewed::Refused(reason) => Self::Said(reason),
        }
    }
}

#[cfg(test)]
pub(in crate::display) mod tests {
    use crate::display::Viewer;
    use crate::display::local::tests::{new, sessions};
    use crate::display::serve::tests::{joined, wired};
    use crate::tests::{bounded, text};
    use skyhook_base::bounded::Bounded;
    use skyhook_base::files::{EntryKind, Expected, ReadFrom};
    use skyhook_base::path::TargetPath;
    use skyhook_display::Attendance::Attended;
    use skyhook_display::session::{
        ChangeAuthor, ChangeKind, FileChange, Page, RuntimeEvent, SessionEvent,
    };
    use skyhook_display::{Base, Diff, Edits, FilesPush, Missed, ReadFile, Save, Tree};
    use skyhook_display::{Opening, Refusal, Rest, SavePiece, Saved};
    use skyhook_root::{Mark, Node};

    /// A workspace in a repository with nothing committed, whose sessions are kept where
    /// its ignore rules leave them out.
    pub(in crate::display) fn repository(root: &std::path::Path) {
        std::fs::create_dir_all(root.join(".git/objects")).unwrap();
        std::fs::create_dir_all(root.join(".git/info")).unwrap();
        std::fs::write(root.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(root.join(".git/info/exclude"), "kept/\n").unwrap();
    }

    /// A viewer across a connection lists its session's workspace, reads a file of it by
    /// pages, which join to the file, and saves it in pieces, expecting it to hold what the
    /// pages held; the session's edits list the save as a viewer's.
    #[tokio::test]
    async fn a_viewer_reads_by_pages_saves_in_pieces_and_lists_its_edits() {
        use sha2::Digest as _;
        let root = tempfile::tempdir().unwrap();
        let sessions = sessions(root.path());
        let local = new(&sessions).await;
        let wired = wired(&sessions).await;
        let viewer = joined(&wired.client, &local).await;
        let path = |name: &str| text(root.path().join(name));
        std::fs::write(path("a").native(), "one\ntwo\nthree\n").unwrap();
        let tree = Tree {
            dir: text(root.path()),
        };
        let listing = bounded(viewer.call(tree)).await.unwrap().unwrap();
        let file = EntryKind::File { bytes: 14 };
        let held = |node: &Node| matches!(node, Node::Held { entry, .. } if entry.name == "a" && entry.kind == file);
        assert!(listing.nodes.iter().any(held), "{listing:?}");
        let (mut from, mut pages, mut hasher) =
            (Some(ReadFrom::Start), Vec::new(), sha2::Sha256::new());
        while let Some(at) = from {
            let read = ReadFile {
                path: path("a"),
                from: at,
                limit: Bounded::new::<6>(),
            };
            let read = bounded(viewer.call(read)).await.unwrap().unwrap();
            hasher.update(&read.bytes);
            from = read.next();
            pages.push(String::from_utf8(read.bytes.into_vec()).unwrap());
        }
        assert!(pages.len() > 1, "{pages:?}");
        assert_eq!(pages.concat(), "one\ntwo\nthree\n");
        let save = Save {
            path: path("a"),
            content: b"1\n".to_vec().into(),
            expected: Some(Expected::Digest(hasher.finalize().into())),
            rest: Rest::More,
        };
        let Ok(Saved::Taken(save)) = bounded(viewer.call(save)).await.unwrap() else {
            panic!("the first piece was not taken");
        };
        let last = SavePiece {
            save,
            content: b"2\n".to_vec().into(),
            rest: Rest::Last,
        };
        let replaced = bounded(viewer.call(last)).await.unwrap();
        assert_eq!(replaced, Ok(Saved::Replaced));
        assert_eq!(std::fs::read(path("a").native()).unwrap(), b"1\n2\n");
        let edits = Edits {
            page: Page::Last,
            limit: 10,
        };
        let edits = bounded(viewer.call(edits)).await.unwrap();
        let edits: Vec<_> = edits
            .into_iter()
            .map(|edit| (edit.by, edit.changes))
            .collect();
        let written = FileChange {
            path: path("a"),
            kind: ChangeKind::Written,
        };
        assert_eq!(edits, [(ChangeAuthor::Viewer, vec![written])]);
        local.session().shutdown().await.unwrap();
    }

    /// A viewer across a connection edits the entries of a connected root. A rename
    /// journals both paths together, and refused edits leave no record.
    #[tokio::test]
    async fn a_viewer_edits_entries_on_the_connected_root() {
        use ChangeKind::{Removed, Written};
        use skyhook_display::WorkspaceEdit::{CreateFile, CreateFolder, Delete, Rename};
        let root = tempfile::tempdir().unwrap();
        let (sessions, _connector, _kept) = crate::display::local::tests::remote(root.path(), "");
        let local = new(&sessions).await;
        let wired = wired(&sessions).await;
        let viewer = joined(&wired.client, &local).await;
        let edit = async |edit| bounded(viewer.call(edit)).await.unwrap();
        let folder = CreateFolder { path: "dir".into() };
        let file = CreateFile {
            path: "dir/a".into(),
        };
        let rename = |path: &str, to: &str| Rename {
            path: path.into(),
            to: to.into(),
        };
        let delete = |path: &str| Delete { path: path.into() };
        let at = |name: &str| root.path().join(name);
        edit(folder.clone()).await.unwrap();
        edit(file.clone()).await.unwrap();
        assert_eq!(std::fs::read(at("dir/a")).unwrap(), b"");
        std::fs::write(at("dir/a"), "kept").unwrap();
        std::fs::write(at("taken"), "occupied").unwrap();
        std::fs::create_dir(at("empty")).unwrap();
        for refused in [
            folder,
            file,
            rename("dir/a", "taken"),
            rename("dir", "empty"),
            rename(".", "gone"),
            delete("."),
            delete("missing"),
        ] {
            edit(refused).await.unwrap_err();
        }
        assert_eq!(std::fs::read(at("taken")).unwrap(), b"occupied");
        edit(rename("dir/a", "dir/b")).await.unwrap();
        edit(rename("dir", "moved")).await.unwrap();
        assert!(!at("dir").exists());
        assert_eq!(std::fs::read(at("moved/b")).unwrap(), b"kept");
        edit(delete("moved")).await.unwrap();
        assert!(!at("moved").exists());
        let edits = bounded(viewer.call(Edits {
            page: Page::Last,
            limit: 20,
        }))
        .await
        .unwrap();
        let changes: Vec<_> = edits
            .into_iter()
            .map(|edit| {
                assert_eq!(edit.by, ChangeAuthor::Viewer);
                edit.changes
            })
            .collect();
        let change = |name, kind| FileChange {
            path: text(at(name)),
            kind,
        };
        assert_eq!(
            changes,
            [
                vec![change("dir", Written)],
                vec![change("dir/a", Written)],
                vec![change("dir/a", Removed), change("dir/b", Written)],
                vec![change("dir", Removed), change("moved", Written)],
                vec![change("moved", Removed)],
            ]
        );
        local.session().shutdown().await.unwrap();
    }

    /// Only the viewer that started a save can finish it. Once the session has the
    /// last piece (including a whole save), it replaces and journals the file even
    /// if that viewer stops waiting for the reply.
    #[tokio::test]
    async fn a_viewer_owns_a_save_until_its_last_piece() {
        use crate::display::ops::queue::tests::recorded;
        use futures_util::FutureExt as _;
        let root = tempfile::tempdir().unwrap();
        let sessions = sessions(root.path());
        let local = new(&sessions).await;
        let other = sessions.open(Opening::resume(local.facts().id, Attended));
        let other = bounded(other).await.unwrap();
        let mut updates = local.observe().await.unwrap().updates;
        let path = text(root.path().join("a"));
        let edit = saved(path.as_str());
        let written = |event: &SessionEvent| (event == &edit).then_some(());
        let first = |rest| Save {
            path: path.clone(),
            content: b"1".to_vec().into(),
            expected: None,
            rest,
        };
        assert!(other.call(first(Rest::Last)).now_or_never().is_none());
        recorded(&mut updates, written).await;
        assert_eq!(std::fs::read(path.native()).unwrap(), b"1");
        let started = bounded(local.call(first(Rest::More))).await.unwrap();
        let Ok(Saved::Taken(save)) = started else {
            panic!("the first piece was not taken");
        };
        let last = |save| SavePiece {
            save,
            content: b"2".to_vec().into(),
            rest: Rest::Last,
        };
        let unknown = skyhook_display::SaveId(save.0 + 1);
        for (viewer, save) in [(&other, save), (&local, unknown)] {
            assert_eq!(bounded(viewer.call(last(save))).await, Err(Refusal::NoSave));
        }
        assert!(local.call(last(save)).now_or_never().is_none());
        recorded(&mut updates, written).await;
        assert_eq!(std::fs::read(path.native()).unwrap(), b"12");
        bounded(local.session().shutdown()).await.unwrap();
        let edits = local.session().store().edits(Page::Last, 10).await.unwrap();
        assert_eq!(edits.len(), 2);
    }

    /// A save whose pieces stop before its last replaces nothing and journals nothing on
    /// a root over a connection, whether its viewer leaves or its session closes: the
    /// file stays as it was, and what was staged beside it goes.
    #[tokio::test]
    async fn a_save_whose_pieces_stop_replaces_nothing() {
        use crate::display::local::tests::close;
        for closing in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let (sessions, _connector, _kept) =
                crate::display::local::tests::remote(root.path(), "");
            let leaving = new(&sessions).await;
            let staying = sessions.open(Opening::resume(leaving.facts().id, Attended));
            let staying = bounded(staying).await.unwrap();
            let dir = root.path().join("d");
            std::fs::create_dir(&dir).unwrap();
            std::fs::write(dir.join("a"), "original").unwrap();
            let save = Save {
                path: text(dir.join("a")),
                content: b"partial".to_vec().into(),
                expected: None,
                rest: Rest::More,
            };
            let taken = bounded(leaving.call(save)).await.unwrap();
            assert!(matches!(taken, Ok(Saved::Taken(_))), "{taken:?}");
            let entries = || std::fs::read_dir(&dir).unwrap().count();
            bounded(async {
                while entries() < 2 {
                    tokio::task::yield_now().await;
                }
            })
            .await;
            match closing {
                true => drop(bounded(close(&staying)).await),
                false => drop(leaving),
            }
            bounded(async {
                while entries() > 1 {
                    tokio::task::yield_now().await;
                }
            })
            .await;
            assert_eq!(std::fs::read(dir.join("a")).unwrap(), b"original");
            if !closing {
                let edits = Edits {
                    page: Page::Last,
                    limit: 10,
                };
                assert_eq!(bounded(staying.call(edits)).await.unwrap(), []);
                staying.session().shutdown().await.unwrap();
            }
        }
    }

    /// A subscriber to the workspace's differences, in this process or across a
    /// connection, is pushed what each change of files changed of them, and only that:
    /// a save of one file pushes that file alone. A connection hushed, as cutting it does,
    /// is pushed nothing more.
    #[tokio::test]
    async fn a_subscriber_is_pushed_what_each_change_of_files_changed() {
        let root = tempfile::tempdir().unwrap();
        repository(root.path());
        let sessions = sessions(root.path());
        let local = new(&sessions).await;
        let wired = wired(&sessions).await;
        let across = joined(&wired.client, &local).await;
        let path = |name: &str| text(root.path().join(name));
        let diff = Diff {
            base: Base::Head,
            extra: Default::default(),
        };
        let viewers = [Viewer::Local(local.clone()), across.clone()];
        for (index, viewer) in viewers.iter().enumerate() {
            let subscribed = bounded(viewer.subscribe_files(diff.clone())).await;
            let (_, mut subscription) = subscribed.unwrap();
            for name in [format!("a{index}"), format!("b{index}")] {
                let save = Save {
                    path: path(&name),
                    content: name.clone().into_bytes().into(),
                    expected: None,
                    rest: Rest::Last,
                };
                bounded(viewer.call(save)).await.unwrap().unwrap();
                let push = bounded(subscription.recv()).await.unwrap();
                let FilesPush::Changed { files, gone, .. } = &push else {
                    panic!("{push:?}");
                };
                let changed: Vec<_> = files.iter().map(|file| (&file.path, file.mark)).collect();
                assert_eq!(changed, [(&path(&name), Mark::Untracked)]);
                assert!(gone.is_empty());
            }
        }
        let (_, mut subscription) = bounded(across.subscribe_files(diff)).await.unwrap();
        wired.hushed.cancel();
        std::fs::write(root.path().join("hushed"), "hushed").unwrap();
        let store = local.session().store();
        store
            .append(local.session().root_agent().clone(), saved("/w/hushed"))
            .await
            .unwrap();
        let hushed = bounded(subscription.recv()).await;
        assert_eq!(
            hushed.err(),
            Some(Missed::Disconnected),
            "a hushed connection"
        );
        local.session().shutdown().await.unwrap();
    }

    /// The change of files `path` names, journaled as a person's.
    pub(in crate::display) fn saved(path: &str) -> SessionEvent {
        SessionEvent::FilesChanged {
            by: ChangeAuthor::Viewer,
            target: skyhook_config::target::TargetRef::Root,
            changes: vec![FileChange {
                path: path.into(),
                kind: ChangeKind::Written,
            }],
        }
    }

    /// The subscriptions of a session share one read of each change, which holds back no
    /// person's call: with the shared read held at the root, a person's own read still
    /// reaches it, and once both are let go, both subscriptions are pushed what that one
    /// read found.
    #[tokio::test]
    async fn subscriptions_share_one_read_and_hold_back_no_persons_call() {
        use std::sync::atomic::Ordering::SeqCst;
        let root = tempfile::tempdir().unwrap();
        repository(root.path());
        let (sessions, connector, _kept) = crate::display::local::tests::remote(root.path(), "");
        let local = new(&sessions).await;
        let diff = Diff {
            base: Base::Head,
            extra: Default::default(),
        };
        let subscribe = || bounded(local.subscribe_files(diff.clone()));
        let (_, mut first) = subscribe().await.unwrap();
        let (_, mut second) = subscribe().await.unwrap();
        connector.serving.served();
        connector.serving.calls.holding.store(true, SeqCst);
        std::fs::write(root.path().join("a"), "a").unwrap();
        let store = local.session().store();
        let root_agent = local.session().root_agent().clone();
        store.append(root_agent, saved("/w/a")).await.unwrap();
        let first = tokio::spawn(async move { first.recv().await });
        let second = tokio::spawn(async move { second.recv().await });
        bounded(connector.serving.calls.entered.notified()).await;
        let read = ReadFile {
            path: text(root.path().join("a")),
            from: ReadFrom::Start,
            limit: Bounded::new::<10>(),
        };
        let person = tokio::spawn({
            let viewer = Viewer::Local(local.clone());
            async move { viewer.call(read).await }
        });
        bounded(connector.serving.calls.entered.notified()).await;
        connector.serving.calls.holding.store(false, SeqCst);
        connector.serving.calls.permits.add_permits(2);
        let read = bounded(person).await.unwrap().unwrap().unwrap();
        assert_eq!(read.bytes.as_slice(), b"a");
        for pushed in [first, second] {
            let pushed = bounded(pushed).await.unwrap().unwrap();
            assert!(matches!(&pushed, FilesPush::Changed { files, .. } if files.len() == 1));
        }
        let served = connector.serving.served();
        assert_eq!(served.iter().filter(|op| *op == "Diff").count(), 1);
        local.session().shutdown().await.unwrap();
    }

    /// A subscription whose read the session's closing cuts short ends as the session
    /// closed, pushing nothing of the read.
    #[tokio::test]
    async fn a_subscription_read_cut_short_by_a_close_ends_with_the_session() {
        use std::sync::atomic::Ordering::SeqCst;
        let root = tempfile::tempdir().unwrap();
        let (sessions, connector, _kept) = crate::display::local::tests::remote(root.path(), "");
        let local = new(&sessions).await;
        let diff = Diff {
            base: Base::Head,
            extra: Default::default(),
        };
        let (_, mut subscription) = bounded(local.subscribe_files(diff)).await.unwrap();
        connector.serving.calls.holding.store(true, SeqCst);
        let store = local.session().store();
        let root_agent = local.session().root_agent().clone();
        store.append(root_agent, saved("/w/a")).await.unwrap();
        let reading = tokio::spawn(async move { subscription.recv().await });
        bounded(connector.serving.calls.entered.notified()).await;
        bounded(crate::display::local::tests::close(&local)).await;
        let ended = bounded(reading).await.unwrap();
        assert!(matches!(ended, Err(Missed::Closed(_))), "{ended:?}");
        connector.serving.calls.permits.add_permits(1);
    }

    /// A subscription reads the workspace again when a job that wrote files ends and when
    /// a command ends, whose writes nothing declares: a script's write and its command
    /// each push the file it made.
    #[tokio::test]
    async fn a_write_job_and_a_command_each_push_what_they_made() {
        use skyhook_display::StartScript;
        let root = tempfile::tempdir().unwrap();
        repository(root.path());
        let sessions = sessions(root.path());
        let local = new(&sessions).await;
        let viewer = Viewer::Local(local.clone());
        let diff = Diff {
            base: Base::Head,
            extra: Default::default(),
        };
        let allow = skyhook_display::SetApprovals {
            mode: skyhook_display::interaction::ApprovalMode::Allow,
        };
        bounded(viewer.call(allow)).await.unwrap();
        let (_, mut subscription) = bounded(viewer.subscribe_files(diff)).await.unwrap();
        let path = |name: &str| text(root.path().join(name));
        for (source, made) in [
            (
                "await tool.write({path: 'written', content: 'w'});",
                "written",
            ),
            (
                "await tool.exec({command: 'echo c > commanded'});",
                "commanded",
            ),
        ] {
            let source = source.to_owned();
            bounded(viewer.call(StartScript { source })).await.unwrap();
            let pushed = bounded(subscription.recv()).await.unwrap();
            let FilesPush::Changed { files, .. } = &pushed else {
                panic!("{pushed:?}");
            };
            let changed: Vec<_> = files.iter().map(|file| &file.path).collect();
            assert_eq!(changed, [&path(made)]);
        }
        local.session().shutdown().await.unwrap();
    }

    /// What moves a subscription to read again: a change of files the session journals,
    /// whoever made it, and a turn completed; nothing else the session tells.
    #[test]
    fn changes_and_completed_turns_move_a_subscription() {
        use skyhook_display::identity::{AgentId, SessionId};
        use skyhook_display::session::{EventRecord, RecordSeq, RuntimeEvent};
        let agent = AgentId::root(SessionId::from_bytes([1; 16]));
        let record = |event| {
            RuntimeEvent::Record(std::sync::Arc::new(EventRecord {
                sequence: RecordSeq::new(1),
                timestamp_millis: 0,
                agent: agent.clone(),
                event,
            }))
        };
        let host = |target| SessionEvent::FilesChanged {
            by: ChangeAuthor::Host,
            target,
            changes: Vec::new(),
        };
        let moves = [
            (record(saved("/w/a")), true),
            (record(host(skyhook_config::target::TargetRef::Root)), true),
            (record(host("other".parse().unwrap())), false),
            (
                RuntimeEvent::TurnCompleted {
                    agent: agent.clone(),
                },
                true,
            ),
            (record(SessionEvent::AgentCompleted), false),
            (RuntimeEvent::Viewers(2), false),
        ];
        for (event, moves) in moves {
            assert_eq!(super::changes_files(&event), moves, "{event:?}");
        }
    }

    /// A read the root leaves unanswered answers every subscription behind it, whatever its
    /// diff: subscriptions of three diffs, and one made once it failed, are each answered
    /// why by the one read, which alone asked the root.
    #[tokio::test]
    async fn a_read_the_root_leaves_unanswered_answers_every_subscription_behind_it() {
        use std::sync::atomic::Ordering::SeqCst;
        let root = tempfile::tempdir().unwrap();
        let (sessions, connector, _kept) = crate::display::local::tests::remote(root.path(), "");
        let local = new(&sessions).await;
        let diff = |base, lines: u64| Diff {
            base,
            extra: [(TargetPath::new("/w/a"), Bounded::try_from(lines).unwrap())].into(),
        };
        let diffs = [
            diff(Base::Head, 100),
            diff(Base::Session, 100),
            diff(Base::Head, 5),
        ];
        let mut subscriptions = Vec::new();
        for diff in diffs {
            subscriptions.push(bounded(local.subscribe_files(diff)).await.unwrap());
        }
        connector.serving.served();
        connector.serving.calls.holding.store(true, SeqCst);
        let store = local.session().store();
        store
            .append(local.session().root_agent().clone(), saved("/w/a"))
            .await
            .unwrap();
        let reads = subscriptions
            .iter_mut()
            .map(|(_, subscription)| subscription.recv());
        let cut = async {
            connector.serving.calls.entered.notified().await;
            connector.serving.cut();
            connector.serving.calls.holding.store(false, SeqCst);
            connector.serving.calls.permits.add_permits(1);
        };
        let (pushed, ()) =
            bounded(async { tokio::join!(futures_util::future::join_all(reads), cut) }).await;
        let joined = bounded(local.subscribe_files(diff(Base::Head, 7))).await;
        let joined = joined.map(drop).unwrap_err();
        for push in pushed {
            assert_eq!(push.unwrap(), FilesPush::Unanswered(joined.clone()));
        }
        let served = connector.serving.served();
        assert_eq!(served.iter().filter(|op| *op == "Diff").count(), 1);

        // The root answers again, identically: this still clears the failure.
        store
            .append(local.session().root_agent().clone(), saved("/w/a"))
            .await
            .unwrap();
        let (first, mut subscription) = subscriptions.pop().unwrap();
        assert_eq!(
            bounded(subscription.recv()).await.unwrap(),
            FilesPush::Afresh(first)
        );
        local.session().shutdown().await.unwrap();
    }

    /// A subscription reads as of every change it took, those that arrived while another's
    /// read ran among them, and as of the session's latest once it missed some: either way
    /// it reads again rather than take an answer older than its changes.
    #[tokio::test]
    async fn a_subscription_reads_as_of_every_change_it_took_or_missed() {
        use std::sync::atomic::Ordering::SeqCst;
        let root = tempfile::tempdir().unwrap();
        repository(root.path());
        let (sessions, connector, _kept) = crate::display::local::tests::remote(root.path(), "");
        let local = new(&sessions).await;
        let diff = Diff {
            base: Base::Head,
            extra: Default::default(),
        };
        let (_, mut taking) = bounded(local.subscribe_files(diff.clone())).await.unwrap();
        let (_, mut reading) = bounded(local.subscribe_files(diff)).await.unwrap();
        let store = local.session().store().clone();
        let agent = local.session().root_agent().clone();
        let pushed = |push: FilesPush| match push {
            FilesPush::Changed { files, .. } => {
                let names = files
                    .iter()
                    .map(|file| file.path.as_str().rsplit('/').next());
                names
                    .map(|name| name.unwrap().to_owned())
                    .collect::<Vec<_>>()
            }
            push => panic!("{push:?}"),
        };
        // `reading` reads after a change; while its read is held, a second change arrives,
        // or more than `taking` is kept, and the file of what follows is written only once
        // that read has answered, so only a read after it shows the file.
        for (made, missed) in [("a", false), ("b", true)] {
            connector.serving.calls.holding.store(true, SeqCst);
            std::fs::write(root.path().join(made), made).unwrap();
            store.append(agent.clone(), saved(made)).await.unwrap();
            let held = tokio::spawn(async move {
                let pushed = reading.recv().await;
                (reading, pushed)
            });
            bounded(connector.serving.calls.entered.notified()).await;
            let later = format!("{made}2");
            match missed {
                false => drop(store.append(agent.clone(), saved(&later)).await.unwrap()),
                // More than the session keeps for a subscriber that takes none.
                true => (0..1100).for_each(|_| store.post(RuntimeEvent::Viewers(1))),
            }
            connector.serving.calls.holding.store(false, SeqCst);
            connector.serving.calls.permits.add_permits(1);
            let (back, first) = bounded(held).await.unwrap();
            reading = back;
            assert!(pushed(first.unwrap()).contains(&made.to_owned()));
            std::fs::write(root.path().join(&later), "later").unwrap();
            let taken = pushed(bounded(taking.recv()).await.unwrap());
            assert!(
                taken.contains(&later),
                "{taken:?} after {made}, missed: {missed}"
            );
        }
        local.session().shutdown().await.unwrap();
    }
}
