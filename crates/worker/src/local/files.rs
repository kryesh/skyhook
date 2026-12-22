//! Reading, writing and removing this machine's files.
use std::{
    io::{self, Read as _, Write as _},
    path::Path,
};

use tokio::fs;

use crate::fs::{CommitMode, Contents, FileKind, PermissionPolicy, StagedFile, spill::SpillName};
use crate::op::{
    Content, CreateDir, CreateDirs, Events, Extent, FsError, Input, Never, Read, ReadEnd,
    ReadEvent, ReadMode, ReadRange, Remove, RemoveKind, Rename, SpilledStream, Subdirectories,
    Write, Written,
};
use skyhook_base::{
    failure::{Effects, Failure, Fault, IoKind, Operation, OsError, Subject},
    files::{Directories, DirectoryNames, Entry, EntryKind, Expected, ImageSignature, ReadFrom},
    path::TargetPath,
};

use crate::op::CHUNK_BYTES;

impl crate::op::Operation for Read {
    type On = crate::local::Local;
    type Event = ReadEvent;
    type End = ReadEnd;
    type Error = Failure;

    fn paths(&mut self) -> Vec<&mut TargetPath> {
        vec![&mut self.path]
    }

    async fn perform(
        self,
        local: &super::Local,
        events: Events<ReadEvent>,
    ) -> Result<ReadEnd, Failure> {
        let local = local.clone();
        super::produce(move || {
            let path = self.path.native();
            let failed = |step, fault| Failure::at(step, Subject::path(&self.path), fault);
            if !matches!(self.mode, ReadMode::File(_)) {
                let metadata = std::fs::metadata(path)
                    .map_err(|error| failed(Operation::Inspect, Fault::from(error)))?;
                if metadata.is_dir() {
                    list(&self.path, &events)?;
                    return Ok(ReadEnd::Directory);
                }
                if matches!(self.mode, ReadMode::Directory) {
                    return Err(failed(Operation::ReadDirectory, Fault::NotDirectory));
                }
            }
            let reading = |error: io::Error| failed(Operation::Read, error.into());
            let file = crate::fs::open_regular_blocking(path, u64::MAX)
                .map_err(|error| failed(Operation::Read, error.into()))?;
            let shown = super::search::relative_path(self.workspace.native(), path);
            match self.mode {
                ReadMode::File(range) => {
                    stream(file, range, &events).map_err(reading)?;
                    Ok(ReadEnd::File { shown })
                }
                ReadMode::Directory => unreachable!("directory reads end before opening a file"),
                ReadMode::Capture { inline, spill } => {
                    capture(file, &local, spill, inline, shown, &events, reading)
                }
            }
        })
        .await
    }
}

/// Where `from` is in `file`, which stated `length` as it opened and is left positioned
/// there; a broken pipe once nobody waits for the read's `events` any more.
fn seek(
    file: &mut crate::fs::OpenFile,
    from: ReadFrom,
    length: u64,
    events: &Events<ReadEvent>,
) -> std::io::Result<u64> {
    // A line starts after as many line ends as there are lines before it.
    let mut ahead = match from {
        ReadFrom::Start => 0,
        ReadFrom::Line(line) => line.saturating_sub(1),
        ReadFrom::Byte(byte) => {
            if byte <= length {
                return std::io::Seek::seek(file, std::io::SeekFrom::Start(byte));
            }
            // A file made as it is read, as a kernel's are, holds more than it states: the
            // byte past its stated length is there where the one before it is.
            std::io::Seek::seek(file, std::io::SeekFrom::Start(byte - 1))?;
            let held = file.read(&mut [0])?;
            let at = if held == 1 { byte } else { length };
            return std::io::Seek::seek(file, std::io::SeekFrom::Start(at));
        }
    };
    if ahead == 0 {
        return std::io::Seek::seek(file, std::io::SeekFrom::Start(0));
    }
    let (mut offset, mut chunk) = (0, vec![0; 2 * CHUNK_BYTES]);
    while ahead > 0 {
        if events.is_closed() {
            return Err(std::io::ErrorKind::BrokenPipe.into());
        }
        let read = file.read(&mut chunk)?;
        if read == 0 {
            break;
        }
        let passed = through_lines(&chunk[..read], &mut ahead).unwrap_or(read);
        offset += passed as u64;
    }
    std::io::Seek::seek(file, std::io::SeekFrom::Start(offset))
}

/// Count down the remaining line ends and report where the last one ends, if here.
fn through_lines(chunk: &[u8], remaining: &mut u64) -> Option<usize> {
    if *remaining == 0 {
        return Some(0);
    }
    let ends = memchr::memchr_iter(b'\n', chunk);
    let count = ends.clone().count() as u64;
    if count < *remaining {
        *remaining -= count;
        return None;
    }
    let lines = std::mem::take(remaining) as usize;
    ends.take(lines).last().map(|end| end + 1)
}

/// The length at open need not be the length we read. Hold the prefix here
/// until we know whether to send it whole or keep a snapshot on this target.
fn capture(
    mut file: crate::fs::OpenFile,
    local: &super::Local,
    name: SpillName,
    inline: u64,
    shown: String,
    events: &Events<ReadEvent>,
    reading: impl Fn(io::Error) -> Failure + Copy,
) -> Result<ReadEnd, Failure> {
    let length = file.opening_length();
    events
        .send_blocking(ReadEvent::Opened { length, offset: 0 })
        .map_err(reading)?;
    let mut prefix = Vec::new();
    let mut held = 0;
    loop {
        if events.is_closed() {
            return Err(reading(io::ErrorKind::BrokenPipe.into()));
        }
        let mut chunk = Vec::with_capacity(CHUNK_BYTES);
        let read = read_chunk(&mut file, &mut chunk).map_err(reading)?;
        let image = held == 0 && ImageSignature::sniff(&chunk).is_some();
        held += read as u64;
        if image || (read < CHUNK_BYTES && held <= inline) {
            // Move the chunks straight into events. Only images stream to the
            // host before EOF, for decoding under the host's image limits.
            for part in prefix.into_iter().chain([chunk]) {
                if !part.is_empty() {
                    events
                        .send_blocking(ReadEvent::Bytes(part))
                        .map_err(reading)?;
                }
            }
            if read == CHUNK_BYTES {
                bytes(file, u64::MAX, None, events).map_err(reading)?;
            }
            return Ok(ReadEnd::File { shown });
        }
        prefix.push(chunk);
        if held > inline {
            break;
        }
    }
    spill(prefix, file, local, name, inline, events, reading)
}

/// Fill a chunk even across short reads. The first must suffice to recognize
/// an image, and only EOF yields a short chunk.
fn read_chunk(file: &mut crate::fs::OpenFile, chunk: &mut Vec<u8>) -> io::Result<usize> {
    file.take(CHUNK_BYTES as u64).read_to_end(chunk)
}

/// Validate, count and write the very bytes read, carrying any split character
/// from the buffered prefix into the remaining chunks.
fn spill(
    prefix: Vec<Vec<u8>>,
    mut file: crate::fs::OpenFile,
    local: &super::Local,
    name: SpillName,
    inline: u64,
    events: &Events<ReadEvent>,
    reading: impl Fn(io::Error) -> Failure + Copy,
) -> Result<ReadEnd, Failure> {
    let unkept = |fault| Failure::at(Operation::WriteCapture, Subject::None, fault);
    let lost = |error: OsError| {
        unkept(Fault::Os(OsError {
            detail: None,
            ..error
        }))
    };
    let path = local
        .spill(&name)
        .map_err(|error| unkept(error.fault()))?
        .path;
    let staged = StagedFile::create(path.native(), PermissionPolicy::Private)
        .map_err(|error| lost(error.error))?;
    let mut extent = Extent::default();
    // More than any preview needs. Stop at a character boundary, even if a
    // character spans chunks or straddles the inline limit.
    let mut head = inline.min(2 * CHUNK_BYTES as u64) as usize;
    let mut prefix = prefix.into_iter();
    let mut chunk = Vec::new();
    loop {
        if events.is_closed() {
            return Err(reading(io::ErrorKind::BrokenPipe.into()));
        }
        let read = if let Some(part) = prefix.next() {
            let read = part.len();
            if chunk.is_empty() {
                chunk = part;
            } else {
                // A split UTF-8 character still needs its continuation.
                chunk.extend_from_slice(&part);
            }
            read
        } else {
            read_chunk(&mut file, &mut chunk).map_err(reading)?
        };
        let text = match std::str::from_utf8(&chunk) {
            Ok(text) => text,
            Err(error) if read == CHUNK_BYTES && error.error_len().is_none() => {
                std::str::from_utf8(&chunk[..error.valid_up_to()]).unwrap()
            }
            Err(_) => return Ok(ReadEnd::Binary),
        };
        if text.contains('\0') {
            return Ok(ReadEnd::Binary);
        }
        let whole = text.len();
        staged
            .as_file()
            .write_all(text.as_bytes())
            .map_err(|error| lost(error.into()))?;
        extent = extent.after(text.as_bytes());
        if head > 0 {
            let mut preview = &text[..text.floor_char_boundary(head)];
            while !preview.is_empty() {
                let end = preview.floor_char_boundary(CHUNK_BYTES);
                events
                    .send_blocking(ReadEvent::Bytes(preview.as_bytes()[..end].to_vec()))
                    .map_err(reading)?;
                preview = &preview[end..];
            }
            head = head.saturating_sub(whole);
        }
        if read < CHUNK_BYTES {
            break;
        }
        chunk.drain(..whole);
    }
    if events.is_closed() {
        return Err(reading(io::ErrorKind::BrokenPipe.into()));
    }
    staged
        .commit(CommitMode::NoClobber)
        .map_err(|error| lost(error.error))?;
    Ok(ReadEnd::Spilled(SpilledStream {
        path,
        extent,
        tail: Vec::new(),
    }))
}

/// Send `range` of `file` as events, after where it starts.
pub fn stream(
    mut file: crate::fs::OpenFile,
    range: ReadRange,
    events: &Events<ReadEvent>,
) -> io::Result<()> {
    let length = file.opening_length();
    let offset = seek(&mut file, range.from, length, events)?;
    events.send_blocking(ReadEvent::Opened { length, offset })?;
    let remaining = range.end.map_or(u64::MAX, |end| end.saturating_sub(offset));
    let limit = range
        .page
        .map_or(remaining, |page| remaining.min(page.bytes));
    bytes(file, limit, range.page.map(|page| page.lines), events)
}

fn bytes(
    mut file: impl io::Read,
    mut remaining: u64,
    mut lines: Option<u64>,
    events: &Events<ReadEvent>,
) -> io::Result<()> {
    while remaining > 0 {
        let mut chunk = vec![0; remaining.min(CHUNK_BYTES as u64) as usize];
        let read = file.read(&mut chunk)?;
        if read == 0 {
            break;
        }
        if let Some(left) = &mut lines
            && let Some(end) = through_lines(&chunk[..read], left)
        {
            // If the LF ends this chunk, read just the lookahead byte next.
            remaining = remaining.min(end as u64 + 1);
            lines = None;
        }
        chunk.truncate(remaining.min(read as u64) as usize);
        remaining -= chunk.len() as u64;
        if events.send_blocking(ReadEvent::Bytes(chunk)).is_err() {
            break;
        }
    }
    Ok(())
}

/// Send a directory's entries, each classified by its own metadata.
fn list(path: &TargetPath, events: &Events<ReadEvent>) -> Result<(), Failure> {
    let listing = |error| Failure::at(Operation::ReadDirectory, Subject::path(path), error);
    let send = |batch| {
        events
            .send_blocking(ReadEvent::Entries(batch))
            .map_err(listing)
    };
    let directory = path.native();
    let mut entries = super::Batch::default();
    for entry in std::fs::read_dir(directory).map_err(listing)? {
        if events.is_closed() {
            return Err(listing(io::ErrorKind::BrokenPipe.into()));
        }
        let name = entry.map_err(listing)?.file_name();
        let Some(kind) = entry_kind(&directory.join(&name))? else {
            continue;
        };
        let name = name
            .into_string()
            .unwrap_or_else(|name| name.to_string_lossy().into_owned());
        let text = name.len();
        if let Some(full) = entries.push(Entry { name, kind }, text) {
            send(full)?;
        }
    }
    let rest = entries.take();
    if !rest.is_empty() {
        send(rest)?;
    }
    Ok(())
}

/// The entry's own kind, or none if it disappeared since its directory was read.
fn entry_kind(path: &Path) -> Result<Option<EntryKind>, Failure> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            let entry = TargetPath::new(path.to_string_lossy());
            return Err(Failure::at(
                Operation::Inspect,
                Subject::DirectoryEntry(entry),
                error,
            ));
        }
    };
    Ok(Some(match FileKind::from(metadata.file_type()) {
        FileKind::File => EntryKind::File {
            bytes: metadata.len(),
        },
        FileKind::Directory => EntryKind::Directory,
        FileKind::Symlink => EntryKind::Symlink,
        FileKind::Other => EntryKind::Other,
    }))
}

impl crate::op::Operation for Subdirectories {
    type On = crate::local::Local;
    type Event = Never;
    type End = DirectoryNames;
    type Error = Failure;

    fn paths(&mut self) -> Vec<&mut TargetPath> {
        vec![&mut self.dir]
    }

    async fn perform(
        self,
        _: &super::Local,
        events: Events<Never>,
    ) -> Result<DirectoryNames, Failure> {
        skyhook_base::blocking(move || subdirectories(self, &events)).await
    }
}

/// The answer to `asked`: an entry is classified, as a listing classifies it, only once its
/// name matches. A link that sorts past the names held is not followed, since it could
/// change only whether more may match, and reading stops once nobody waits for the answer.
fn subdirectories(
    asked: Subdirectories,
    events: &Events<Never>,
) -> Result<DirectoryNames, Failure> {
    let Subdirectories { dir, beginning } = asked;
    let listing = |error| Failure::at(Operation::ReadDirectory, Subject::path(&dir), error);
    let mut held = Held::default();
    for entry in std::fs::read_dir(dir.native()).map_err(listing)? {
        if events.is_closed() {
            return Err(listing(std::io::ErrorKind::BrokenPipe.into()));
        }
        let entry = entry.map_err(listing)?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if !beginning.matches(&name) {
            continue;
        }
        let path = entry.path();
        let directory = match entry_kind(&path)? {
            Some(EntryKind::Directory) => true,
            Some(EntryKind::Symlink) if !held.precedes(&name) => {
                held.more = true;
                false
            }
            Some(EntryKind::Symlink) => std::fs::metadata(&path).is_ok_and(|to| to.is_dir()),
            _ => false,
        };
        if directory {
            held.hold(name);
        }
    }
    Ok(DirectoryNames {
        names: held.names.into_iter().collect(),
        more: held.more,
    })
}

/// The first names held, in name order, at most [`DirectoryNames::MOST`], and whether any
/// that matched was let go.
#[derive(Default)]
struct Held {
    names: std::collections::BTreeSet<String>,
    more: bool,
}

impl Held {
    fn hold(&mut self, name: String) {
        self.names.insert(name);
        if self.names.len() > DirectoryNames::MOST {
            self.names.pop_last();
            self.more = true;
        }
    }

    /// Whether `name` would be held.
    fn precedes(&self, name: &str) -> bool {
        self.names.len() < DirectoryNames::MOST
            || self.names.last().is_some_and(|last| name < last.as_str())
    }
}

impl crate::op::Operation for Write {
    type On = crate::local::Local;
    type Event = Never;
    type End = Written;
    type Error = Failure;

    fn input(&mut self) -> Option<&mut Input> {
        match &mut self.content {
            Content::Streamed(input) => Some(input),
            Content::Inline(_) | Content::Copy(_) => None,
        }
    }

    fn paths(&mut self) -> Vec<&mut TargetPath> {
        vec![&mut self.path]
    }

    async fn perform(self, _: &super::Local, _: Events<Never>) -> Result<Written, Failure> {
        let write = self;
        let path = write.path.native();
        let parents = match path.parent() {
            Some(parent) if write.expected.is_none_or(Expected::creates_parents) => {
                directories(parent, PermissionPolicy::Inherit, Subject::ParentDirectory).await?
            }
            _ => Directories::Existed,
        };
        let contents = match write.content {
            Content::Inline(bytes) => Contents::Bytes(bytes),
            Content::Streamed(input) => Contents::Reader(Box::new(
                tokio_util::io::SyncIoBridge::new(input.into_reader()),
            )),
            // Only the tool names its source's argument. The source opens before anything
            // is staged, so its failure leaves the destination as it was.
            Content::Copy(source) => Contents::File(
                (crate::fs::open_regular(source.native(), u64::MAX).await).map_err(|error| {
                    (Failure::from(Fault::from(error)).effects(Effects::Unchanged)).left_by(parents)
                })?,
            ),
        };
        let bytes = (crate::fs::atomic_write(path, contents, write.mode, write.expected).await)
            .map_err(|error| error.failure(&write.path).left_by(parents))?;
        Ok(Written { bytes })
    }
}

/// Make `directory`, with `mode`, and those missing above it; a failure names it as
/// `subject` does.
async fn directories(
    directory: &Path,
    mode: PermissionPolicy,
    subject: fn(TargetPath) -> Subject,
) -> Result<Directories, Failure> {
    let failed = |fault: Fault| {
        let shown = TargetPath::new(directory.to_string_lossy());
        Failure::at(Operation::CreateDirectories, subject(shown), fault)
    };
    if !mode.private() {
        return (create_dirs(directory).await)
            .map_err(|error| failed(Fault::Os(error)).effects(Effects::PartialChange));
    }
    let directory = directory.to_owned();
    let made = skyhook_base::blocking(move || {
        let existed = std::fs::symlink_metadata(&directory).is_ok();
        crate::fs::private_directory(&directory).map(|()| match existed {
            true => Directories::Existed,
            false => Directories::Created,
        })
    });
    made.await.map_err(|unprivate| failed(unprivate.into()))
}

impl crate::op::Operation for Rename {
    type On = crate::local::Local;
    type Event = Never;
    type End = ();
    type Error = Failure;

    async fn perform(self, _: &super::Local, _: Events<Never>) -> Result<(), Failure> {
        skyhook_base::blocking(move || crate::fs::rename(&self.path, &self.to)).await
    }
}

impl crate::op::Operation for CreateDir {
    type On = crate::local::Local;
    type Event = Never;
    type End = ();
    type Error = Failure;

    async fn perform(self, _: &super::Local, _: Events<Never>) -> Result<(), Failure> {
        skyhook_base::blocking(move || {
            std::fs::create_dir(self.path.native())
                .map_err(|error| Failure::unchanged(Operation::Create, &self.path, error))
        })
        .await
    }
}

impl crate::op::Operation for CreateDirs {
    type On = crate::local::Local;
    type Event = Never;
    type End = Directories;
    type Error = Failure;

    async fn perform(self, _: &super::Local, _: Events<Never>) -> Result<Directories, Failure> {
        directories(self.path.native(), self.mode, Subject::Path).await
    }
}

/// Create `directory` and the missing directories above it.
pub async fn create_dirs(directory: &Path) -> Result<Directories, OsError> {
    let directory = directory.to_owned();
    skyhook_base::blocking(move || {
        if std::fs::metadata(&directory).is_ok_and(|found| found.is_dir()) {
            return Ok(Directories::Existed);
        }
        std::fs::create_dir_all(&directory)?;
        Ok(Directories::Created)
    })
    .await
}

impl crate::op::Operation for Remove {
    type On = crate::local::Local;
    type Event = Never;
    type End = RemoveKind;
    type Error = Failure;

    fn paths(&mut self) -> Vec<&mut TargetPath> {
        vec![&mut self.path]
    }

    async fn perform(self, _: &super::Local, _: Events<Never>) -> Result<RemoveKind, Failure> {
        let remove = self;
        let unchanged =
            |operation, fault: Fault| Failure::unchanged(operation, &remove.path, fault);
        let path = remove.path.native().to_owned();
        let metadata = (fs::symlink_metadata(&path).await)
            .map_err(|error| unchanged(Operation::Inspect, error.into()))?;
        let kind = match FileKind::from(metadata.file_type()) {
            FileKind::Symlink => RemoveKind::Symlink,
            FileKind::File => RemoveKind::File,
            FileKind::Directory => RemoveKind::Directory,
            FileKind::Other => return Err(unchanged(Operation::Remove, Fault::UnsupportedEntry)),
        };
        let removing = |fault: Fault, effects: Option<Effects>| Failure {
            effects,
            ..Failure::at(Operation::Remove, Subject::path(&remove.path), fault)
        };
        // A live database refuses the removal before anything is deleted; an I/O failure
        // partway through a tree leaves part of it removed.
        let guarded = async |removal: fn(&Path) -> Result<(), FsError>,
                             left: fn(&OsError) -> Option<Effects>| {
            let target = path.clone();
            match skyhook_base::blocking(move || removal(&target)).await {
                Ok(()) => Ok(()),
                Err(FsError::Os(error)) => Err(removing(Fault::Os(error.clone()), left(&error))),
                Err(_) => Err(unchanged(Operation::Remove, Fault::Live)),
            }
        };
        match kind {
            RemoveKind::Directory if remove.recursive => {
                let partly = |_: &OsError| Some(Effects::PartialChange);
                guarded(crate::fs::remove_tree_unless_live, partly).await?
            }
            RemoveKind::Directory => {
                let target = path.clone();
                let removed = skyhook_base::blocking(move || std::fs::remove_dir(target)).await;
                removed.map_err(|error| {
                    let error = OsError::from(error);
                    let left = entry_left(&error);
                    let fault = match error.kind {
                        IoKind::DirectoryNotEmpty => Fault::NotEmpty(error),
                        _ => Fault::Os(error),
                    };
                    removing(fault, left)
                })?
            }
            RemoveKind::Symlink | RemoveKind::File => {
                guarded(crate::fs::remove_file_unless_live, entry_left).await?
            }
        }
        Ok(kind)
    }
}

/// What a removal of one entry that failed with `error` left: nothing, when it was
/// refused as not empty, not permitted or of the wrong kind before anything was removed.
/// Any other error may follow a removal that ran, as a journal's I/O error can, or a
/// network filesystem's retry or its rename to a name pending deletion.
fn entry_left(error: &OsError) -> Option<Effects> {
    use IoKind::{DirectoryNotEmpty, IsADirectory, NotADirectory, PermissionDenied};
    let refused = matches!(
        error.kind,
        DirectoryNotEmpty | PermissionDenied | IsADirectory | NotADirectory
    );
    refused.then_some(Effects::Unchanged)
}

#[cfg(test)]
mod tests {
    use super::*;
    use skyhook_base::files::Beginning;

    /// A read finds its line, or its byte at once: past the file's end, its end, and past
    /// what the file stated as it opened, where it holds more, the byte itself. One nobody
    /// waits for any more stops looking for its line.
    #[test]
    fn a_seek_finds_its_place_and_stops_once_its_read_is_dropped() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("lines");
        std::fs::write(&path, "one\ntwo\nthree\n").unwrap();
        let open = || crate::fs::open_regular_blocking(&path, u64::MAX).unwrap();
        let (sender, receiver) = tokio::sync::mpsc::channel(1);
        let events: Events<ReadEvent> = Events::new(sender);
        let seek = |from| seek(&mut open(), from, 14, &events);
        assert_eq!(seek(ReadFrom::Line(3)).unwrap(), 8);
        assert_eq!(seek(ReadFrom::Byte(5)).unwrap(), 5);
        assert_eq!(seek(ReadFrom::Byte(99)).unwrap(), 14);
        // The file grows past the length it stated.
        std::fs::write(&path, "one\ntwo\nthree\nfour\n").unwrap();
        assert_eq!(seek(ReadFrom::Byte(17)).unwrap(), 17);
        drop(receiver);
        let dropped = seek(ReadFrom::Line(3)).unwrap_err();
        assert_eq!(dropped.kind(), std::io::ErrorKind::BrokenPipe);
    }

    /// A prefix, a byte budget or a line limit stops the stream itself. The
    /// opening still describes the entire file. A continuation needs the byte
    /// after a line even when its LF landed exactly on a chunk boundary.
    #[test]
    fn a_file_range_sends_only_the_requested_bytes() {
        use crate::op::ReadPage;
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("lines");
        let text = format!("one\n{}\r\ntwo\nthree\n", "x".repeat(CHUNK_BYTES - 2));
        std::fs::write(&path, &text).unwrap();
        let read = |from, end, page| {
            let file = crate::fs::open_regular_blocking(&path, u64::MAX).unwrap();
            let (sender, mut receiver) = tokio::sync::mpsc::channel(8);
            stream(file, ReadRange { from, end, page }, &Events::new(sender)).unwrap();
            let ReadEvent::Opened { length, offset } = receiver.try_recv().unwrap() else {
                panic!("expected opening")
            };
            assert_eq!(length, text.len() as u64);
            let mut sent = Vec::new();
            while let Ok(event) = receiver.try_recv() {
                let ReadEvent::Bytes(bytes) = event else {
                    panic!("expected bytes")
                };
                sent.extend(bytes);
            }
            (offset, sent)
        };
        let page = |bytes| Some(ReadPage { lines: 1, bytes });
        assert_eq!(read(ReadFrom::Start, Some(3), None), (0, b"one".to_vec()));
        let (offset, bytes) = read(ReadFrom::Line(2), None, page(u64::MAX));
        assert_eq!(offset, 4);
        assert_eq!(bytes, &text.as_bytes()[4..4 + CHUNK_BYTES + 1]);
        let at = (CHUNK_BYTES + 4) as u64;
        let from = ReadFrom::Byte(at);
        assert_eq!(read(from, None, page(2)), (at, b"tw".to_vec()));
        assert_eq!(read(from, Some(at + 4), page(12)), (at, b"two\n".to_vec()));
        assert_eq!(read(from, None, page(12)), (at, b"two\nt".to_vec()));
    }

    /// Change the file between measuring it and consuming it. Even when it
    /// outgrows the inline budget, only the preview crosses the connection.
    #[test]
    fn a_read_spills_on_the_bytes_consumed_not_the_length_at_open() {
        let root = tempfile::tempdir().unwrap();
        let spills = root.path().join("spills");
        let local = crate::local::Local::new(root.path().into()).spilling_in(Some(spills.clone()));
        let path = root.path().join("source");
        let inline = 3 * CHUNK_BYTES;
        let head = "€".repeat(inline / 3);
        let log = format!("{head}\n{}end", "more €\n".repeat(CHUNK_BYTES));
        for (opened, actual) in [
            (log.len(), inline),
            (inline, inline + 1),
            (CHUNK_BYTES, log.len()),
        ] {
            std::fs::write(&path, &log.as_bytes()[..opened]).unwrap();
            let file = crate::fs::open_regular_blocking(&path, u64::MAX).unwrap();
            let text = &log[..actual];
            std::fs::write(&path, text).unwrap();
            let (sender, mut receiver) = tokio::sync::mpsc::channel(16);
            let end = capture(
                file,
                &local,
                SpillName::unique(&"session", "content"),
                inline as u64,
                "source".into(),
                &Events::new(sender),
                |error| Failure::at(Operation::Read, Subject::None, error),
            )
            .unwrap();
            assert!(
                matches!(receiver.try_recv(), Ok(ReadEvent::Opened { length, offset: 0 }) if length == opened as u64)
            );
            let mut sent = Vec::new();
            while let Ok(event) = receiver.try_recv() {
                let ReadEvent::Bytes(chunk) = event else {
                    panic!("expected bytes")
                };
                assert!(chunk.len() <= CHUNK_BYTES);
                sent.extend(chunk);
            }
            if actual == inline {
                assert!(matches!(end, ReadEnd::File { .. }));
                assert_eq!(sent, text.as_bytes());
            } else {
                let ReadEnd::Spilled(snapshot) = end else {
                    panic!("expected a snapshot")
                };
                assert_eq!(
                    sent,
                    &text.as_bytes()[..text.floor_char_boundary(2 * CHUNK_BYTES)]
                );
                assert!(snapshot.path.native().starts_with(&spills));
                assert_eq!(snapshot.extent, Extent::default().after(text.as_bytes()));
                assert_eq!(
                    std::fs::read(snapshot.path.native()).unwrap(),
                    text.as_bytes()
                );
            }
        }
    }

    /// Stop taking the preview while the snapshot is staged. Dropping the read
    /// removes that partial file instead of publishing it.
    #[tokio::test]
    async fn dropping_a_read_during_its_preview_discards_the_staged_snapshot() {
        use crate::op::Operation as _;
        use crate::tests::bounded;
        let root = tempfile::tempdir().unwrap();
        let spills = root.path().join("spills");
        let local = crate::local::Local::new(root.path().into()).spilling_in(Some(spills.clone()));
        let path = root.path().join("source");
        std::fs::write(&path, vec![b'x'; 4 * CHUNK_BYTES]).unwrap();
        let read = Read {
            path: TargetPath::new(path.to_string_lossy()),
            workspace: TargetPath::new(root.path().to_string_lossy()),
            mode: ReadMode::Capture {
                inline: 2 * CHUNK_BYTES as u64,
                spill: SpillName::unique(&"session", "content"),
            },
        };
        let (sender, mut receiver) = tokio::sync::mpsc::channel(1);
        let task = tokio::spawn(async move { read.perform(&local, Events::new(sender)).await });
        assert!(matches!(
            bounded(receiver.recv()).await,
            Some(ReadEvent::Opened { .. })
        ));
        let directory = spills.join("session");
        bounded(async {
            while receiver.is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await;
        drop(receiver);
        assert!(bounded(task).await.unwrap().is_err());
        assert_eq!(std::fs::read_dir(directory).unwrap().count(), 0);
    }

    /// A listing with more batches than fit in the channel stops when its reader leaves.
    #[tokio::test]
    async fn dropping_a_listing_after_one_batch_stops_the_read() {
        use crate::op::Operation as _;
        use crate::tests::bounded;
        let root = tempfile::tempdir().unwrap();
        // More than two chunks: one taken, one queued, and more still to send.
        for index in 0..=2 * CHUNK_BYTES / 128 {
            std::fs::write(root.path().join(format!("{index:0128}")), "").unwrap();
        }
        let local = crate::local::Local::new(root.path().into());
        let path = TargetPath::new(root.path().to_string_lossy());
        let read = Read {
            workspace: path.clone(),
            path,
            mode: ReadMode::Directory,
        };
        let (sender, mut receiver) = tokio::sync::mpsc::channel(1);
        let task = tokio::spawn(async move { read.perform(&local, Events::new(sender)).await });
        assert!(matches!(
            bounded(receiver.recv()).await,
            Some(ReadEvent::Entries(entries)) if !entries.is_empty()
        ));
        drop(receiver);
        let failed = bounded(task).await.unwrap().unwrap_err();
        assert_eq!(
            failed.fault,
            io::Error::from(io::ErrorKind::BrokenPipe).into()
        );
    }

    /// An entry removed between its directory's being read and its being looked at is not
    /// listed, where any other failure to look at one fails the listing.
    #[test]
    fn an_entry_removed_as_its_directory_is_listed_is_left_out() {
        let directory = tempfile::tempdir().unwrap();
        let (file, gone) = (directory.path().join("file"), directory.path().join("gone"));
        std::fs::write(&file, "four").unwrap();
        std::fs::write(&gone, "").unwrap();
        std::fs::remove_file(&gone).unwrap();
        assert!(matches!(
            entry_kind(&file),
            Ok(Some(EntryKind::File { bytes: 4 }))
        ));
        assert!(matches!(entry_kind(&gone), Ok(None)));
        assert!(entry_kind(&file.join("below")).is_err());
    }

    /// A directory's directories that a beginning matches are answered by name in name
    /// order, a name that differs only by case another name, a link to a directory among
    /// them wherever it leads, and no file, link to a file or broken link; past a page, the
    /// first of them, saying there are more. A file named as the directory lists none, and
    /// a listing nobody waits for stops.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_directories_a_beginning_matches_are_answered_in_name_order() {
        use crate::target::Target as _;
        use std::os::unix::fs::symlink;
        let (dir, outside) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let at = |name: &str| dir.path().join(name);
        for name in ["beta", "alpha", "Alpha", ".hidden", "with space", "ünï"] {
            std::fs::create_dir(at(name)).unwrap();
        }
        std::fs::write(at("afile"), "").unwrap();
        symlink("alpha", at("alink")).unwrap();
        symlink(outside.path(), at("outside")).unwrap();
        symlink("afile", at("flink")).unwrap();
        symlink("gone", at("broken")).unwrap();
        let local = crate::local::Local::new(std::path::PathBuf::from("/"));
        let listed = async |dir: &Path, beginning: &str| {
            let asked = Subdirectories {
                dir: TargetPath::new(dir.to_str().unwrap()),
                beginning: Beginning(beginning.to_owned()),
            };
            let Ok(answer) = crate::tests::bounded(local.call(asked)).await;
            answer.map(|names| (names.names, names.more))
        };
        let names = |names: &[&str]| {
            let names = names.iter().map(|name| (*name).to_owned());
            Ok((names.collect(), false))
        };
        let all = [
            "Alpha",
            "alink",
            "alpha",
            "beta",
            "outside",
            "with space",
            "ünï",
        ];
        assert_eq!(listed(dir.path(), "").await, names(&all));
        assert_eq!(listed(dir.path(), "a").await, names(&["alink", "alpha"]));
        assert_eq!(listed(dir.path(), "A").await, names(&["Alpha"]));
        assert_eq!(listed(dir.path(), ".").await, names(&[".hidden"]));
        assert_eq!(listed(dir.path(), "x").await, names(&[]));
        assert!(listed(&at("afile"), "").await.is_err());

        // Directories and links to them past a page, after more links to files than a page.
        let many = tempfile::tempdir().unwrap();
        for index in 0..DirectoryNames::MOST + 2 {
            symlink(at("afile"), many.path().join(format!("a{index:03}"))).unwrap();
            let named = many.path().join(format!("d{index:03}"));
            match index % 2 {
                0 => std::fs::create_dir(named).unwrap(),
                _ => symlink(dir.path(), named).unwrap(),
            }
        }
        let first: Vec<_> = (0..DirectoryNames::MOST)
            .map(|index| format!("d{index:03}"))
            .collect();
        assert_eq!(listed(many.path(), "").await, Ok((first.clone(), true)));

        // A link to a directory past a full page, followed or not, says there are more. Made
        // first, it is read last where a directory is read newest first.
        let page = tempfile::tempdir().unwrap();
        symlink(dir.path(), page.path().join("z")).unwrap();
        for name in &first {
            std::fs::create_dir(page.path().join(name)).unwrap();
        }
        assert_eq!(listed(page.path(), "").await, Ok((first, true)));

        // Nobody waits for the answer: the reading stops.
        let (sender, receiver) = tokio::sync::mpsc::channel(1);
        drop(receiver);
        let asked = Subdirectories {
            dir: TargetPath::new(dir.path().to_str().unwrap()),
            beginning: Beginning::default(),
        };
        assert!(subdirectories(asked, &Events::new(sender)).is_err());
    }

    /// A copy whose source does not open leaves its destination as it was, but for the
    /// parents it made to hold it.
    #[tokio::test]
    async fn a_copy_whose_source_fails_leaves_only_the_parents_it_made() {
        use crate::target::Target as _;
        let root = tempfile::tempdir().unwrap();
        let local = crate::local::Local::new(std::path::PathBuf::from("/"));
        let path = |path: &Path| TargetPath::new(path.to_str().unwrap());
        for (destination, effects) in [
            ("copy", Effects::Unchanged),
            ("made/copy", Effects::PartialChange),
        ] {
            let write = Write {
                path: path(&root.path().join(destination)),
                content: Content::Copy(path(root.path())),
                mode: None,
                expected: None,
            };
            let Ok(written) = crate::tests::bounded(local.call(write)).await;
            let failed = written.unwrap_err();
            assert_eq!(
                (failed.fault, failed.effects),
                (Fault::NotRegular, Some(effects))
            );
        }
        assert!(!root.path().join("copy").exists());
    }
}
