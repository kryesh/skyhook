//! How a workspace differs from the `HEAD` of its repository, compared by this crate:
//! `HEAD` against the worktree directly, the index only vouching, by its stat data, for
//! files it shows unchanged since it last hashed them. Blob ids compare all the bytes,
//! including line endings.

use std::collections::BTreeMap;
use std::io::Read as _;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};

use gix_hash::ObjectId;
use gix_index::entry::{Flags, Mode, Stat};
use gix_object::bstr::{BStr, BString, ByteSlice as _};
use skyhook_base::failure::{Failure, Operation, Subject};
use skyhook_base::workspace::{Mark, Part, Unread, Unreadable};
use skyhook_worker::fs::{OpenFile, open_as_looked};

use crate::git::{Blob, Head, LIMIT, Repository, Walked, Worktree, gone, walk};

/// A path the comparison found changed, with what each side holds there.
pub(crate) struct Change {
    pub(crate) path: BString,
    pub(crate) mark: Mark,
    pub(crate) before: Side,
    pub(crate) after: Side,
}

/// What one side of a change holds, read at most once.
pub(crate) enum Side {
    Absent,
    /// A submodule's commit, which holds no content here.
    Commit,
    /// A blob of the repository, not read yet.
    Blob(ObjectId),
    /// A worktree file or link, not read yet.
    File,
    Read(Result<Data, Unread>),
}

/// Only a regular file's bytes can be compared with an editor read. A link
/// names its destination and Git can normalize the bytes of an indexed blob.
pub(crate) enum Data {
    File(Vec<u8>),
    Git(Vec<u8>),
}

impl Data {
    pub(crate) fn bytes(&self) -> &[u8] {
        match self {
            Self::File(bytes) | Self::Git(bytes) => bytes,
        }
    }
}

impl Side {
    /// What this side holds, reading only where the comparison hasn't already.
    pub(crate) fn read(
        self,
        repo: &Repository,
        path: &BStr,
        stopped: &dyn Fn() -> bool,
    ) -> Result<Data, Unread> {
        match self {
            Self::Blob(id) => repo.blob(&id).map(Data::Git).map_err(Unread::Repository),
            Self::File => match checked_out(&repo.worktree, path, None, stopped)? {
                Some((_, Content::Bytes(data))) => Ok(data),
                Some((_, Content::Large { unread, .. })) => Err(unread),
                None => Ok(Data::Git(Vec::new())),
            },
            Self::Absent | Self::Commit => Ok(Data::Git(Vec::new())),
            Self::Read(read) => read,
        }
    }
}

/// Paths still to compare after checking the index, in repository path order.
pub(crate) struct Candidates(BTreeMap<BString, Candidate>);

impl Candidates {
    pub(crate) fn paths(&self) -> impl Iterator<Item = &BStr> {
        self.0.keys().map(|path| path.as_bstr())
    }

    /// Hand `each` the changes until it breaks, one before the next is read, so only
    /// one file's content is held at a time. `stopped` is asked between paths and as
    /// files are read. Whether `each` broke.
    pub(crate) fn compare(
        self,
        repo: &Repository,
        stopped: &dyn Fn() -> bool,
        each: &mut dyn FnMut(Change) -> ControlFlow<()>,
    ) -> Result<ControlFlow<()>, Stopped> {
        for (path, candidate) in self.0 {
            if stopped() {
                return Err(Stopped);
            }
            if let Some(change) = candidate.settle(repo, path, stopped)
                && each(change).is_break()
            {
                return Ok(ControlFlow::Break(()));
            }
        }
        Ok(ControlFlow::Continue(()))
    }
}

/// A comparison nobody waits for any more.
#[derive(Debug)]
pub(crate) struct Stopped;

/// A path the worktree may hold otherwise than `HEAD` does.
#[derive(Debug, PartialEq, Eq)]
enum Candidate {
    /// A path `HEAD` or the index names: what `HEAD` holds there, and the worktree.
    Tracked { head: Option<Blob>, now: Now },
    /// A file or link that neither names and no ignore rule excludes, or a repository
    /// nested in the worktree.
    Untracked { repository: bool },
}

/// What the worktree holds at a tracked path, as far as the comparison has looked.
#[derive(Debug, PartialEq, Eq)]
enum Now {
    Absent,
    /// The index's blob, which the worktree still holds as far as the index's stat data
    /// shows or the index assumes; or a submodule's commit.
    Indexed(Blob),
    /// A file or link, to be read to know what it holds; one the index names is checked
    /// out as `mode`.
    Present(Option<Mode>),
}

/// Whether `path` is `scope` or below it.
fn within(path: &BStr, scope: &BStr) -> bool {
    scope.is_empty()
        || path == scope
        || (path.starts_with(scope) && path.get(scope.len()) == Some(&b'/'))
}

/// What may differ under any of `scopes`, by path, each path once. A name the index or
/// `HEAD` holds that is no worktree path is no candidate: nothing at the path it would reach
/// is looked at.
pub(crate) fn candidates(
    repo: &Repository,
    index: &gix_index::State,
    head: &Head,
    scopes: &[BString],
    stopped: &dyn Fn() -> bool,
) -> Result<Candidates, Stopped> {
    let worktree = &repo.worktree;
    let mut found = BTreeMap::new();
    let mut full = PathBuf::new();
    let mut consider = |path: &BStr, head: Option<Blob>, entry: Option<&gix_index::Entry>| {
        if entry.is_some_and(|e| e.flags.contains(Flags::SKIP_WORKTREE) || e.mode == Mode::DIR) {
            return Ok(());
        }
        let Some(full) = worktree.file_in(path, &mut full) else {
            return Ok(());
        };
        if stopped() {
            return Err(Stopped);
        }
        let now = match entry {
            _ if !worktree.reachable(full) => Now::Absent,
            Some(entry) if entry.stage_raw() == 0 => tracked(worktree, index, entry, full),
            None if head.is_some_and(|blob| blob.mode == Mode::COMMIT) => Now::Absent,
            _ => probe(full, None),
        };
        // A conflict can lack an ours stage, so the walk cannot rely on
        // entry_by_path to suppress it, even if no file is checked out there.
        let unchanged = match (&head, &now) {
            (None, Now::Absent) => entry.is_none_or(|e| e.stage_raw() == 0),
            (Some(head), Now::Indexed(now)) => head.matches(*now, worktree.filemode),
            _ => false,
        };
        if !unchanged {
            found.insert(path.to_owned(), Candidate::Tracked { head, now });
        }
        Ok(())
    };
    for scope in scopes {
        tracked_paths(index, head, scope.as_ref(), &mut consider)?;
    }
    let full: Vec<_> = (scopes.iter())
        .filter_map(|scope| worktree.lookup(scope.as_ref()))
        .collect();
    if full.is_empty() {
        return Ok(Candidates(found));
    }
    for walked in walk(full, Some(repo)) {
        if stopped() {
            return Err(Stopped);
        }
        let (path, repository) = match walked {
            Walked::File(path) => (path, false),
            Walked::Repository(path) => (path, true),
        };
        if let Some(path) = worktree.relative(&path)
            && index.entry_by_path(&path).is_none()
            && !found.contains_key(path.as_ref())
        {
            found.insert(path.into_owned(), Candidate::Untracked { repository });
        }
    }
    Ok(Candidates(found))
}

/// Merge the ordered paths in `scope`, matching the index to HEAD before checking
/// the worktree. Only a subtree needs its prefix restored, in one shared buffer.
fn tracked_paths(
    index: &gix_index::State,
    head: &Head,
    scope: &BStr,
    consider: &mut impl FnMut(&BStr, Option<Blob>, Option<&gix_index::Entry>) -> Result<(), Stopped>,
) -> Result<(), Stopped> {
    let mut named = head.prefix.clone();
    // Compare a conflict once, trusting none of its adjacent stages.
    let entries = index.prefixed_entries(scope).unwrap_or_default();
    let mut entries = entries
        .chunk_by(|a, b| a.path(index) == b.path(index))
        .map(|stages| &stages[0])
        .filter(|entry| within(entry.path(index), scope))
        .peekable();
    let relative = scope
        .strip_prefix(head.prefix.as_slice())
        .unwrap_or_default()
        .as_bstr();
    let tree = &head.state;
    let held = tree.prefixed_entries(relative).unwrap_or_default();
    for same in held.chunk_by(|a, b| a.path(tree) == b.path(tree)) {
        let blob = same.last().unwrap();
        let mut path = blob.path(tree);
        if !head.prefix.is_empty() {
            named.truncate(head.prefix.len());
            named.extend_from_slice(path);
            path = named.as_bstr();
        }
        if !within(path, scope) {
            continue;
        }
        while let Some(entry) = entries.next_if(|e| e.path(index) < path) {
            consider(entry.path(index), None, Some(entry))?;
        }
        let entry = entries.next_if(|e| e.path(index) == path);
        let blob = Blob {
            id: blob.id,
            mode: blob.mode,
        };
        consider(path, Some(blob), entry)?;
    }
    for entry in entries {
        consider(entry.path(index), None, Some(entry))?;
    }
    Ok(())
}

/// What the worktree holds at `full`, the file of the index's `entry`: the index's own
/// blob when the entry's stat data shows it unchanged and not changed in the second the
/// index was written, or the index trusts it to be.
fn tracked(
    worktree: &Worktree,
    index: &gix_index::State,
    entry: &gix_index::Entry,
    full: &Path,
) -> Now {
    let indexed = Blob {
        id: entry.id,
        mode: entry.mode,
    };
    if entry.mode == Mode::COMMIT || entry.flags.contains(Flags::ASSUME_VALID) {
        return Now::Indexed(indexed);
    }
    let Ok(metadata) = gix_index::fs::Metadata::from_path_no_follow(full) else {
        return probe(full, Some(entry.mode));
    };
    let options = gix_index::entry::stat::Options::default();
    let kind = (entry.mode == Mode::SYMLINK) == metadata.is_symlink() && !metadata.is_dir();
    let executable = !worktree.filemode
        || entry.mode == Mode::SYMLINK
        || (entry.mode == Mode::FILE_EXECUTABLE) == metadata.is_executable();
    let fresh = !entry.flags.contains(Flags::INTENT_TO_ADD)
        && kind
        && executable
        && Stat::from_fs(&metadata).is_ok_and(|stat| entry.stat.matches(&stat, options))
        && !entry.stat.is_racy(index.timestamp(), options);
    match fresh {
        true => Now::Indexed(indexed),
        false => probe(full, Some(entry.mode)),
    }
}

/// Whether the worktree holds a file or link at `full`, which the index names checked out
/// as `mode`, if it names it.
fn probe(full: &Path, mode: Option<Mode>) -> Now {
    match std::fs::symlink_metadata(full) {
        Ok(found) if found.is_file() || found.is_symlink() => Now::Present(mode),
        // A directory or a special file where a file was is no file of the repository's.
        Ok(_) => Now::Absent,
        Err(error) if gone(&error) => Now::Absent,
        // Read to find out: a failure to is shown on the change.
        Err(_) => Now::Present(mode),
    }
}

impl Candidate {
    /// The change this is, reading what deciding it needs: none when the worktree holds
    /// what `HEAD` does.
    fn settle(
        self,
        repo: &Repository,
        path: BString,
        stopped: &dyn Fn() -> bool,
    ) -> Option<Change> {
        let change = |path, mark, before, after| {
            Some(Change {
                path,
                mark,
                before,
                after,
            })
        };
        let held = |blob: Blob| match blob.mode == Mode::COMMIT {
            true => Side::Commit,
            false => Side::Blob(blob.id),
        };
        let (head, now) = match self {
            Self::Untracked { repository: true } => {
                return change(path, Mark::Untracked, Side::Absent, Side::Commit);
            }
            Self::Untracked { repository: false } => {
                return change(path, Mark::Untracked, Side::Absent, Side::File);
            }
            Self::Tracked { head, now } => (head, now),
        };
        let Some(head) = head else {
            return match now {
                Now::Absent => None,
                Now::Indexed(now) => change(path, Mark::Added, Side::Absent, held(now)),
                Now::Present(_) => change(path, Mark::Added, Side::Absent, Side::File),
            };
        };
        let (now, after) = match now {
            Now::Absent => return change(path, Mark::Deleted, held(head), Side::Absent),
            Now::Indexed(now) => (now, held(now)),
            Now::Present(mode) => match compared(&repo.worktree, path.as_ref(), mode, stopped) {
                Ok(Some(found)) => found,
                Ok(None) => return change(path, Mark::Deleted, held(head), Side::Absent),
                Err(unread) => {
                    return change(path, Mark::Modified, held(head), Side::Read(Err(unread)));
                }
            },
        };
        if head.matches(now, repo.worktree.filemode) {
            return None;
        }
        change(path, Mark::Modified, held(head), after)
    }
}

impl Blob {
    /// Identical bytes and kind; an executable bit counts only under `filemode`.
    fn matches(self, other: Self, filemode: bool) -> bool {
        let file = |mode| matches!(mode, Mode::FILE | Mode::FILE_EXECUTABLE);
        self.id == other.id
            && (self.mode == other.mode || (!filemode && file(self.mode) && file(other.mode)))
    }
}

/// The bytes to diff, or an oversized file still open for comparison to `HEAD`.
enum Content {
    Bytes(Data),
    Large {
        file: OpenFile,
        length: u64,
        unread: Unread,
    },
}

/// Only a file with a counterpart in `HEAD` needs a blob id. A diff of a new
/// file takes its bytes directly and never streams an oversized file.
fn compared(
    worktree: &Worktree,
    path: &BStr,
    mode: Option<Mode>,
    stopped: &dyn Fn() -> bool,
) -> Result<Option<(Blob, Side)>, Unread> {
    let Some((mode, content)) = checked_out(worktree, path, mode, stopped)? else {
        return Ok(None);
    };
    let (id, data) = match content {
        Content::Bytes(data) => (worktree.id_of(data.bytes()), Ok(data)),
        Content::Large {
            file,
            length,
            unread,
        } => {
            let mut read = Stopping {
                read: &*file,
                stopped,
            };
            (worktree.id_streamed(&mut read, length), Err(unread))
        }
    };
    let id = id.map_err(Unread::Repository)?;
    Ok(Some((Blob { id, mode }, Side::Read(data))))
}

/// A reader that fails once its request stops, as a read nobody waits for does.
struct Stopping<'a, R> {
    read: R,
    stopped: &'a dyn Fn() -> bool,
}

impl<R: std::io::Read> std::io::Read for Stopping<'_, R> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        if (self.stopped)() {
            return Err(std::io::ErrorKind::BrokenPipe.into());
        }
        self.read.read(buffer)
    }
}

/// The file or link the worktree holds at `name`, read once: none where there is none,
/// or where a link stands on the way to it or replaced it as it was opened, as Git sees
/// it, so nothing outside the worktree is read and no link is followed. `mode` is how the
/// index checks it out, where it names it: a link the repository keeps as a file holding
/// its target is still a link.
fn checked_out(
    worktree: &Worktree,
    name: &BStr,
    mode: Option<Mode>,
    stopped: &dyn Fn() -> bool,
) -> Result<Option<(Mode, Content)>, Unread> {
    let Some(full) = worktree.lookup(name) else {
        return Ok(None);
    };
    let failed = |error: std::io::Error| {
        let subject = Subject::path(full.to_string_lossy().as_ref());
        Unread::Workspace(Failure::at(Operation::Read, subject, error))
    };
    let found = match std::fs::symlink_metadata(&full) {
        Ok(found) => found,
        Err(error) if gone(&error) => return Ok(None),
        Err(error) => return Err(failed(error)),
    };
    if found.is_symlink() {
        let target = std::fs::read_link(&full).map_err(failed)?;
        let target = gix_path::into_bstr(target);
        let target = target.map_err(|e| Unread::Repository(Unreadable::at(Part::Index)(&e)));
        let target: Vec<u8> = target?.into_owned().into();
        return Ok(Some((Mode::SYMLINK, Content::Bytes(Data::Git(target)))));
    }
    let mode = match mode {
        Some(Mode::SYMLINK) if !worktree.symlinks => Mode::SYMLINK,
        _ if worktree.filemode && executable(&found) => Mode::FILE_EXECUTABLE,
        _ => Mode::FILE,
    };
    let unopened = |error: skyhook_worker::op::FsError| {
        let subject = Subject::path(full.to_string_lossy().as_ref());
        Unread::Workspace(Failure::at(Operation::Read, subject, error))
    };
    let Some(file) = open_as_looked(&full, &found, u64::MAX).map_err(unopened)? else {
        return Ok(None);
    };
    let length = file.opening_length();
    if length > LIMIT {
        let unread = unopened(skyhook_worker::op::FsError::TooLarge { limit: LIMIT });
        return Ok(Some((
            mode,
            Content::Large {
                file,
                length,
                unread,
            },
        )));
    }
    let read = Stopping {
        read: &*file,
        stopped,
    };
    let mut bytes = Vec::new();
    read.take(LIMIT).read_to_end(&mut bytes).map_err(failed)?;
    Ok(Some((mode, Content::Bytes(Data::File(bytes)))))
}

#[cfg(unix)]
fn executable(metadata: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    metadata.permissions().mode() & 0o100 != 0
}

#[cfg(not(unix))]
fn executable(_: &std::fs::Metadata) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> (Repository, tempfile::TempDir) {
        let top = tempfile::tempdir().unwrap();
        (crate::tests::repository(top.path()), top)
    }

    fn blob(bytes: &[u8], mode: Mode) -> Blob {
        let id = gix_object::compute_hash(gix_hash::Kind::Sha1, gix_object::Kind::Blob, bytes);
        Blob {
            id: id.unwrap(),
            mode,
        }
    }

    /// The comparison shared by the tree and diff reports changes to line endings alone.
    #[test]
    fn a_change_to_any_line_ending_or_mode_marks_the_file_modified() {
        use gix_object::Write as _;
        let (repo, top) = fixture();
        let objects = gix_odb::at(top.path().join(".git/objects"), repo.worktree.hash).unwrap();
        let index = gix_index::State::new(repo.worktree.hash);
        let cases: [(&[u8], &[u8], Mode, bool); 7] = [
            (b"one\ntwo\n", b"one\ntwo\n", Mode::FILE, false),
            (b"one\ntwo\n", b"one\r\ntwo\n", Mode::FILE, true),
            (b"one\ntwo\n", b"one\nthree\n", Mode::FILE, true),
            (b"one\ntwo\n", b"one\ntwo\n", Mode::FILE_EXECUTABLE, true),
            (b"one\ntwo\n", b"one\ntwo", Mode::FILE, true),
            (b"one\n", b"one\r", Mode::FILE, true),
            (b"one\0\n", b"one\0\r\n", Mode::FILE, true),
        ];
        for (was, is, mode, changed) in cases {
            std::fs::write(top.path().join("file"), is).unwrap();
            let id = objects.write_buf(gix_object::Kind::Blob, was).unwrap();
            let mut head = repo.head("".into()).unwrap();
            head.state.dangerously_push_entry(
                Stat::default(),
                id,
                Flags::empty(),
                mode,
                "file".into(),
            );
            let mut marks = Vec::new();
            let found = candidates(&repo, &index, &head, &["".into()], &|| false).unwrap();
            let _ = found
                .compare(&repo, &|| false, &mut |change| {
                    marks.push(change.mark);
                    ControlFlow::Continue(())
                })
                .unwrap();
            let expected = if changed {
                vec![Mark::Modified]
            } else {
                Vec::new()
            };
            assert_eq!(marks, expected, "{was:?} against {is:?} as {mode:?}");
        }
    }

    /// A conflict uses the worktree, even with no stage two and even where the index
    /// would vouch for the file. Sparse and skipped entries are not untracked. A file
    /// named only by HEAD is still tracked, even where a walk finds it too.
    #[test]
    fn overlapping_scopes_compare_each_path_once_in_byte_order() {
        use gix_index::entry::Stage;
        use gix_object::{Kind, Write as _};
        let (repo, top) = fixture();
        let objects = gix_odb::at(top.path().join(".git/objects"), repo.worktree.hash).unwrap();
        let id = objects.write_buf(Kind::Blob, b"original\n").unwrap();
        let mut tree = Vec::new();
        for name in [
            "conflict", "gone", "held", "held.txt", "kept", "skip", "sparse",
        ] {
            tree.extend_from_slice(format!("100644 {name}\0").as_bytes());
            tree.extend_from_slice(id.as_slice());
        }
        let inner = objects.write_buf(Kind::Tree, &tree).unwrap();
        let mut tree = [b"40000 dir\0".as_slice(), inner.as_slice()].concat();
        let commit = |tree: &[u8]| {
            let root = objects.write_buf(Kind::Tree, tree).unwrap();
            let commit = objects
                .write_buf(Kind::Commit, format!("tree {root}\n\nmsg\n").as_bytes())
                .unwrap();
            std::fs::write(top.path().join(".git/HEAD"), format!("{commit}\n")).unwrap();
        };
        commit(&tree);
        let dir = top.path().join("dir");
        std::fs::create_dir(&dir).unwrap();
        std::fs::create_dir_all(dir.join("nested/.git")).unwrap();
        let files = ["added", "conflict", "held", "kept", "skip", "sparse", "new"];
        for name in files {
            std::fs::write(dir.join(name), b"changed\n").unwrap();
        }
        let mut index = gix_index::State::new(repo.worktree.hash);
        for (path, flags, mode) in [
            ("dir/added", Flags::empty(), Mode::FILE),
            (
                "dir/conflict",
                Flags::from_stage(Stage::Base) | Flags::ASSUME_VALID,
                Mode::FILE,
            ),
            ("dir/conflict", Flags::from_stage(Stage::Theirs), Mode::FILE),
            ("dir/kept", Flags::ASSUME_VALID, Mode::FILE),
            ("dir/nested", Flags::from_stage(Stage::Theirs), Mode::COMMIT),
            ("dir/skip", Flags::SKIP_WORKTREE, Mode::FILE),
            ("dir/sparse", Flags::empty(), Mode::DIR),
        ] {
            index.dangerously_push_entry(Stat::default(), id, flags, mode, path.into());
        }
        let changes = |base: &str, scopes: &[&str]| {
            let head = repo.head(base.into()).unwrap();
            let scopes: Vec<_> = scopes.iter().copied().map(BString::from).collect();
            let found = candidates(&repo, &index, &head, &scopes, &|| false).unwrap();
            let mut changes = Vec::new();
            let _ = found
                .compare(&repo, &|| false, &mut |change| {
                    changes.push((change.path, change.mark));
                    ControlFlow::Continue(())
                })
                .unwrap();
            changes
        };
        let expected = [
            ("dir/added".into(), Mark::Added),
            ("dir/conflict".into(), Mark::Modified),
            ("dir/gone".into(), Mark::Deleted),
            ("dir/held".into(), Mark::Modified),
            ("dir/held.txt".into(), Mark::Deleted),
            ("dir/new".into(), Mark::Untracked),
        ];
        assert_eq!(
            changes("", &["dir/held", "dir", "dir/conflict", "dir"]),
            expected
        );
        assert_eq!(changes("dir", &["dir"]), expected);
        for base in ["", "dir", "dir/held"] {
            assert_eq!(changes(base, &["dir/held"]), expected[3..4]);
        }
        // A listing of dir need not read its sibling. A workspace HEAD must,
        // even if the diff will be limited to a file in dir.
        tree.extend_from_slice(b"40000 missing\0");
        tree.extend_from_slice(&[0x11; 20]);
        commit(&tree);
        assert_eq!(changes("dir", &["dir"]), expected);
        assert_eq!(repo.head("".into()).err().unwrap().part, Part::Head);
    }

    /// The index vouches for a file only while its stat data matches the file's and the
    /// file was not changed in the second the index was written; otherwise the file is
    /// read to know what it holds.
    #[test]
    fn the_index_vouches_only_for_a_fresh_file() {
        let (repo, _top) = fixture();
        let worktree = &repo.worktree;
        let written = |name: &str, when: std::time::SystemTime| {
            let file = worktree.top.join(name);
            std::fs::write(&file, "f\n").unwrap();
            let opened = std::fs::File::options().write(true).open(&file).unwrap();
            opened.set_modified(when).unwrap();
            let metadata = gix_index::fs::Metadata::from_path_no_follow(&file).unwrap();
            (file, Stat::from_fs(&metadata).unwrap())
        };
        let now = std::time::SystemTime::now();
        let indexed = blob(b"f\n", Mode::FILE);
        let entry = |(file, stat): (std::path::PathBuf, Stat)| {
            let mut index = gix_index::State::new(gix_hash::Kind::Sha1);
            let name = file.file_name().unwrap().to_str().unwrap().into();
            index.dangerously_push_entry(stat, indexed.id, Flags::empty(), Mode::FILE, name);
            (file, index)
        };
        let past = now - std::time::Duration::from_secs(1000);
        let fresh = entry(written("fresh", past));
        let (file, stat) = written("stale", past);
        let stale = entry((file, Stat { size: 99, ..stat }));
        let racy = entry(written("racy", now + std::time::Duration::from_secs(1000)));
        for ((file, index), vouched) in [(fresh, true), (stale, false), (racy, false)] {
            let found = tracked(worktree, &index, &index.entries()[0], &file);
            let expected = match vouched {
                true => Now::Indexed(indexed),
                false => Now::Present(Some(Mode::FILE)),
            };
            assert_eq!(found, expected);
        }
    }

    /// An index entry whose name is no worktree path, one that is absolute, climbs out
    /// with `..`, holds `.` or an empty component, or names `.git` in any case, is no
    /// candidate: the comparison looks at nothing it names, so it shows neither what an
    /// outside file holds nor whether one is there. The file a malformed name spells
    /// otherwise is untracked.
    #[test]
    fn an_index_entry_naming_no_worktree_path_is_left_out() {
        let (repo, top) = fixture();
        let outside = tempfile::tempdir().unwrap();
        let secret = outside.path().join("secret");
        std::fs::write(&secret, "secret\n").unwrap();
        let mut index = gix_index::State::new(gix_hash::Kind::Sha1);
        let away = outside.path().file_name().unwrap().to_str().unwrap();
        std::fs::create_dir(top.path().join("a")).unwrap();
        std::fs::write(top.path().join("a/b"), "b\n").unwrap();
        let names = [
            secret.to_str().unwrap().to_owned(),
            format!("../{away}/secret"),
            format!("a/../../{away}/secret"),
            "a/./b".to_owned(),
            "a//b".to_owned(),
            ".git/config".to_owned(),
            "a/.GIT/HEAD".to_owned(),
            "kept".to_owned(),
        ];
        let id = blob(b"secret\n", Mode::FILE).id;
        for name in &names {
            let stat = Stat::default();
            index.dangerously_push_entry(
                stat,
                id,
                Flags::empty(),
                Mode::FILE,
                name.as_str().into(),
            );
        }
        index.sort_entries();
        std::fs::write(top.path().join("kept"), "kept\n").unwrap();
        let head = repo.head("".into()).unwrap();
        let Candidates(found) = candidates(&repo, &index, &head, &["".into()], &|| false).unwrap();
        let now = Now::Present(Some(Mode::FILE));
        let kept = Candidate::Tracked { head: None, now };
        let spelled = Candidate::Untracked { repository: false };
        let expected = [("a/b".into(), spelled), ("kept".into(), kept)];
        assert_eq!(found.into_iter().collect::<Vec<_>>(), expected);
    }

    /// An index entry whose path passes through a link is absent, as Git sees it, wherever
    /// the link leads: to a file outside the worktree, to none, to a directory that may
    /// not be searched, or round in a loop. Nothing is looked up through the link, so
    /// nothing of what lies outside the worktree, nor any failure to look there, is told.
    #[cfg(unix)]
    #[test]
    fn an_index_entry_through_a_link_is_absent() {
        use std::os::unix::fs::{PermissionsExt as _, symlink};
        let (repo, _top) = fixture();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("there"), "there\n").unwrap();
        let locked = outside.path().join("locked");
        std::fs::create_dir(&locked).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let top = &repo.worktree.top;
        symlink(outside.path(), top.join("ln")).unwrap();
        symlink(&locked, top.join("closed")).unwrap();
        symlink(top.join("round"), top.join("round")).unwrap();
        let mut index = gix_index::State::new(gix_hash::Kind::Sha1);
        let id = blob(b"there\n", Mode::FILE).id;
        for name in ["ln/there", "ln/missing", "closed/x", "round/x"] {
            let (stat, flags) = (Stat::default(), Flags::empty());
            index.dangerously_push_entry(stat, id, flags, Mode::FILE, name.into());
        }
        index.sort_entries();
        let head = repo.head("".into()).unwrap();
        let Candidates(found) = candidates(&repo, &index, &head, &["".into()], &|| false).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
        let untracked = |name: &str| (name.into(), Candidate::Untracked { repository: false });
        let expected = [untracked("closed"), untracked("ln"), untracked("round")];
        assert_eq!(found.into_iter().collect::<Vec<_>>(), expected);
    }

    /// A worktree file is read only where no link stands on its path or in its place:
    /// one reached through a linked directory is not there, and a link holds its target.
    #[cfg(unix)]
    #[test]
    fn a_worktree_file_is_never_read_through_a_link() {
        let (repo, _top) = fixture();
        let worktree = &repo.worktree;
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret"), "secret\n").unwrap();
        std::os::unix::fs::symlink(outside.path(), worktree.top.join("dir")).unwrap();
        std::os::unix::fs::symlink(outside.path().join("secret"), worktree.top.join("link"))
            .unwrap();
        let read = |name: &str| checked_out(worktree, name.into(), None, &|| false).unwrap();
        assert!(read("dir/secret").is_none());
        let (mode, Content::Bytes(data)) = read("link").unwrap() else {
            panic!("a link holds its target");
        };
        let target = outside.path().join("secret");
        assert_eq!(data.bytes(), target.to_str().unwrap().as_bytes());
        assert_eq!(mode, Mode::SYMLINK);
    }
}
