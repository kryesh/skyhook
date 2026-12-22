//! The repository a workspace is in, read in this process: its layout keys, `HEAD`, the
//! index and objects, through gitoxide's readers, and its worktree's files as its ignore
//! rules leave them. Nothing the repository names is run, no lock is taken and nothing is
//! written.
//!
//! The repository is untrusted. Every file this module reads itself, the index among them,
//! is opened without blocking on a FIFO or device and read only up to a bound.

use std::io::Read as _;
use std::path::{Path, PathBuf};

use gix_hash::ObjectId;
use gix_index::entry::Mode;
use gix_object::bstr::{BStr, BString, ByteSlice as _};
use skyhook_base::workspace::{Part, Unreadable};
use skyhook_worker::fs::{open_regular_blocking, open_regular_with_metadata};

/// The most bytes one read of a repository or its workspace allocates: an object with
/// its delta chain, the index's extensions, the configuration, and a workspace file read
/// to compare or diff it. A larger file is streamed only to compare its id to `HEAD`.
pub const LIMIT: u64 = 16 << 20;

/// The most bytes of a file that only names another path: a `.git` file's `gitdir:` line
/// and a `commondir`, as Git bounds them.
const POINTER_BYTES: u64 = 64 * 1024;

/// The most bytes of an index read: a large repository's index runs to tens of MiB.
const INDEX_BYTES: u64 = 256 << 20;

/// How many references Git reads to resolve `HEAD`, `HEAD` among them.
const REFERENCE_READS: usize = 5;

/// A repository's worktree as a comparison reads it: its top, and the layout keys that
/// decide what a file there holds.
pub(crate) struct Worktree {
    /// Canonical, as the worker resolves paths.
    pub(crate) top: PathBuf,
    pub(crate) hash: gix_hash::Kind,
    /// Whether an executable bit, `core.filemode`, is part of what a file holds.
    pub(crate) filemode: bool,
    /// Whether a link is a link, `core.symlinks`, rather than a file holding its target.
    pub(crate) symlinks: bool,
    /// The directory [`lookup`](Self::lookup) last found to have no link on its way.
    checked: std::cell::RefCell<Option<PathBuf>>,
}

/// Whether `error` says nothing is there, or a file stands where a directory would be.
pub(crate) fn gone(error: &std::io::Error) -> bool {
    use std::io::ErrorKind;
    matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory)
}

/// A repository with a worktree, as its own configuration lays it out.
pub(crate) struct Repository {
    pub(crate) worktree: Worktree,
    git_dir: PathBuf,
    /// Where what linked worktrees share is kept: the git directory itself, or what its
    /// `commondir` names.
    common: PathBuf,
    objects: gix_odb::Handle,
    refs: gix_ref::file::Store,
    ignores: std::sync::OnceLock<Ignores>,
}

/// A worktree's ignore rules as Git reads them: the `.gitignore` of each directory from the
/// top down, then the repository's `info/exclude`; none above the top, nor a user's global
/// excludes, and no `.jj` below the top cuts off the rules above it, as the library's own
/// repository markers would. A directory's rules are read as the first path below it is
/// asked, and kept for as long as the repository's reading lasts, so whatever asks during
/// it reads each once.
#[derive(Clone)]
pub(crate) struct Ignores {
    top: std::sync::Arc<Path>,
    rules: std::sync::Arc<std::sync::Mutex<Option<ignore::IncrementalIgnore>>>,
}

impl Ignores {
    fn of(top: &Path, common: &Path) -> Self {
        let mut rules = ignore::WalkBuilder::new(top);
        rules
            .standard_filters(false)
            .git_ignore(true)
            .require_git(false)
            .current_dir(top);
        // An `info/exclude` that is not there, or cannot be read, excludes nothing.
        let _ = rules.add_ignore(common.join("info/exclude"));
        let rules = std::sync::Mutex::new(rules.build_matchers().pop());
        Self {
            top: top.into(),
            rules: rules.into(),
        }
    }

    /// Whether the rules exclude `path`, of the worktree, a directory where so told: what
    /// lies below an excluded directory is excluded too.
    pub(crate) fn ignored(&self, path: &Path, directory: bool) -> bool {
        let named = path.trim_prefix(&self.top);
        let mut rules = (self.rules.lock()).unwrap_or_else(std::sync::PoisonError::into_inner);
        (rules.as_mut()).is_some_and(|rules| rules.matched(named, directory).is_ignore())
    }
}

/// What `HEAD` or the index holds at a path: an object and how it is checked out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Blob {
    pub(crate) id: ObjectId,
    pub(crate) mode: Mode,
}

/// The tree below a workspace or listing, still in gitoxide's path storage. `prefix`
/// restores the repository name of an entry, including the separating slash.
pub(crate) struct Head {
    pub(crate) prefix: BString,
    pub(crate) state: gix_index::State,
}

impl Worktree {
    pub(crate) fn new(top: PathBuf, hash: gix_hash::Kind, filemode: bool, symlinks: bool) -> Self {
        let checked = Default::default();
        Self {
            top,
            hash,
            filemode,
            symlinks,
            checked,
        }
    }

    /// `path`, inside the worktree, as the repository names it: relative to its top,
    /// separated by `/`. None outside it, or when it is not text the repository can
    /// name.
    pub(crate) fn relative<'a>(&self, path: &'a Path) -> Option<std::borrow::Cow<'a, BStr>> {
        let below = path.strip_prefix(&self.top).ok()?;
        let named = gix_path::into_bstr(below).ok()?;
        Some(gix_path::to_unix_separators_on_windows(named))
    }

    /// The worktree's file that `name`, as the repository names a path, names: none for a
    /// name that is no path of the worktree, which no entry the repository holds may be.
    /// Each of its components is a plain name, neither `.`, `..`, a root nor `.git`, so it
    /// never reaches outside the worktree nor into the repository itself; the empty name is
    /// the worktree's top.
    pub(crate) fn file(&self, name: &BStr) -> Option<PathBuf> {
        let mut full = PathBuf::new();
        self.file_in(name, &mut full)?;
        Some(full)
    }

    /// As [`file`](Self::file), reusing `full` across entries.
    pub(crate) fn file_in<'a>(&self, name: &BStr, full: &'a mut PathBuf) -> Option<&'a Path> {
        full.clone_from(&self.top);
        if name.is_empty() {
            return Some(full);
        }
        let options = gix_validate::path::component::Options {
            protect_windows: cfg!(windows),
            ..Default::default()
        };
        let plain = (name.split(|byte| *byte == b'/'))
            .all(|part| gix_validate::path::component(part.as_bstr(), None, options).is_ok());
        let path = gix_path::from_bstr(name).ok().filter(|_| plain)?;
        full.push(path);
        Some(full)
    }

    /// Where the worktree holds `name`, a path the repository names, to look it up there:
    /// none where it is no worktree path, or where a link, anything but a directory, or
    /// anything that cannot be looked at stands on the way to it, so the entry is absent as
    /// Git sees it. Each directory on the way is looked at as itself from the worktree's
    /// top down, never through a link, so nothing outside the worktree is looked up. A
    /// final link is the entry itself. Each directory is looked at once while names come
    /// in order.
    pub(crate) fn lookup(&self, name: &BStr) -> Option<PathBuf> {
        let full = self.file(name)?;
        self.reachable(&full).then_some(full)
    }

    /// Whether a path from [`file`](Self::file) has only unlinked directories on its way.
    pub(crate) fn reachable(&self, full: &Path) -> bool {
        let Some(parent) = full.parent().filter(|_| full != self.top) else {
            return true;
        };
        let mut checked = self.checked.borrow_mut();
        if checked.as_deref() == Some(parent) {
            return true;
        }
        let from = checked
            .as_deref()
            .filter(|dir| parent.starts_with(dir))
            .unwrap_or(&self.top);
        let Ok(rest) = parent.strip_prefix(from) else {
            return false;
        };
        let mut at = from.to_owned();
        for part in rest.components() {
            at.push(part);
            if !skyhook_worker::fs::unlinked_directory(&at) {
                return false;
            }
        }
        *checked = Some(at);
        true
    }

    /// The id `bytes` have as a blob of this repository.
    pub(crate) fn id_of(&self, bytes: &[u8]) -> Result<ObjectId, Unreadable> {
        let id = gix_object::compute_hash(self.hash, gix_object::Kind::Blob, bytes);
        id.map_err(|e| Unreadable::at(Part::Object)(&e))
    }

    /// The id the `length` bytes `file` streams have as a blob of this repository.
    pub(crate) fn id_streamed(
        &self,
        file: &mut dyn std::io::Read,
        length: u64,
    ) -> Result<ObjectId, Unreadable> {
        // The read itself fails once the request stops: this flag is never set.
        let interrupted = std::sync::atomic::AtomicBool::new(false);
        let mut discard = gix_utils::progress::Discard;
        let kind = gix_object::Kind::Blob;
        let id = gix_object::compute_stream_hash(
            self.hash,
            kind,
            file,
            length,
            &mut discard,
            &interrupted,
        );
        id.map_err(|e| Unreadable::at(Part::Object)(&e))
    }
}

impl Repository {
    /// The repository `workspace` is in, found upwards from it as Git finds one, on the
    /// workspace's file system: none where it is in none, where the nearest `.git` is no
    /// repository, or where the repository has no worktree. A `.git` file's `gitdir:` and a
    /// `commondir` are followed, as linked worktrees and submodules need.
    pub(crate) fn open(workspace: &Path) -> Result<Option<Self>, Unreadable> {
        let failed = |e: &dyn std::fmt::Display| Unreadable::at(Part::Discovery)(e);
        let Some((top, git_dir)) = discover(workspace)? else {
            return Ok(None);
        };
        let top = skyhook_worker::fs::canonical(&top).map_err(|e| failed(&e))?;
        let common = match pointer(&git_dir.join("commondir"))? {
            Some(common) => {
                git_dir.join(gix_path::from_bstr(common.as_bstr()).map_err(|e| failed(&e))?)
            }
            None => git_dir.clone(),
        };
        if !std::fs::metadata(common.join("objects")).is_ok_and(|found| found.is_dir()) {
            return Ok(None);
        }
        let config = configuration(&common.join("config"))?;
        let hash = match config.string("extensions.objectFormat").as_deref() {
            None => gix_hash::Kind::Sha1,
            Some(format) => format
                .to_str()
                .ok()
                .and_then(|format| format.parse().ok())
                .ok_or_else(|| {
                    Unreadable::at(Part::Configuration)(&format_args!(
                        "unknown object format `{}`",
                        format.to_str_lossy()
                    ))
                })?,
        };
        let flag = |key: &str| {
            let set = config
                .boolean(key)
                .map_err(|e| Unreadable::at(Part::Configuration)(&e));
            set.map(|set| set.unwrap_or(true))
        };
        let (filemode, symlinks) = (flag("core.filemode")?, flag("core.symlinks")?);
        let refs = match common == git_dir {
            true => gix_ref::file::Store::at(git_dir.clone(), hash),
            false => {
                gix_ref::file::Store::for_linked_worktree(git_dir.clone(), common.clone(), hash)
            }
        };
        let options = gix_odb::store::init::Options {
            alloc_limit_bytes: Some(LIMIT as usize),
            ..Default::default()
        };
        let objects = gix_odb::at_opts(common.join("objects"), hash, None, options)
            .map_err(|e| Unreadable::at(Part::Object)(&e))?;
        let worktree = Worktree::new(top, hash, filemode, symlinks);
        Ok(Some(Self {
            worktree,
            git_dir,
            common,
            objects,
            refs,
            ignores: std::sync::OnceLock::new(),
        }))
    }

    /// Its worktree's ignore rules.
    pub(crate) fn ignores(&self) -> &Ignores {
        (self.ignores).get_or_init(|| Ignores::of(&self.worktree.top, &self.common))
    }

    /// What `HEAD` holds under `scope`, a path the repository names, in path order: all of
    /// its tree when the scope is empty, the entry of a file, or nothing while `HEAD` is
    /// unborn or holds nothing there. Only the trees on the way to the scope and below it
    /// are read.
    pub(crate) fn head(&self, scope: &BStr) -> Result<Head, Unreadable> {
        use gix_object::FindExt as _;
        use gix_ref::file::ReferenceExt as _;
        let failed = |e: &dyn std::fmt::Display| Unreadable::at(Part::Head)(e);
        let empty = || Head {
            prefix: BString::default(),
            state: gix_index::State::new(self.worktree.hash),
        };
        let mut name = BString::from("HEAD");
        let mut head = None;
        for _ in 0..REFERENCE_READS {
            let Some(found) = self.refs.try_find(name.as_bstr()).map_err(|e| failed(&e))? else {
                break;
            };
            match &found.target {
                gix_ref::Target::Symbolic(next) => name = next.as_bstr().to_owned(),
                gix_ref::Target::Object(_) => {
                    head = Some(found);
                    break;
                }
            }
        }
        // As Git does, `HEAD` is unborn where it names a branch that holds no commit yet, or
        // reaches none within its reads.
        let Some(mut head) = head else {
            return Ok(empty());
        };
        let commit = head.peel_to_id(&self.refs, &self.objects);
        let commit = commit.map_err(|e| failed(&e))?;
        let mut buffer = Vec::new();
        let commit = self.objects.find_commit_iter(&commit, &mut buffer);
        let root = commit.and_then(|mut commit| commit.tree_id());
        let root = root.map_err(|e| failed(&e))?;
        let (top, prefix) = match scope.is_empty() {
            true => (root, BString::default()),
            false => {
                let tree = self.objects.find_tree_iter(&root, &mut buffer);
                let tree = tree.map_err(|e| failed(&e))?;
                let mut lookup = Vec::new();
                let found = tree.lookup_entry(&self.objects, &mut lookup, scope.split_str("/"));
                let Some(found) = found.map_err(|e| failed(&e))? else {
                    return Ok(empty());
                };
                if !found.mode.is_tree() {
                    let mode = Mode::from_bits_truncate(found.mode.value() as u32);
                    let mut file = empty();
                    file.state.dangerously_push_entry(
                        Default::default(),
                        found.oid,
                        gix_index::entry::Flags::empty(),
                        mode,
                        scope,
                    );
                    return Ok(file);
                }
                let mut prefix = scope.to_owned();
                prefix.push(b'/');
                (found.oid, prefix)
            }
        };
        let validate = gix_validate::path::component::Options {
            protect_windows: cfg!(windows),
            ..Default::default()
        };
        let state = gix_index::State::from_tree(&top, &self.objects, validate);
        let mut state = state.map_err(|e| failed(&e))?;
        // Traversal takes tree entries in storage order, even for a malformed tree.
        if !state
            .entries()
            .is_sorted_by(|a, b| a.path(&state) <= b.path(&state))
        {
            state.sort_entries();
        }
        Ok(Head { prefix, state })
    }

    /// The index, or an empty one where there is none yet.
    pub(crate) fn index(&self) -> Result<gix_index::State, Unreadable> {
        let failed = |e: &dyn std::fmt::Display| Unreadable::at(Part::Index)(e);
        let path = self.git_dir.join("index");
        let (file, metadata) = match open_regular_with_metadata(&path, INDEX_BYTES) {
            Ok(file) => file,
            Err(skyhook_worker::op::FsError::Os(error))
                if error.kind == skyhook_base::failure::IoKind::NotFound =>
            {
                return Ok(gix_index::State::new(self.worktree.hash));
            }
            Err(error) => return Err(failed(&error)),
        };
        let written = metadata.modified().map_err(|e| failed(&e))?;
        let written = filetime::FileTime::from_system_time(written);
        let mut bytes = Vec::with_capacity(metadata.len().min(INDEX_BYTES) as usize);
        let read = (&*file).take(INDEX_BYTES).read_to_end(&mut bytes);
        read.map_err(|e| failed(&e))?;
        decoded(&bytes, written, self.worktree.hash)
    }

    /// The bytes of the blob `id`, at most [`LIMIT`] of them.
    pub(crate) fn blob(&self, id: &ObjectId) -> Result<Vec<u8>, Unreadable> {
        use gix_object::FindExt as _;
        let mut buffer = Vec::new();
        let found = self.objects.find_blob(id, &mut buffer);
        found.map_err(|e| Unreadable::at(Part::Object)(&e))?;
        Ok(buffer)
    }
}

/// The index `bytes` hold, written at `written`, its allocations bounded by what an index
/// may be read as: a split index, whose entries are in a shared index it names, is
/// refused, so no index names another to read. Its cached trees, which nothing here uses
/// and which gitoxide decodes recursively, are left out first.
fn decoded(
    bytes: &[u8],
    written: filetime::FileTime,
    hash: gix_hash::Kind,
) -> Result<gix_index::State, Unreadable> {
    let failed = |e: &dyn std::fmt::Display| Unreadable::at(Part::Index)(e);
    let options = gix_index::decode::Options {
        thread_limit: Some(1),
        alloc_limit_bytes: Some(INDEX_BYTES as usize),
        ..Default::default()
    };
    let bytes = untreed(bytes, hash).map_err(|e| failed(&e))?;
    let decoded = gix_index::State::from_bytes(&bytes, written, hash, options);
    let (state, _) = decoded.map_err(|e| failed(&e))?;
    if state.link().is_some() {
        return Err(failed(&"a split index, whose shared index is not read"));
    }
    state.verify_entries().map_err(|e| failed(&e))?;
    Ok(state)
}

/// The index `bytes` hold without their cached-tree (`TREE`) extension: the entries are
/// walked to find where the extensions begin, and every other extension is kept.
fn untreed(bytes: &[u8], hash: gix_hash::Kind) -> Result<std::borrow::Cow<'_, [u8]>, &'static str> {
    let truncated = "the index is truncated";
    let id = hash.len_in_bytes();
    let number = |at: usize| -> Result<u32, &'static str> {
        let field = bytes.get(at..at + 4).ok_or(truncated)?;
        Ok(u32::from_be_bytes(field.try_into().expect("four bytes")))
    };
    let (version, entries) = (number(4)?, number(8)?);
    let end = bytes.len().checked_sub(id).ok_or(truncated)?;
    // Each entry: its stat data, its id, its flags, an extended flags field in version 3
    // when flagged, then its path: NUL-terminated and padded to eight bytes before
    // version 4, prefix-compressed and unpadded in it.
    let mut at = 12;
    for _ in 0..entries {
        let start = at;
        at += 40 + id;
        let flags = bytes.get(at..at + 2).ok_or(truncated)?;
        at += 2;
        if version >= 3 && flags[0] & 0x40 != 0 {
            at += 2;
        }
        if version == 4 {
            while *bytes.get(at).ok_or(truncated)? & 0x80 != 0 {
                at += 1;
            }
            at += 1;
        }
        let path = bytes.get(at..end).ok_or(truncated)?;
        let length = path.iter().position(|&byte| byte == 0).ok_or(truncated)?;
        at = match version {
            4 => at + length + 1,
            _ => start + ((at - start + length + 8) & !7),
        };
    }
    let mut extension = at;
    while extension + 8 <= end {
        let size = number(extension + 4)? as usize;
        let next = (extension + 8)
            .checked_add(size)
            .filter(|&next| next <= end);
        let next = next.ok_or(truncated)?;
        if &bytes[extension..extension + 4] == b"TREE" {
            let kept = [&bytes[..extension], &bytes[next..]].concat();
            return Ok(std::borrow::Cow::Owned(kept));
        }
        extension = next;
    }
    Ok(std::borrow::Cow::Borrowed(bytes))
}

/// What [`walk`] finds.
pub(crate) enum Walked {
    /// A file or link, never followed.
    File(PathBuf),
    /// A repository nested in the worktree, listed as one entry.
    Repository(PathBuf),
}

/// What lies at or below any of `scopes`, each once, in no order. In `repo`'s worktree what
/// its ignore rules exclude is left out, as Git leaves it out: the `.gitignore` of each
/// directory from the worktree's top down, then the repository's `info/exclude`, so nothing
/// below an excluded directory is listed, however deep a scope. The files among the scopes
/// are matched against the rules on their ways, listing no directory, and the directories
/// among them are walked once, together, from the top. Below a scope the worktree's `.git`
/// is left out, and a repository nested in the worktree at or below a scope is one entry.
/// Without `repo` every file is listed.
pub(crate) fn walk(
    mut scopes: Vec<PathBuf>,
    repo: Option<&Repository>,
) -> impl Iterator<Item = Walked> + use<> {
    // Scopes below another are walked with it, so no two of these nest.
    scopes.sort();
    let mut kept: Vec<PathBuf> = Vec::new();
    for scope in scopes {
        if !kept.last().is_some_and(|above| scope.starts_with(above)) {
            kept.push(scope);
        }
    }
    let (nested, repositories) = std::sync::mpsc::channel();
    let (mut files, mut directories) = (Vec::new(), Vec::new());
    let walk = match repo {
        None => {
            let mut walk = ignore::WalkBuilder::from_iter(&kept);
            walk.standard_filters(false);
            Some(walk.build())
        }
        Some(repo) => {
            let (top, ignores) = (&repo.worktree.top, repo.ignores().clone());
            for scope in kept {
                match std::fs::symlink_metadata(&scope).map(|found| found.file_type()) {
                    Ok(kind) if kind.is_dir() => directories.push(scope),
                    Ok(kind) if kind.is_file() || kind.is_symlink() => files.push(scope),
                    Ok(_) | Err(_) => {}
                }
            }
            files.retain(|file| !ignores.ignored(file, false));
            (!directories.is_empty()).then(|| {
                let directed = directed(top, directories, nested);
                let mut walk = ignore::WalkBuilder::new(top);
                // An entry the rules exclude is left out before anything else of it is
                // looked at, so nothing below an excluded directory is entered.
                walk.standard_filters(false).filter_entry(move |entry| {
                    let directory = entry.file_type().is_some_and(|kind| kind.is_dir());
                    !ignores.ignored(entry.path(), directory) && directed(entry)
                });
                walk.build()
            })
        }
    };
    // An entry that cannot be read is left out, as one that is not there.
    let walked = walk.into_iter().flatten().flatten().filter(|entry| {
        (entry.file_type()).is_some_and(|kind| kind.is_file() || kind.is_symlink())
    });
    let walked = walked.map(|entry| entry.into_path());
    let files = files.into_iter().chain(walked).map(Walked::File);
    // Every nested repository was sent by the time the walk ends.
    files.chain(std::iter::from_fn(move || repositories.try_recv().ok()).map(Walked::Repository))
}

/// What a walk from `top` enters and yields to answer `scopes`, directories none of which
/// lies below another: each scope and what lies below it, through the directories on the
/// way down to each, whose rules then apply, and no directory off those ways. Below a scope
/// `.git` is left out, and a nested repository at or below one is sent to `nested`.
fn directed(
    top: &Path,
    scopes: Vec<PathBuf>,
    nested: std::sync::mpsc::Sender<PathBuf>,
) -> impl Fn(&ignore::DirEntry) -> bool + Send + Sync + 'static {
    let mut ways = std::collections::HashSet::new();
    for scope in &scopes {
        for dir in scope.ancestors().skip(1) {
            if !dir.starts_with(top) || !ways.insert(dir.to_owned()) {
                break;
            }
        }
    }
    let scopes: std::collections::HashSet<_> = scopes.into_iter().collect();
    move |entry| {
        let path = entry.path();
        if !scopes.contains(path) {
            if ways.contains(path) {
                return true;
            }
            // The walk enters only a directory this lets it, so an entry neither a scope
            // nor on a way to one lies below a scope, unless it lies beside a way.
            let beside = path.parent().is_some_and(|parent| ways.contains(parent));
            if beside || entry.file_name() == ".git" {
                return false;
            }
        }
        let directory = entry.file_type().is_some_and(|kind| kind.is_dir());
        if directory && std::fs::symlink_metadata(path.join(".git")).is_ok() {
            let _ = nested.send(path.to_owned());
            return false;
        }
        true
    }
}

/// The nearest directory at or above `workspace`, on its file system, holding a `.git`,
/// and the git directory that `.git` is or names: none where there is none, or where the
/// nearest is no repository's.
fn discover(workspace: &Path) -> Result<Option<(PathBuf, PathBuf)>, Unreadable> {
    let device = |path: &Path| std::fs::metadata(path).ok().map(|found| device(&found));
    let home = device(workspace);
    for dir in workspace.ancestors() {
        if device(dir) != home {
            return Ok(None);
        }
        let dot = dir.join(".git");
        let git_dir = match std::fs::metadata(&dot) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(Unreadable::at(Part::Discovery)(&error)),
            Ok(found) if found.is_dir() => dot,
            Ok(found) if found.is_file() => {
                let named = pointer(&dot)?.unwrap_or_default();
                match named.strip_prefix(b"gitdir:") {
                    Some(named) => dir.join(
                        gix_path::from_bstr(named.trim().as_bstr())
                            .map_err(|e| Unreadable::at(Part::Discovery)(&e))?,
                    ),
                    None => return Ok(None),
                }
            }
            Ok(_) => return Ok(None),
        };
        let head = std::fs::metadata(git_dir.join("HEAD"));
        return Ok(head
            .is_ok_and(|head| head.is_file())
            .then(|| (dir.to_owned(), git_dir)));
    }
    Ok(None)
}

#[cfg(unix)]
fn device(metadata: &std::fs::Metadata) -> u64 {
    std::os::unix::fs::MetadataExt::dev(metadata)
}

#[cfg(not(unix))]
fn device(_: &std::fs::Metadata) -> u64 {
    0
}

/// The path a file that names one holds, trimmed: none where there is no such file.
fn pointer(path: &Path) -> Result<Option<BString>, Unreadable> {
    let failed = |e: &dyn std::fmt::Display| Unreadable::at(Part::Discovery)(e);
    let Some(bytes) = bounded(path, POINTER_BYTES).map_err(|e| failed(&e))? else {
        return Ok(None);
    };
    Ok(Some(bytes.trim().as_bstr().to_owned()))
}

/// The bytes of the regular file `path`, of at most `limit`, opened without blocking:
/// none where there is no file there.
fn bounded(path: &Path, limit: u64) -> Result<Option<Vec<u8>>, skyhook_worker::op::FsError> {
    let file = match open_regular_blocking(path, limit) {
        Ok(file) => file,
        Err(skyhook_worker::op::FsError::Os(error))
            if error.kind == skyhook_base::failure::IoKind::NotFound =>
        {
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    let mut bytes = Vec::new();
    (&*file).take(limit).read_to_end(&mut bytes)?;
    Ok(Some(bytes))
}

/// The configuration file at `path`, without the files it includes, read only when it
/// is a regular file of at most [`LIMIT`] bytes; an empty one where there is none.
fn configuration(path: &Path) -> Result<gix_config::File, Unreadable> {
    let failed = |e: &dyn std::fmt::Display| Unreadable::at(Part::Configuration)(e);
    let bytes = bounded(path, LIMIT).map_err(|e| failed(&e))?;
    let source = gix_config::file::Metadata::from(gix_config::Source::Local);
    let bytes = bytes.unwrap_or_default();
    let parsed = gix_config::File::from_bytes_no_includes(&bytes, source, Default::default());
    parsed.map_err(|e| failed(&e))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{index, repository};

    /// A workspace is in the repository of the nearest `.git` at or above it, followed as a
    /// `gitdir:` file names it: one that is no repository's, as a `.git` file naming none,
    /// is the answer, and no repository above it is looked for.
    #[test]
    fn discovery_stops_at_the_nearest_git() {
        let outer = tempfile::tempdir().unwrap();
        let outer = std::fs::canonicalize(outer.path()).unwrap();
        let git_dir = |dir: &Path| {
            std::fs::create_dir_all(dir).unwrap();
            std::fs::write(dir.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        };
        git_dir(&outer.join(".git"));
        let (plain, broken, linked) = (
            outer.join("a/b"),
            outer.join("broken"),
            outer.join("linked"),
        );
        let deeper = broken.join("deeper");
        for dir in [&plain, &deeper, &linked] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::fs::write(broken.join(".git"), "no gitdir here\n").unwrap();
        let elsewhere = outer.join("elsewhere");
        git_dir(&elsewhere);
        std::fs::write(
            linked.join(".git"),
            format!("gitdir: {}\n", elsewhere.display()),
        )
        .unwrap();
        let found = |dir: &Path| discover(dir).unwrap();
        assert_eq!(found(&plain), Some((outer.clone(), outer.join(".git"))));
        assert_eq!((found(&broken), found(&deeper)), (None, None));
        assert_eq!(found(&linked), Some((linked.clone(), elsewhere)));
    }

    /// An index is decoded within what it may be read as, not within what one object may
    /// take: one of more entries than that holds decodes whole. A split index, which names
    /// a shared index holding its entries, is refused, so no index makes another be read;
    /// cached trees, however deeply nested, are left out undecoded.
    #[test]
    fn an_index_is_decoded_within_its_own_bounds() {
        let (hash, written) = (gix_hash::Kind::Sha1, filetime::FileTime::now());
        let entries = LIMIT as usize / std::mem::size_of::<gix_index::Entry>() + 1;
        let large = index((0..entries).map(|at| format!("f{at:07}")), &[]);
        assert_eq!(
            decoded(&large, written, hash).unwrap().entries().len(),
            entries
        );
        let reversed = index(["b".to_owned(), "a".to_owned()], &[]);
        assert_eq!(
            decoded(&reversed, written, hash).unwrap_err().part,
            Part::Index
        );
        let split = index([], &[(b"link", &[0xab; 20])]);
        let error = decoded(&split, written, hash).unwrap_err();
        assert_eq!(error.part, Part::Index);
        assert!(error.reason.contains("split index"), "{error:?}");
        let mut nested = b"\0-1 1\n".repeat(100_000);
        nested.extend(b"\0-1 0\n");
        let treed = index(["a".to_owned()], &[(b"TREE", &nested)]);
        assert_eq!(decoded(&treed, written, hash).unwrap().entries().len(), 1);
    }

    /// An index file longer than an index may be read as is refused for its length, before
    /// any of it is read: here a sparse one, which holds nothing.
    #[test]
    fn an_index_too_long_is_refused_unread() {
        let workspace = tempfile::tempdir().unwrap();
        let repository = repository(workspace.path());
        let index = std::fs::File::create(workspace.path().join(".git/index")).unwrap();
        index.set_len(INDEX_BYTES + 1).unwrap();
        let too_long = skyhook_worker::op::FsError::TooLarge { limit: INDEX_BYTES };
        assert_eq!(
            repository.index().unwrap_err(),
            Unreadable::at(Part::Index)(&too_long)
        );
    }

    /// A walk lists what no rule excludes, below its scopes alone, each path once however
    /// deep the scopes and however they nest: the rules of every directory from the top down
    /// apply, a `.jj` directory cutting none off, so nothing is listed below an excluded
    /// one, and then `info/exclude`'s, matched from the top; a `!` rule re-includes, and a
    /// rule file's leading byte-order mark is no part of its first rule. The repository's
    /// own `.git` is walked only as a scope or on the way to one, a nested repository is one
    /// entry, and a link is listed, never followed. No rule above the top applies.
    #[test]
    fn a_walk_lists_what_no_rule_excludes() {
        let above = tempfile::tempdir().unwrap();
        let top = std::fs::canonicalize(above.path()).unwrap().join("top");
        let write = |name: &str, bytes: &[u8]| {
            let path = top.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, bytes).unwrap();
        };
        std::fs::write(above.path().join(".gitignore"), "kept\n").unwrap();
        write(".gitignore", "\u{feff}ignored\n*.log\nbuild/\n".as_bytes());
        write("kept", b"");
        write("ignored", b"");
        write("excluded", b"");
        write("sub/excluded", b"");
        write("a.log", b"");
        write("build/sub/deep.o", b"");
        write("nested/.git/inside", b"");
        write("nested/inner", b"");
        write("sub/.gitignore", b"!b.log\n");
        write("sub/b.log", b"");
        write("sub/c.log", b"");
        write("sub/deep/d", b"");
        write("jj/.jj/repo", b"");
        write("jj/j.log", b"");
        let repo = repository(&top);
        write(".git/info/exclude", b"/excluded\n");
        #[cfg(unix)]
        std::os::unix::fs::symlink(top.join("sub"), top.join("link")).unwrap();
        let walked = |scopes: &[&str]| {
            let scopes = scopes.iter().map(|scope| top.join(scope)).collect();
            let walked = walk(scopes, Some(&repo)).map(|walked| {
                let (path, mark) = match walked {
                    Walked::File(path) => (path, ""),
                    Walked::Repository(path) => (path, "/"),
                };
                let named = path.strip_prefix(&top).unwrap().to_str().unwrap();
                format!("{named}{mark}")
            });
            let mut walked: Vec<_> = walked.collect();
            walked.sort();
            walked
        };
        let mut expected = vec![
            ".gitignore",
            "jj/.jj/repo",
            "kept",
            "nested/",
            "sub/.gitignore",
            "sub/b.log",
            "sub/deep/d",
            "sub/excluded",
        ];
        if cfg!(unix) {
            expected.push("link");
        }
        expected.sort();
        assert_eq!(walked(&[""]), expected);
        let sub = ["sub/.gitignore", "sub/b.log", "sub/deep/d", "sub/excluded"];
        assert_eq!(walked(&["sub"]), sub);
        let scopes = ["sub/deep", "nested", "sub/deep/d", "sub/b.log", "a.log"];
        assert_eq!(walked(&scopes), ["nested/", "sub/b.log", "sub/deep/d"]);
        assert_eq!(walked(&[".git"]), [".git/HEAD", ".git/info/exclude"]);
        assert_eq!(walked(&[".git/info"]), [".git/info/exclude"]);
        // A scope excluded itself, or below an excluded directory, lists nothing.
        let none: [&str; 0] = [];
        for scope in ["build/sub", "build/sub/deep.o", "a.log", "excluded"] {
            assert_eq!(walked(&[scope]), none, "{scope}");
        }
    }

    /// `HEAD` is unborn, as Git sees it, where it names a branch that holds no commit yet,
    /// directly or through another reference, or reaches none within the references Git
    /// reads, as round a cycle.
    #[test]
    fn a_head_reaching_no_commit_is_unborn() {
        let top = tempfile::tempdir().unwrap();
        let repo = repository(top.path());
        let unborn = || assert!(repo.head("".into()).unwrap().state.entries().is_empty());
        unborn();
        let heads = top.path().join(".git/refs/heads");
        std::fs::create_dir_all(&heads).unwrap();
        std::fs::write(heads.join("s1"), "ref: refs/heads/gone\n").unwrap();
        std::fs::write(top.path().join(".git/HEAD"), "ref: refs/heads/s1\n").unwrap();
        unborn();
        std::fs::write(heads.join("gone"), "ref: refs/heads/s1\n").unwrap();
        unborn();
    }
}
