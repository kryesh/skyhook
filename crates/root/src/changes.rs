//! How a workspace differs from the `HEAD` of its repository, compared by this crate:
//! `HEAD` against the worktree directly, the index only vouching, by its stat data, for
//! files it shows unchanged since it last hashed them. Blob ids compare all the bytes,
//! including line endings.

use std::collections::BTreeMap;
use std::io::Read as _;
use std::ops::ControlFlow;
use std::path::Path;

use gix_hash::ObjectId;
use gix_index::entry::{Flags, Mode, Stat};
use gix_object::bstr::{BStr, BString, ByteSlice as _};
use skyhook_base::failure::Failure;
use skyhook_base::failure::{Operation, Subject};
use skyhook_worker::fs::{OpenFile, open_as_looked};

use crate::answer::{Mark, Part, Unread, Unreadable};
use crate::git::{Blob, LIMIT, Repository, Walked, Worktree, gone, walk};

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
    Read(Result<Vec<u8>, Unread>),
}

impl Side {
    /// What this side holds, reading only where the comparison hasn't already.
    pub(crate) fn read(
        self,
        repo: &Repository,
        path: &BStr,
        stopped: &dyn Fn() -> bool,
    ) -> Result<Vec<u8>, Unread> {
        match self {
            Self::Blob(id) => repo.blob(&id).map_err(Unread::Repository),
            Self::File => match checked_out(&repo.worktree, path, None, stopped)? {
                Some((_, Content::Bytes(bytes))) => Ok(bytes),
                Some((_, Content::Large { unread, .. })) => Err(unread),
                None => Ok(Vec::new()),
            },
            Self::Absent | Self::Commit => Ok(Vec::new()),
            Self::Read(read) => read,
        }
    }
}

/// Hand `each` the changes under each of `scopes`, paths the repository names, in path
/// order, until it breaks: each path once, however many scopes hold it, and each change
/// before the next is read, so only one file's content is held at a time. `index` is the
/// repository's, and `head` what `HEAD` holds under every scope, in path order. `stopped`
/// is asked between paths and as files are read. Whether `each` broke.
pub(crate) fn compare(
    repo: &Repository,
    index: &gix_index::State,
    head: &[(BString, Blob)],
    scopes: &[BString],
    stopped: &dyn Fn() -> bool,
    each: &mut dyn FnMut(Change) -> ControlFlow<()>,
) -> Result<ControlFlow<()>, Stopped> {
    for (path, candidate) in candidates(repo, index, head, scopes, stopped)? {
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
fn candidates(
    repo: &Repository,
    index: &gix_index::State,
    head: &[(BString, Blob)],
    scopes: &[BString],
    stopped: &dyn Fn() -> bool,
) -> Result<BTreeMap<BString, Candidate>, Stopped> {
    let worktree = &repo.worktree;
    let mut found = BTreeMap::new();
    for scope in scopes {
        let scope = scope.as_bstr();
        let start = head.partition_point(|(path, _)| path.as_bstr() < scope);
        let head: BTreeMap<&BStr, Blob> = (head[start..].iter())
            .take_while(|(path, _)| path.starts_with(scope))
            .filter(|(path, _)| within(path.as_ref(), scope))
            .map(|(path, blob)| (path.as_bstr(), *blob))
            .collect();
        let entries = index.prefixed_entries(scope).unwrap_or_default();
        for (at, entry) in entries.iter().enumerate() {
            let path = entry.path(index);
            if !within(path, scope) || entry.flags.contains(Flags::SKIP_WORKTREE) {
                continue;
            }
            // A sparse index's directory holds what `HEAD` holds there, unchecked out.
            if entry.mode == Mode::DIR {
                continue;
            }
            if worktree.file(path).is_none() {
                continue;
            }
            // A conflicted path has entries at several stages: it is compared once, as the
            // worktree holds it.
            let conflicted = entry.stage_raw() != 0;
            if conflicted && at > 0 && entries[at - 1].path(index) == path {
                continue;
            }
            if stopped() {
                return Err(Stopped);
            }
            let now = match (worktree.lookup(path), conflicted) {
                (Some(full), true) => probe(&full, None),
                (Some(full), false) => tracked(worktree, index, entry, &full),
                (None, _) => Now::Absent,
            };
            let head = head.get(path).copied();
            found.insert(path.to_owned(), Candidate::Tracked { head, now });
        }
        for (path, blob) in &head {
            if found.contains_key(*path) || index.entry_by_path(path).is_some() {
                continue;
            }
            if worktree.file(path).is_none() {
                continue;
            }
            if stopped() {
                return Err(Stopped);
            }
            let now = match (blob.mode == Mode::COMMIT, worktree.lookup(path)) {
                (true, _) | (false, None) => Now::Absent,
                (false, Some(full)) => probe(&full, None),
            };
            let head = Some(*blob);
            found.insert((*path).to_owned(), Candidate::Tracked { head, now });
        }
    }
    for (path, repository) in untracked(repo, scopes, stopped)? {
        if !found.contains_key(&path) && index.entry_by_path(path.as_ref()).is_none() {
            found.insert(path, Candidate::Untracked { repository });
        }
    }
    found.retain(|_, candidate| !candidate.unchanged(worktree.filemode));
    Ok(found)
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
    /// Whether the index's stat data alone shows the worktree holding what `HEAD` does.
    fn unchanged(&self, filemode: bool) -> bool {
        match self {
            Self::Tracked {
                head: None,
                now: Now::Absent,
            } => true,
            Self::Tracked {
                head: Some(head),
                now: Now::Indexed(now),
            } => head.matches(*now, filemode),
            _ => false,
        }
    }

    /// The change this is, reading what deciding it needs: none when the worktree holds
    /// what `HEAD` does.
    fn settle(
        self,
        repo: &Repository,
        path: BString,
        stopped: &dyn Fn() -> bool,
    ) -> Option<Change> {
        let change = |mark, before, after| {
            let path = path.clone();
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
                return change(Mark::Untracked, Side::Absent, Side::Commit);
            }
            Self::Untracked { repository: false } => {
                return change(Mark::Untracked, Side::Absent, Side::File);
            }
            Self::Tracked { head, now } => (head, now),
        };
        let Some(head) = head else {
            return match now {
                Now::Absent => None,
                Now::Indexed(now) => change(Mark::Added, Side::Absent, held(now)),
                Now::Present(_) => change(Mark::Added, Side::Absent, Side::File),
            };
        };
        let (now, after) = match now {
            Now::Absent => return change(Mark::Deleted, held(head), Side::Absent),
            Now::Indexed(now) => (now, held(now)),
            Now::Present(mode) => match compared(&repo.worktree, path.as_ref(), mode, stopped) {
                Ok(Some(found)) => found,
                Ok(None) => return change(Mark::Deleted, held(head), Side::Absent),
                Err(unread) => {
                    return change(Mark::Modified, held(head), Side::Read(Err(unread)));
                }
            },
        };
        if head.matches(now, repo.worktree.filemode) {
            return None;
        }
        change(Mark::Modified, held(head), after)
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
    Bytes(Vec<u8>),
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
    let (id, bytes) = match content {
        Content::Bytes(bytes) => (worktree.id_of(&bytes), Ok(bytes)),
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
    Ok(Some((Blob { id, mode }, Side::Read(bytes))))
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
        return Ok(Some((Mode::SYMLINK, Content::Bytes(target))));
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
    let length = file.metadata().map_err(failed)?.len();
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
    Ok(Some((mode, Content::Bytes(bytes))))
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

/// What under any of `scopes` no ignore rule excludes, as one [`walk`] finds it, as the
/// repository names it, each nested repository marked.
fn untracked(
    repo: &Repository,
    scopes: &[BString],
    stopped: &dyn Fn() -> bool,
) -> Result<Vec<(BString, bool)>, Stopped> {
    let (worktree, mut found) = (&repo.worktree, Vec::new());
    let full: Vec<_> = (scopes.iter())
        .filter_map(|scope| worktree.lookup(scope.as_ref()))
        .collect();
    if full.is_empty() {
        return Ok(found);
    }
    for walked in walk(full, Some(repo)) {
        if stopped() {
            return Err(Stopped);
        }
        let (path, repository) = match walked {
            Walked::File(path) => (path, false),
            Walked::Repository(path) => (path, true),
        };
        found.extend(worktree.relative(&path).map(|named| (named, repository)));
    }
    Ok(found)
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
            let head = [("file".into(), Blob { id, mode })];
            let mut marks = Vec::new();
            let _ = compare(
                &repo,
                &index,
                &head,
                &["".into()],
                &|| false,
                &mut |change| {
                    marks.push(change.mark);
                    ControlFlow::Continue(())
                },
            )
            .unwrap();
            let expected = if changed {
                vec![Mark::Modified]
            } else {
                Vec::new()
            };
            assert_eq!(marks, expected, "{was:?} against {is:?} as {mode:?}");
        }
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
        let found = candidates(&repo, &index, &[], &["".into()], &|| false).unwrap();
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
        let found = candidates(&repo, &index, &[], &["".into()], &|| false).unwrap();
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
        let (mode, Content::Bytes(bytes)) = read("link").unwrap() else {
            panic!("a link holds its target");
        };
        let target = outside.path().join("secret");
        assert_eq!(bytes, target.to_str().unwrap().as_bytes());
        assert_eq!(mode, Mode::SYMLINK);
    }
}
