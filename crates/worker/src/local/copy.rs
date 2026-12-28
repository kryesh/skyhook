//! Copying a file or a directory tree to this machine, from itself or from an offer
//! another machine makes, and offering one of this machine's to a copy elsewhere.
//!
//! An offer and its copy take turns, so neither waits on the other while it sends: the
//! offer sends a batch of entries, the copy answers every file of the batch and then
//! the digest of each it holds at that length, and only then does the offer send, in
//! the batch's order, each file the copy lacks or holds with another digest.
#[cfg(unix)]
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
#[cfg(windows)]
use std::os::windows::ffi::{OsStrExt as _, OsStringExt as _};
use std::{
    borrow::Cow,
    collections::HashSet,
    ffi::{OsStr, OsString},
    fs,
    io::{self, Read as _},
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio_util::{io::SyncIoBridge, sync::CancellationToken};

use super::resolve::names_directory;
use crate::fs::{Contents, FileKind, OpenFile, atomic_write_blocking, open_as_looked, sha256};
use crate::op::{
    CHUNK_BYTES, Copied, Copy, CopyFrom, Events, Input, Mode, Offer, StreamOutput, Uncopied,
    UncopiedReason,
};
use skyhook_base::{
    failure::{Effects, Failure, Fault, Operation, Subject},
    path::{TargetPath, windows},
};

impl crate::op::Operation for Copy {
    type On = super::Local;
    /// What it answers the offer it takes.
    type Event = StreamOutput;
    type End = Copied;
    type Error = Failure;

    fn input(&mut self) -> Option<&mut Input> {
        match &mut self.from {
            CopyFrom::Offered(offer) => Some(offer),
            CopyFrom::Here(_) => None,
        }
    }

    fn paths(&mut self) -> Vec<&mut TargetPath> {
        match &mut self.from {
            CopyFrom::Here(from) => vec![from, &mut self.to],
            CopyFrom::Offered(_) => vec![&mut self.to],
        }
    }

    async fn perform(
        self,
        _: &super::Local,
        events: Events<StreamOutput>,
    ) -> Result<Copied, Failure> {
        let stopped = CancellationToken::new();
        let _stop = stopped.clone().drop_guard();
        let Self { from, to } = self;
        match from {
            CopyFrom::Here(from) => {
                skyhook_base::blocking(move || {
                    let to = to.native();
                    let mut landing = Landing::new(to, &stopped);
                    let walked = walk(from.native(), Some(to), &stopped, |found| {
                        landing.copy(found)
                    });
                    landing.ended(walked)
                })
                .await
            }
            CopyFrom::Offered(offer) => {
                let offer = io::BufReader::new(SyncIoBridge::new(offer.into_reader()));
                super::produce(move || {
                    let mut landing = Landing::new(to.native(), &stopped);
                    let taken = landing.take(offer, &events);
                    landing.ended(taken)
                })
                .await
            }
        }
    }
}

impl crate::op::Operation for Offer {
    type On = super::Local;
    /// What it sends its copy.
    type Event = StreamOutput;
    type End = ();
    type Error = Failure;

    fn input(&mut self) -> Option<&mut Input> {
        Some(&mut self.answers)
    }

    fn paths(&mut self) -> Vec<&mut TargetPath> {
        vec![&mut self.path]
    }

    async fn perform(self, _: &super::Local, events: Events<StreamOutput>) -> Result<(), Failure> {
        let stopped = CancellationToken::new();
        let _stop = stopped.clone().drop_guard();
        let Self { path, answers } = self;
        let answers = io::BufReader::new(SyncIoBridge::new(answers.into_reader()));
        super::produce(move || {
            let offering = Offering {
                sent: Sent {
                    events: &events,
                    waiting: Vec::new(),
                },
                answers,
                stopped: &stopped,
                batch: Batch::default(),
            };
            offering.offer(path.native())
        })
        .await
    }
}

/// The most entries an offer sends before its copy answers them; it sends fewer once
/// their names pass a chunk's bytes.
const BATCH: usize = 512;

/// The most bytes one value of an offer's or a copy's stream takes. Each is sent as its
/// length, a big-endian `u32`, then its MessagePack bytes, so an end holds no more than
/// this for whatever length its peer states.
const VALUE_BYTES: usize = 1 << 20;

/// What an offer sends its copy, in order.
#[derive(Deserialize, Serialize)]
enum Offered {
    /// The tree's next entries. The copy answers their files before more is sent.
    Entries(Vec<Entry>),
    /// The next file the copy did not refuse holds the digest the copy told.
    Same,
    /// This many of the next bytes of the next file the copy did not refuse follow, as
    /// they are.
    Bytes(u32),
    /// That file's bytes ended.
    End,
    /// The tree ended.
    Done,
}

/// A tree entry's name or a link's contents. Text travels between systems; a spelling
/// outside Unicode can be reproduced only by a machine with the same native encoding.
#[derive(Deserialize, Serialize)]
enum Name {
    Text(String),
    Unix(#[serde(with = "serde_bytes")] Vec<u8>),
    Windows(Vec<u16>),
}

impl From<OsString> for Name {
    fn from(name: OsString) -> Self {
        match name.into_string() {
            Ok(text) => Self::Text(text),
            #[cfg(unix)]
            Err(raw) => Self::Unix(raw.into_vec()),
            #[cfg(windows)]
            Err(raw) => Self::Windows(raw.encode_wide().collect()),
        }
    }
}

impl Name {
    fn native(&self) -> Option<Cow<'_, OsStr>> {
        match self {
            Self::Text(text) => Some(Cow::Borrowed(OsStr::new(text))),
            #[cfg(unix)]
            Self::Unix(bytes) => Some(Cow::Borrowed(OsStr::from_bytes(bytes))),
            #[cfg(windows)]
            Self::Windows(units) => Some(Cow::Owned(OsString::from_wide(units))),
            _ => None,
        }
    }

    fn len(&self) -> usize {
        match self {
            Self::Text(text) => text.len(),
            Self::Unix(bytes) => bytes.len(),
            Self::Windows(units) => units.len() * 2,
        }
    }

    fn shown(&self) -> Cow<'_, str> {
        match self {
            Self::Text(text) => Cow::Borrowed(text),
            Self::Unix(bytes) => Cow::Owned(bytes.escape_ascii().to_string()),
            Self::Windows(units) => {
                let mut shown = String::new();
                for character in char::decode_utf16(units.iter().copied()) {
                    match character {
                        Ok(c) => shown.push(c),
                        Err(e) => shown.push_str(&format!("\\u{{{:x}}}", e.unpaired_surrogate())),
                    }
                }
                Cow::Owned(shown)
            }
        }
    }
}

/// One entry of an offered tree, a directory before what it holds. The first is the
/// tree itself, which has no name; every other name is one name of its directory.
#[derive(Deserialize, Serialize)]
enum Entry {
    /// A directory, entered: the entries up to its [`Entry::Up`] are in it.
    Directory(Name),
    Up,
    File {
        name: Name,
        bytes: u64,
        mode: Option<Mode>,
    },
    Link {
        name: Name,
        to: Name,
        /// Whether its machine holds it as a link to a directory, as Windows does.
        directory: bool,
    },
    Skipped {
        name: Name,
        reason: UncopiedReason,
    },
}

/// What a copy answers an offer.
#[derive(Deserialize, Serialize)]
enum Answered {
    /// One answer for each file of the entries taken, in their order.
    Files(Vec<Answer>),
    /// The digest of the next file answered [`Answer::Held`], or none where it could
    /// not be read.
    Digest(Option<[u8; 32]>),
}

#[derive(Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
enum Answer {
    /// Send it.
    Wanted,
    /// A file of its length and permission bits is there: its digest follows.
    Held,
    /// It has no place there: send nothing of it.
    Refused,
}

/// What a walk of a file or a directory tree finds, a directory before what it holds.
enum Found<'a> {
    Directory(Name),
    Up,
    File {
        name: Name,
        path: &'a Path,
        looked: fs::Metadata,
    },
    Link {
        name: Name,
        to: Name,
        directory: bool,
    },
    Skipped {
        name: Name,
        reason: UncopiedReason,
    },
}

fn text(path: &Path) -> TargetPath {
    TargetPath::new(path.to_string_lossy())
}

/// Walk the file or directory tree at `root`, never through a link, until `stopped`.
/// An entry gone by the time it is looked at is passed over, and so is the entry at
/// `except`: where a copy on this machine puts the tree, which is no part of it.
fn walk(
    root: &Path,
    except: Option<&Path>,
    stopped: &CancellationToken,
    mut each: impl FnMut(Found<'_>) -> Result<(), Failure>,
) -> Result<(), Failure> {
    let failed =
        |step, path: &Path, error: io::Error| Failure::at(step, Subject::Path(text(path)), error);
    let list = |directory: &Path| {
        fs::read_dir(directory).map_err(|error| failed(Operation::ReadDirectory, directory, error))
    };
    let looked =
        fs::symlink_metadata(root).map_err(|error| failed(Operation::Inspect, root, error))?;
    match FileKind::from(looked.file_type()) {
        FileKind::Directory => {}
        FileKind::File => {
            let (name, path) = (Name::Text(String::new()), root);
            return each(Found::File { name, path, looked });
        }
        FileKind::Symlink | FileKind::Other => {
            let subject = Subject::Path(text(root));
            return Err(Failure::at(
                Operation::Read,
                subject,
                Fault::UnsupportedEntry,
            ));
        }
    }
    each(Found::Directory(Name::Text(String::new())))?;
    // A missing destination was resolved before creation. Recover the casing the
    // source walk will see, including that of the directories above the destination.
    let destination = except
        .map(|to| crate::fs::canonical(to).map_err(|error| failed(Operation::Resolve, to, error)))
        .transpose()?;
    let except = destination.as_deref();
    let (mut path, mut open) = (root.to_owned(), vec![list(root)?]);
    while let Some(entries) = open.last_mut() {
        if stopped.is_cancelled() {
            return Err(failed(
                Operation::ReadDirectory,
                &path,
                io::ErrorKind::Interrupted.into(),
            ));
        }
        let Some(entry) = entries.next() else {
            open.pop();
            path.pop();
            each(Found::Up)?;
            continue;
        };
        let entry = entry.map_err(|error| failed(Operation::ReadDirectory, &path, error))?;
        let name = entry.file_name();
        path.push(&name);
        let looked = match entry.metadata() {
            Ok(_) if except == Some(&path) => {
                path.pop();
                continue;
            }
            Ok(looked) => looked,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                path.pop();
                continue;
            }
            Err(error) => return Err(failed(Operation::Inspect, &path, error)),
        };
        let name = Name::from(name);
        match FileKind::from(looked.file_type()) {
            FileKind::Directory => {
                each(Found::Directory(name))?;
                open.push(list(&path)?);
                continue;
            }
            FileKind::File => {
                let path = &path;
                each(Found::File { name, path, looked })?
            }
            FileKind::Symlink => {
                let to = fs::read_link(&path)
                    .map_err(|error| failed(Operation::Inspect, &path, error))?;
                each(Found::Link {
                    name,
                    to: to.into_os_string().into(),
                    directory: links_directory(&looked),
                })?
            }
            FileKind::Other => {
                let reason = UncopiedReason::SpecialFile;
                each(Found::Skipped { name, reason })?
            }
        }
        path.pop();
    }
    Ok(())
}

/// Whether the link `looked` describes is one its machine holds as a link to a directory.
fn links_directory(looked: &fs::Metadata) -> bool {
    #[cfg(windows)]
    return std::os::windows::fs::FileTypeExt::is_symlink_dir(&looked.file_type());
    #[cfg(not(windows))]
    {
        let _ = looked;
        false
    }
}

/// The regular file `path`, opened as the file `looked` found there.
fn open(path: &Path, looked: &fs::Metadata) -> Result<OpenFile, Failure> {
    let reading = |fault: Fault| Failure::at(Operation::Read, Subject::Path(text(path)), fault);
    let opened = open_as_looked(path, looked, u64::MAX).map_err(|error| reading(error.into()))?;
    opened.ok_or_else(|| reading(Fault::Changed))
}

/// Whether `ours` and `theirs` read the same bytes to their ends, until `stopped`.
fn same_bytes(
    mut ours: impl io::Read,
    mut theirs: impl io::Read,
    stopped: &CancellationToken,
) -> io::Result<bool> {
    const COMPARED: usize = 64 * 1024;
    let (mut left, mut right) = (Vec::new(), Vec::new());
    loop {
        if stopped.is_cancelled() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        left.clear();
        right.clear();
        let read = (&mut ours).take(COMPARED as u64).read_to_end(&mut left)?;
        (&mut theirs)
            .take(COMPARED as u64)
            .read_to_end(&mut right)?;
        if left != right {
            return Ok(false);
        }
        if read < COMPARED {
            return Ok(true);
        }
    }
}

/// Where a copy puts what it is given: `to` itself, then each directory entered below
/// it. A directory is entered only as a directory of its own, never a link to one, and
/// an entry is placed only under one name of the directory entered, so nothing given
/// reaches outside `to`.
struct Landing<'a> {
    /// `to`, then the directory entered.
    at: PathBuf,
    /// The directories entered, including `to`.
    directories: Vec<Directory>,
    /// How many directories deep the entries given are in one that was refused.
    refused: usize,
    copied: Copied,
    /// Whether anything at the destination was made or replaced.
    changed: bool,
    stopped: &'a CancellationToken,
}

struct Directory {
    name: Name,
    /// Windows siblings claimed so far, including files still awaiting their bytes.
    windows: Option<HashSet<String>>,
}

impl Directory {
    fn place(&mut self, at: &Path, name: &Name) -> Option<PathBuf> {
        let native = name.native()?;
        if Path::new(&native).file_name() != Some(&*native)
            || native.as_encoded_bytes().contains(&0)
        {
            return None;
        }
        if let Some(seen) = &mut self.windows {
            if windows::unkeepable(&native.to_string_lossy()).is_some() {
                return None;
            }
            if !seen.insert(windows::folded(&name.shown())) && !windows_case_sensitive(at) {
                return None;
            }
        }
        Some(at.join(native))
    }
}

/// Only relevant on a Windows collision. A directory can opt into case sensitivity;
/// older Windows and filesystems that don't support the flag ignore case.
fn windows_case_sensitive(directory: &Path) -> bool {
    #[cfg(not(windows))]
    {
        let _ = directory;
        false
    }
    #[cfg(windows)]
    {
        use std::os::windows::{fs::OpenOptionsExt as _, io::AsRawHandle as _};
        use windows_sys::Win32::{
            Storage::FileSystem::{
                FILE_CASE_SENSITIVE_INFO, FILE_FLAG_BACKUP_SEMANTICS, FILE_READ_ATTRIBUTES,
                FileCaseSensitiveInfo, GetFileInformationByHandleEx,
            },
            System::SystemServices::FILE_CS_FLAG_CASE_SENSITIVE_DIR,
        };
        let Ok(handle) = fs::OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(directory)
        else {
            return false;
        };
        let mut info = FILE_CASE_SENSITIVE_INFO { Flags: 0 };
        // SAFETY: the directory handle is open, and info is writable and matches the class.
        let read = unsafe {
            GetFileInformationByHandleEx(
                handle.as_raw_handle(),
                FileCaseSensitiveInfo,
                (&raw mut info).cast(),
                size_of::<FILE_CASE_SENSITIVE_INFO>() as u32,
            )
        };
        read != 0 && info.Flags & FILE_CS_FLAG_CASE_SENSITIVE_DIR != 0
    }
}

/// A file the copy did not refuse.
struct Awaited {
    path: PathBuf,
    mode: Option<Mode>,
    /// The file there, when it may hold what is offered.
    there: Option<fs::Metadata>,
}

impl<'a> Landing<'a> {
    fn new(to: &Path, stopped: &'a CancellationToken) -> Self {
        Self {
            at: to.to_owned(),
            directories: Vec::new(),
            refused: 0,
            copied: Copied::default(),
            changed: false,
            stopped,
        }
    }

    /// What the copy did, or its failure as it left the destination.
    fn ended(self, ended: Result<(), Failure>) -> Result<Copied, Failure> {
        match ended {
            Ok(()) => Ok(self.copied),
            Err(failure) if self.changed => Err(failure.effects(Effects::PartialChange)),
            Err(failure) => Err(failure),
        }
    }

    /// List the entry `name` of the directory entered as skipped; what a refused
    /// directory holds is skipped with it, unlisted.
    fn skip(&mut self, name: &Name, reason: UncopiedReason) {
        if self.refused > 0 {
            return;
        }
        let names = self
            .directories
            .iter()
            .skip(1)
            .map(|dir| dir.name.shown())
            .chain([name.shown()]);
        let path = names.collect::<Vec<_>>().join("/");
        self.copied.skipped.push(Uncopied { path, reason });
    }

    /// Where the entry `name` of the directory entered goes: `to` itself for the tree's
    /// own, and nowhere, the entry skipped, for a name that is not one name there.
    fn place(&mut self, name: &Name) -> Option<(PathBuf, Option<fs::Metadata>)> {
        if self.refused > 0 {
            return None;
        }
        let Some(directory) = self.directories.last_mut() else {
            return Some((self.at.clone(), fs::symlink_metadata(&self.at).ok()));
        };
        if let Some(path) = directory.place(&self.at, name) {
            // Let the filesystem decide limits such as a component's length in bytes.
            match fs::symlink_metadata(&path) {
                Err(error) if error.kind() == io::ErrorKind::InvalidFilename => {}
                there => return Some((path, there.ok())),
            }
        }
        self.skip(name, UncopiedReason::UnusableName);
        None
    }

    /// Enter the directory `name`, made if nothing is there; `to` is made with the
    /// directories missing above it.
    fn enter(&mut self, name: Name) -> Result<(), Failure> {
        let Some((path, there)) = self.place(&name) else {
            self.refused += 1;
            return Ok(());
        };
        if !there.is_some_and(|there| there.is_dir()) {
            let made = match self.directories.len() {
                0 => fs::create_dir_all(&path),
                _ => fs::create_dir(&path),
            };
            made.map_err(|error| {
                let fault = match error.kind() {
                    io::ErrorKind::AlreadyExists => Fault::NotDirectory,
                    _ => error.into(),
                };
                Failure::at(
                    Operation::CreateDirectories,
                    Subject::Path(text(&path)),
                    fault,
                )
            })?;
            self.changed = true;
        }
        self.directories.push(Directory {
            name,
            windows: cfg!(windows).then(HashSet::new),
        });
        self.at = path;
        Ok(())
    }

    fn leave(&mut self) {
        if self.refused > 0 {
            self.refused -= 1;
            return;
        }
        self.directories.pop();
        if !self.directories.is_empty() {
            self.at.pop();
        }
    }

    /// Make the link `name` to `to`, in place of whatever but a directory is there.
    fn link(&mut self, name: &Name, to: &Name, directory: bool) {
        let Some(to) = to.native() else {
            self.skip(name, UncopiedReason::LinkNotCreated);
            return;
        };
        let Some((path, there)) = self.place(name) else {
            return;
        };
        if there.is_some_and(|there| there.is_symlink())
            && fs::read_link(&path).is_ok_and(|there| there.as_os_str() == &*to)
        {
            self.copied.unchanged += 1;
            return;
        }
        match crate::fs::replace_with_link(&path, Path::new(&to), directory) {
            Ok(()) => (self.copied.copied, self.changed) = (self.copied.copied + 1, true),
            Err(_) => self.skip(name, UncopiedReason::LinkNotCreated),
        }
    }

    /// A regular file of the same length, with the same bits where both have any,
    /// might already hold the offered bytes.
    /// Refuse a directory before reading or requesting the file's bytes.
    fn file(
        &mut self,
        name: &Name,
        bytes: u64,
        mode: Option<Mode>,
    ) -> Result<Option<Awaited>, Failure> {
        let Some((path, there)) = self.place(name) else {
            return Ok(None);
        };
        if names_directory(&path) || there.as_ref().is_some_and(fs::Metadata::is_dir) {
            let error = io::Error::from(io::ErrorKind::IsADirectory);
            return Err(Failure::unchanged(Operation::Inspect, &text(&path), error));
        }
        let there = there.filter(|there| {
            let bits = match (mode, Mode::of(there)) {
                (Some(mode), Some(there)) => mode == there,
                _ => true,
            };
            there.is_file() && there.len() == bytes && bits
        });
        Ok(Some(Awaited { path, mode, there }))
    }

    /// Replace `path` with `contents`, with `mode`'s bits; `to` itself is given the
    /// directories missing above it.
    fn write(
        &mut self,
        path: &Path,
        mode: Option<Mode>,
        contents: Contents<'_>,
    ) -> Result<(), Failure> {
        if self.directories.is_empty()
            && let Some(parent) = path.parent()
            && !parent.is_dir()
        {
            fs::create_dir_all(parent)
                .map_err(|error| Failure::parents(text(parent), error.into()))?;
            self.changed = true;
        }
        let written = atomic_write_blocking(path, contents, mode, None, self.stopped);
        let bytes = written.map_err(|error| error.failure(&text(path)))?;
        self.copied.copied += 1;
        self.copied.bytes += bytes;
        self.changed = true;
        Ok(())
    }

    /// Place what a walk of this machine found.
    fn copy(&mut self, found: Found<'_>) -> Result<(), Failure> {
        match found {
            Found::Directory(name) => self.enter(name)?,
            Found::Up => self.leave(),
            Found::Link {
                name,
                to,
                directory,
            } => self.link(&name, &to, directory),
            Found::Skipped { name, reason } => self.skip(&name, reason),
            Found::File { name, path, looked } => {
                let Some(placed) = self.file(&name, looked.len(), Mode::of(&looked))? else {
                    return Ok(());
                };
                let mut file = open(path, &looked)?;
                if let Some(there) = placed.there
                    && let Ok(Some(held)) = open_as_looked(&placed.path, &there, u64::MAX)
                    && same_bytes(&mut file, held, self.stopped).is_ok_and(|same| same)
                {
                    self.copied.unchanged += 1;
                    return Ok(());
                }
                self.write(&placed.path, placed.mode, Contents::File(file))?;
            }
        }
        Ok(())
    }

    /// Place what `offer` sends, answering it through `events`.
    fn take(
        &mut self,
        mut offer: impl io::Read + Send,
        events: &Events<StreamOutput>,
    ) -> Result<(), Failure> {
        let mut sent = Sent {
            events,
            waiting: Vec::new(),
        };
        loop {
            let entries = match received(&mut offer)? {
                Offered::Entries(entries) => entries,
                Offered::Done => return Ok(()),
                Offered::Same | Offered::Bytes(_) | Offered::End => return Err(unexpected()),
            };
            let (mut answers, mut awaited) = (Vec::new(), Vec::new());
            for entry in entries {
                if self.stopped.is_cancelled() {
                    let error = io::Error::from(io::ErrorKind::Interrupted);
                    return Err(Failure::at(Operation::Receive, Subject::None, error));
                }
                match entry {
                    Entry::Directory(name) => self.enter(name)?,
                    Entry::Up => self.leave(),
                    Entry::Link {
                        name,
                        to,
                        directory,
                    } => self.link(&name, &to, directory),
                    Entry::Skipped { name, reason } => self.skip(&name, reason),
                    Entry::File { name, bytes, mode } => {
                        let Some(file) = self.file(&name, bytes, mode)? else {
                            answers.push(Answer::Refused);
                            continue;
                        };
                        answers.push(match file.there {
                            Some(_) => Answer::Held,
                            None => Answer::Wanted,
                        });
                        awaited.push(file);
                    }
                }
            }
            if answers.is_empty() {
                continue;
            }
            sent.send(&Answered::Files(answers))?;
            sent.flush()?;
            for Awaited { path, there, .. } in &awaited {
                let Some(there) = there else { continue };
                let digest = (open_as_looked(path, there, u64::MAX).ok().flatten())
                    .and_then(|held| sha256(held, || self.stopped.is_cancelled()).ok());
                sent.send(&Answered::Digest(digest))?;
                sent.flush()?;
            }
            for Awaited { path, mode, there } in awaited {
                let (left, ended) = match received(&mut offer)? {
                    Offered::Same if there.is_some() => {
                        self.copied.unchanged += 1;
                        continue;
                    }
                    Offered::Bytes(bytes) => (bytes as usize, false),
                    Offered::End => (0, true),
                    Offered::Same | Offered::Entries(_) | Offered::Done => {
                        return Err(unexpected());
                    }
                };
                let offer = &mut offer;
                let bytes = FileBytes { offer, left, ended };
                self.write(&path, mode, Contents::Reader(Box::new(bytes)))?;
            }
        }
    }
}

/// The bytes of the file an offer is sending, up to their end.
struct FileBytes<'a, R> {
    offer: &'a mut R,
    /// How many bytes of the file follow before the offer's next value.
    left: usize,
    ended: bool,
}

impl<R: io::Read> io::Read for FileBytes<'_, R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        while self.left == 0 && !self.ended {
            match receive(self.offer)? {
                Offered::Bytes(bytes) => self.left = bytes as usize,
                Offered::End => self.ended = true,
                Offered::Same | Offered::Entries(_) | Offered::Done => {
                    return Err(io::ErrorKind::InvalidData.into());
                }
            }
        }
        let most = out.len().min(self.left);
        if most == 0 {
            return Ok(0);
        }
        let read = self.offer.read(&mut out[..most])?;
        if read == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        self.left -= read;
        Ok(read)
    }
}

/// The next value `stream` holds.
fn receive<T: DeserializeOwned>(stream: &mut impl io::Read) -> io::Result<T> {
    let mut length = [0; 4];
    stream.read_exact(&mut length)?;
    let length = u32::from_be_bytes(length) as usize;
    if length > VALUE_BYTES {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut value = vec![0; length];
    stream.read_exact(&mut value)?;
    skyhook_base::msgpack::decode(&value)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

fn received<T: DeserializeOwned>(stream: &mut impl io::Read) -> Result<T, Failure> {
    receive(stream).map_err(|error| Failure::at(Operation::Receive, Subject::None, error))
}

/// What the other end sent out of turn.
fn unexpected() -> Failure {
    let unexpected = io::Error::from(io::ErrorKind::InvalidData);
    Failure::at(Operation::Receive, Subject::None, unexpected)
}

/// What one end sends the other, as events of at most a chunk's bytes.
struct Sent<'a> {
    events: &'a Events<StreamOutput>,
    waiting: Vec<u8>,
}

impl Sent<'_> {
    /// Add `value` to what is sent.
    fn send(&mut self, value: &impl Serialize) -> Result<(), Failure> {
        let start = self.waiting.len();
        self.waiting.extend_from_slice(&[0; 4]);
        rmp_serde::encode::write(&mut self.waiting, value)
            .map_err(|error| Self::failed(io::Error::new(io::ErrorKind::InvalidInput, error)))?;
        let length = (self.waiting.len() - start - 4) as u32;
        self.waiting[start..start + 4].copy_from_slice(&length.to_be_bytes());
        self.chunks()
    }

    /// Add the next `bytes` of the file being sent.
    fn bytes(&mut self, bytes: &[u8]) -> Result<(), Failure> {
        self.send(&Offered::Bytes(bytes.len() as u32))?;
        self.waiting.extend_from_slice(bytes);
        self.chunks()
    }

    /// Send each whole chunk that waits.
    fn chunks(&mut self) -> Result<(), Failure> {
        while self.waiting.len() >= CHUNK_BYTES {
            let rest = self.waiting.split_off(CHUNK_BYTES);
            let chunk = std::mem::replace(&mut self.waiting, rest);
            (self.events.send_blocking(StreamOutput(chunk))).map_err(Self::failed)?;
        }
        Ok(())
    }

    /// Send what waits: the other end's turn follows.
    fn flush(&mut self) -> Result<(), Failure> {
        if self.waiting.is_empty() {
            return Ok(());
        }
        let chunk = std::mem::take(&mut self.waiting);
        (self.events.send_blocking(StreamOutput(chunk))).map_err(Self::failed)
    }

    fn failed(error: io::Error) -> Failure {
        Failure::at(Operation::Send, Subject::None, error)
    }
}

/// The entries an offer has yet to send, the bytes of their text, and the files among
/// them.
#[derive(Default)]
struct Batch {
    entries: Vec<Entry>,
    text: usize,
    files: Vec<(PathBuf, fs::Metadata)>,
}

struct Offering<'a, R> {
    sent: Sent<'a>,
    answers: R,
    stopped: &'a CancellationToken,
    batch: Batch,
}

impl<R: io::Read> Offering<'_, R> {
    fn offer(mut self, path: &Path) -> Result<(), Failure> {
        let stopped = self.stopped;
        walk(path, None, stopped, |found| {
            let batch = &mut self.batch;
            let entry = match found {
                Found::Directory(name) => Entry::Directory(name),
                Found::Up => Entry::Up,
                Found::File { name, path, looked } => {
                    let (bytes, mode) = (looked.len(), Mode::of(&looked));
                    batch.files.push((path.to_owned(), looked));
                    Entry::File { name, bytes, mode }
                }
                Found::Link {
                    name,
                    to,
                    directory,
                } => {
                    batch.text += to.len();
                    Entry::Link {
                        name,
                        to,
                        directory,
                    }
                }
                Found::Skipped { name, reason } => Entry::Skipped { name, reason },
            };
            let (Entry::Directory(name)
            | Entry::File { name, .. }
            | Entry::Link { name, .. }
            | Entry::Skipped { name, .. }) = &entry
            else {
                batch.entries.push(entry);
                return Ok(());
            };
            batch.text += name.len();
            batch.entries.push(entry);
            match batch.entries.len() < BATCH && batch.text < CHUNK_BYTES {
                true => Ok(()),
                false => self.exchange(),
            }
        })?;
        self.exchange()?;
        self.sent.send(&Offered::Done)?;
        self.sent.flush()
    }

    /// Send the entries waiting, take the copy's answers to their files, and send it
    /// each file it lacks.
    fn exchange(&mut self) -> Result<(), Failure> {
        let Batch { entries, files, .. } = std::mem::take(&mut self.batch);
        if entries.is_empty() {
            return Ok(());
        }
        self.sent.send(&Offered::Entries(entries))?;
        if files.is_empty() {
            return Ok(());
        }
        self.sent.flush()?;
        let mut answers = match received(&mut self.answers)? {
            Answered::Files(answers) if answers.len() == files.len() => answers,
            Answered::Files(_) | Answered::Digest(_) => return Err(unexpected()),
        };
        // Each file the copy holds at this length is hashed here while it is hashed
        // there, and all of them before anything more is sent.
        for ((path, looked), answer) in files.iter().zip(&mut answers) {
            if *answer != Answer::Held {
                continue;
            }
            let hashed = sha256(open(path, looked)?, || self.stopped.is_cancelled());
            let ours = hashed
                .map_err(|error| Failure::at(Operation::Read, Subject::Path(text(path)), error))?;
            let Answered::Digest(theirs) = received(&mut self.answers)? else {
                return Err(unexpected());
            };
            if theirs != Some(ours) {
                *answer = Answer::Wanted;
            }
        }
        for ((path, looked), answer) in files.iter().zip(answers) {
            match answer {
                Answer::Refused => {}
                Answer::Held => self.sent.send(&Offered::Same)?,
                Answer::Wanted => {
                    let mut file = open(path, looked)?;
                    let mut chunk = vec![0; CHUNK_BYTES];
                    loop {
                        let read = file.read(&mut chunk).map_err(|error| {
                            Failure::at(Operation::Read, Subject::Path(text(path)), error)
                        })?;
                        if read == 0 {
                            break;
                        }
                        self.sent.bytes(&chunk[..read])?;
                    }
                    self.sent.send(&Offered::End)?;
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::assert_matches;
    use std::os::unix::fs::{PermissionsExt as _, symlink};

    use skyhook_base::failure::IoKind;

    use tokio::io::AsyncWriteExt as _;

    use super::*;
    use crate::{local::Local, target::Target as _, tests::bounded};

    /// `from` copied to `to` on one machine, or offered by it to a copy whose streams
    /// are relayed as a host relays them: what the copy did, and how many bytes the
    /// offer sent it.
    async fn copy(from: &Path, to: &Path, offered: bool) -> (Result<Copied, Failure>, usize) {
        let local = Local::new(PathBuf::from("/"));
        let (from, to) = (text(from), text(to));
        if !offered {
            let from = CopyFrom::Here(from);
            let Ok(copying) = local.run(Copy { from, to }).await;
            let Ok(copied) = bounded(copying.end()).await;
            return (copied, 0);
        }
        let (mut answers, answered) = tokio::io::duplex(CHUNK_BYTES);
        let (mut sent, offer) = tokio::io::duplex(CHUNK_BYTES);
        let offer = CopyFrom::Offered(Input::new(offer));
        let answers_taken = Input::new(answered);
        let Ok(mut offering) = local
            .run(Offer {
                path: from,
                answers: answers_taken,
            })
            .await;
        let Ok(mut copying) = local.run(Copy { from: offer, to }).await;
        let offering = async {
            let mut bytes = 0;
            while let Some(StreamOutput(chunk)) = offering.event().await {
                bytes += chunk.len();
                if sent.write_all(&chunk).await.is_err() {
                    break;
                }
            }
            drop(sent);
            let Ok(offered) = offering.end().await;
            (offered, bytes)
        };
        let copying = async {
            while let Some(StreamOutput(chunk)) = copying.event().await {
                if answers.write_all(&chunk).await.is_err() {
                    break;
                }
            }
            drop(answers);
            let Ok(copied) = copying.end().await;
            copied
        };
        let ((offered, bytes), copied) = bounded(async { tokio::join!(offering, copying) }).await;
        (copied.and_then(|copied| offered.map(|()| copied)), bytes)
    }

    #[test]
    fn cancellation_stops_a_buffered_batch_of_directories_and_links() {
        // Cancellation arrives as the next batch is read, not as an end of input.
        struct Buffered<'a>(&'a [u8], &'a CancellationToken);
        impl io::Read for Buffered<'_> {
            fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
                self.1.cancel();
                self.0.read(out)
            }
        }

        let (sender, _answers) = tokio::sync::mpsc::channel(1);
        let events = Events::new(sender);
        let mut sent = Sent {
            events: &events,
            waiting: Vec::new(),
        };
        sent.send(&Offered::Entries(vec![Entry::Directory(Name::Text(
            String::new(),
        ))]))
        .unwrap();
        let first = std::mem::take(&mut sent.waiting);
        sent.send(&Offered::Entries(vec![
            Entry::Link {
                name: Name::Text("link".into()),
                to: Name::Text("target".into()),
                directory: false,
            },
            Entry::Directory(Name::Text("dir".into())),
            Entry::Up,
            Entry::Up,
        ]))
        .unwrap();
        sent.send(&Offered::Done).unwrap();

        let root = tempfile::tempdir().unwrap();
        let to = root.path().join("to");
        let stopped = CancellationToken::new();
        let mut landing = Landing::new(&to, &stopped);
        let offer = first.as_slice().chain(Buffered(&sent.waiting, &stopped));
        let taken = landing.take(offer, &events);
        let failure = landing.ended(taken).unwrap_err();
        assert_matches!(failure.fault, Fault::Os(error) if error.kind == IoKind::Interrupted);
        assert_eq!(failure.effects, Some(Effects::PartialChange));
        assert_eq!(fs::read_dir(to).unwrap().count(), 0);
    }

    fn mode(path: &Path) -> u32 {
        fs::symlink_metadata(path).unwrap().permissions().mode() & 0o777
    }

    /// Two names that would display alike, a directory, and the link itself and its
    /// contents all keep their bytes, including on the second copy across an offer.
    #[tokio::test]
    async fn a_tree_keeps_native_names_and_link_contents() {
        let root = tempfile::tempdir().unwrap();
        let from = root.path().join("from");
        let dir = OsStr::from_bytes(b"d\xff");
        let link = OsStr::from_bytes(b"l\xfc");
        let target = OsStr::from_bytes(b"./d\xff//f\xfe");
        fs::create_dir_all(from.join(dir)).unwrap();
        symlink(target, from.join(link)).unwrap();
        let files: &[&[u8]] = &[b"f\xfe", b"f\xfd", b"a?b", b"A", b"a", b"CON"];
        for bytes in files {
            fs::write(from.join(dir).join(OsStr::from_bytes(bytes)), bytes).unwrap();
        }
        crate::tests::fifo(&from.join(dir).join("pipe"));
        let entries = files.len() as u64 + 1;
        for offered in [false, true] {
            let to = root.path().join(if offered { "offered" } else { "here" });
            for counts in [(entries, 0), (0, entries)] {
                let result = copy(&from, &to, offered).await.0.unwrap();
                assert_eq!((result.copied, result.unchanged), counts);
                assert_eq!(
                    result.skipped,
                    [Uncopied {
                        path: r"d\xff/pipe".into(),
                        reason: UncopiedReason::SpecialFile,
                    }]
                );
                for bytes in files {
                    let path = to.join(dir).join(OsStr::from_bytes(bytes));
                    assert_eq!(fs::read(path).unwrap(), *bytes);
                }
                assert_eq!(fs::read_link(to.join(link)).unwrap().as_os_str(), target);
            }
        }
    }

    /// On Windows even a pending file claims its spelling. A colliding directory
    /// and its contents are refused together, and a sibling is still placed.
    #[test]
    fn a_windows_directory_keeps_the_first_spelling() {
        let root = tempfile::tempdir().unwrap();
        let stopped = CancellationToken::new();
        let mut landing = Landing::new(root.path(), &stopped);
        let name = |text: &str| Name::Text(text.into());
        landing.directories.push(Directory {
            name: name(""),
            windows: Some(HashSet::new()),
        });
        let first = landing.file(&name("A"), 1, None).unwrap().unwrap();
        landing.enter(name("Dir")).unwrap();
        landing.leave();
        landing.enter(name("dir")).unwrap();
        assert!(landing.file(&name("child"), 0, None).unwrap().is_none());
        landing.leave();
        let skipped = [
            "dir", "a", "a?b", "NUL.txt", "notes.", "tail ", "a:b", r"a\b",
        ];
        for invalid in &skipped[1..] {
            assert!(landing.file(&name(invalid), 0, None).unwrap().is_none());
        }
        landing.enter(name("other")).unwrap();
        assert!(landing.file(&name("a"), 0, None).unwrap().is_some());
        landing.leave();
        landing
            .write(&first.path, None, Contents::Bytes(b"1".to_vec()))
            .unwrap();
        assert_eq!(fs::read(root.path().join("A")).unwrap(), b"1");
        assert_eq!(
            landing.copied.skipped,
            skipped.map(|path| Uncopied {
                path: path.into(),
                reason: UncopiedReason::UnusableName,
            })
        );
    }

    #[test]
    fn unrepresentable_offers_are_skipped_without_rewriting_the_name() {
        let root = tempfile::tempdir().unwrap();
        let stopped = CancellationToken::new();
        let mut landing = Landing::new(root.path(), &stopped);
        landing.enter(Name::Text(String::new())).unwrap();
        let too_long = "界".repeat(100);
        assert!(
            landing
                .file(&Name::Text(too_long.clone()), 0, None)
                .unwrap()
                .is_none()
        );
        let wide = Name::Windows(vec![0xd800]);
        assert!(landing.file(&wide, 0, None).unwrap().is_none());
        landing.link(&Name::Text("link".into()), &wide, false);
        assert_eq!(
            landing.copied.skipped,
            [
                Uncopied {
                    path: too_long,
                    reason: UncopiedReason::UnusableName
                },
                Uncopied {
                    path: r"\u{d800}".into(),
                    reason: UncopiedReason::UnusableName
                },
                Uncopied {
                    path: "link".into(),
                    reason: UncopiedReason::LinkNotCreated
                },
            ]
        );
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 0);
    }

    /// A tree is copied with its directories, an empty one among them, its files' bytes
    /// and permission bits and its links' text. A file the destination already holds is
    /// left, one that differs at the same length is replaced, an entry that is no
    /// file, directory or link is skipped, and nothing there is removed. Copied again,
    /// nothing is written, and an offer sends no byte of a file its copy holds. A
    /// directory the destination reaches through a link is not entered, a file is
    /// copied to its own path, its missing parents made, a path spelled as a directory
    /// takes only a tree, and a tree copied to a directory inside it is not copied
    /// into itself.
    #[tokio::test]
    async fn a_tree_is_copied_once_and_then_only_what_differs() {
        for offered in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let (from, to) = (root.path().join("from"), root.path().join("made/to"));
            fs::create_dir_all(from.join("bin")).unwrap();
            fs::create_dir_all(from.join("empty")).unwrap();
            fs::create_dir_all(&to).unwrap();
            let data: Vec<u8> = (0..3 * CHUNK_BYTES + 1)
                .map(|at| (at % 251) as u8)
                .collect();
            let files: [(&str, &[u8], u32); 4] = [
                ("bin/run.sh", b"#!/bin/sh\n", 0o755),
                ("bin/data.bin", &data, 0o640),
                ("same.txt", b"same", 0o644),
                ("changed.txt", b"after", 0o644),
            ];
            let put = |path: PathBuf, bytes: &[u8], bits| {
                fs::write(&path, bytes).unwrap();
                fs::set_permissions(path, fs::Permissions::from_mode(bits)).unwrap();
            };
            for (file, bytes, bits) in files {
                put(from.join(file), bytes, bits);
            }
            symlink("bin/run.sh", from.join("link")).unwrap();
            crate::tests::fifo(&from.join("pipe"));
            put(to.join("same.txt"), b"same", 0o644);
            put(to.join("changed.txt"), b"befor", 0o644);
            put(to.join("kept.txt"), b"kept", 0o600);

            let skipped = || {
                vec![Uncopied {
                    path: "pipe".into(),
                    reason: UncopiedReason::SpecialFile,
                }]
            };
            let (copied, _) = copy(&from, &to, offered).await;
            let first = Copied {
                copied: 4,
                unchanged: 1,
                bytes: (files[0].1.len() + data.len() + 5) as u64,
                skipped: skipped(),
            };
            assert_eq!(copied, Ok(first), "{offered}");
            for (file, bytes, bits) in files {
                assert_eq!(fs::read(to.join(file)).unwrap(), bytes, "{file}");
                assert_eq!(mode(&to.join(file)), bits, "{file}");
            }
            assert!(to.join("empty").is_dir() && !to.join("pipe").exists());
            let link = fs::read_link(to.join("link")).unwrap();
            assert_eq!(link, Path::new("bin/run.sh"));
            assert_eq!(fs::read(to.join("kept.txt")).unwrap(), b"kept");
            let staged = |name: std::ffi::OsString| name.to_string_lossy().starts_with(".skyhook-");
            let left = fs::read_dir(&to).unwrap();
            assert!(
                !left
                    .into_iter()
                    .any(|entry| staged(entry.unwrap().file_name()))
            );

            let (again, sent) = copy(&from, &to, offered).await;
            let second = Copied {
                unchanged: 5,
                skipped: skipped(),
                ..Copied::default()
            };
            assert_eq!(again, Ok(second), "{offered}");
            assert!(sent < CHUNK_BYTES, "{sent}");

            let outside = root.path().join("outside");
            fs::create_dir(&outside).unwrap();
            fs::remove_dir_all(to.join("bin")).unwrap();
            symlink(&outside, to.join("bin")).unwrap();
            let (refused, _) = copy(&from, &to, offered).await;
            assert_eq!(refused.unwrap_err().fault, Fault::NotDirectory);
            assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);

            let file = root.path().join("new/parents/run.sh");
            for (copied, unchanged) in [(1, 0), (0, 1)] {
                let (one, _) = copy(&from.join("bin/run.sh"), &file, offered).await;
                let one = one.unwrap();
                assert_eq!((one.copied, one.unchanged), (copied, unchanged));
            }
            assert_eq!(mode(&file), 0o755);
            // Neither an existing directory nor a missing one spelled as such
            // should cause the offer to send the file's bytes.
            let spelled = root.path().join("spelled/");
            for directory in [&to, &spelled] {
                let (file, sent) = copy(&from.join("bin/data.bin"), directory, offered).await;
                let failure = file.unwrap_err();
                assert_matches!(failure.fault, Fault::Os(error) if error.kind == IoKind::IsADirectory);
                assert_eq!(failure.effects, Some(Effects::Unchanged));
                assert!(sent < CHUNK_BYTES, "{sent}");
            }
            assert!(to.is_dir() && !spelled.exists());
            let (tree, _) = copy(&from.join("bin"), &spelled, offered).await;
            assert_eq!(tree.unwrap().copied, 2);
        }
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        fs::create_dir(&source).unwrap();
        let alias = root.path().join("alias");
        symlink(&source, &alias).unwrap();
        let inside = source.join("inside");
        fs::write(source.join("file"), "file").unwrap();
        for (to, copied) in [(alias.join("inside"), 1), (inside.clone(), 0)] {
            let (within, _) = copy(&source, &to, false).await;
            assert_eq!(within.unwrap().copied, copied);
        }
        assert!(inside.join("file").exists() && !inside.join("inside").exists());
    }
}
