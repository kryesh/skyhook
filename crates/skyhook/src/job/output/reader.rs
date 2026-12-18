//! Stateless line reads over immutable or append-only saved fields.
use super::args::{Page, Query};
use super::*;
use super::{json::saved_json, stream::TextField};
use grep_matcher::Matcher as _;
use skyhook_base::files::ReadFrom;
use skyhook_worker::fs::spill::SpillError;
use std::{
    collections::VecDeque,
    io::{BufRead, Cursor},
};
use struson::reader::JsonReader as _;

const READ_AHEAD: usize = 256 * 1024;
const REGEX_LINE_BYTES: usize = skyhook_base::limits::WHOLE_VALUE_BYTES;

/// A pageable field the session holds: a stored capture, or a value held in memory.
pub(super) enum Source {
    Capture(CaptureReader),
    Memory(Cursor<Vec<u8>>),
}

/// The readable extent observed when a page starts; later appends are left for
/// the next page.
#[derive(Clone, Copy)]
pub(super) struct LineIndex {
    pub(super) bytes: u64,
    pub(super) total_lines: usize,
}

impl Read for Source {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Self::Capture(capture) => capture.read(buffer),
            Self::Memory(cursor) => cursor.read(buffer),
        }
    }
}

/// Reads what the session holds of one capture on demand, each fetch in a snapshot of
/// its own: its chunk rows, or the spill file the session moved them to, which a
/// reader that began on the rows goes on in at the same offset.
pub(super) struct CaptureReader {
    reads: crate::session::Reads,
    capture: i64,
    position: u64,
    /// Nothing until the first fetch.
    window: Option<Window>,
    /// The capture's spill file, once a fetch found it there.
    file: Option<skyhook_worker::fs::OpenFile>,
    /// What its target last told of the stream it is keeping, of which the capture
    /// holds the first bytes.
    latest: Option<crate::session::LiveTail>,
}

/// The bytes a reader holds, and the capture's extent its first fetch observed with
/// them. It reads no further, so bytes appended later are left for the next reader
/// and its end needs no fetch of its own.
struct Window {
    extent: crate::session::CaptureExtent,
    start: u64,
    data: Vec<u8>,
}

impl CaptureReader {
    pub(super) fn new(reads: crate::session::Reads, capture: i64) -> Self {
        Self {
            reads,
            capture,
            position: 0,
            window: None,
            file: None,
            latest: None,
        }
    }

    /// This reader, of a capture whose target last told `latest` of its stream.
    pub(super) fn following(mut self, latest: Option<crate::session::LiveTail>) -> Self {
        self.latest = latest;
        self
    }

    /// The capture's extent as this reader observes it: what it reads up to.
    pub(super) fn extent(&mut self) -> std::io::Result<crate::session::CaptureExtent> {
        let window = match self.window.take() {
            Some(window) => window,
            None => self.fetch(None)?,
        };
        let extent = window.extent;
        self.window = Some(window);
        Ok(extent)
    }

    /// The window holding `position`, fetched unless `window` holds it already.
    fn fetch(&mut self, window: Option<Window>) -> std::io::Result<Window> {
        let observed = match window {
            Some(window)
                if self.position >= window.extent.bytes
                    || (window.start..window.start + window.data.len() as u64)
                        .contains(&self.position) =>
            {
                return Ok(window);
            }
            Some(window) => Some(window.extent),
            None => None,
        };
        let (extent, stored) = self
            .reads
            .capture_window(self.capture, self.position, READ_AHEAD, observed)
            .map_err(std::io::Error::other)?;
        let (start, data) = match stored {
            crate::session::Stored::Rows(chunks) => {
                let mut chunks = chunks.into_iter();
                let (start, mut data) = chunks.next().unwrap_or((self.position, Vec::new()));
                for (offset, chunk) in chunks {
                    if offset != start + data.len() as u64 {
                        return Err(changed());
                    }
                    data.extend_from_slice(&chunk);
                }
                (start, data)
            }
            // The file's failures are its spill's, never the session's: its job's
            // to fail with when it is read to be saved.
            crate::session::Stored::File(path) => {
                let data = self.file_window(&path, extent.bytes);
                (self.position, data.map_err(SpillError::At)?)
            }
        };
        Ok(Window {
            extent,
            start,
            data,
        })
    }

    /// The window at `position` of the capture's spill file at `path`, which holds
    /// `bytes`.
    fn file_window(&mut self, path: &std::path::Path, bytes: u64) -> std::io::Result<Vec<u8>> {
        let file = match &mut self.file {
            Some(file) => file,
            None => {
                let opened = skyhook_worker::fs::open_regular_blocking(path, u64::MAX);
                self.file.insert(opened.map_err(|error| match error {
                    skyhook_worker::op::FsError::Os(error) => (&error).into(),
                    error => std::io::Error::other(error),
                })?)
            }
        };
        let wanted = (READ_AHEAD as u64).min(bytes.saturating_sub(self.position));
        let mut data = vec![0; wanted as usize];
        std::io::Seek::seek(file, std::io::SeekFrom::Start(self.position))?;
        file.read_exact(&mut data)?;
        Ok(data)
    }

    /// The last bytes, up to `limit`, of the `bytes` the capture was observed
    /// to hold.
    pub(super) fn end(mut self, bytes: u64, limit: usize) -> std::io::Result<Vec<u8>> {
        if let Some(latest) = &self.latest {
            let text = latest.text.as_bytes();
            return Ok(text[text.len().saturating_sub(limit)..].to_vec());
        }
        self.position = bytes.saturating_sub(limit as u64);
        let mut end = Vec::new();
        let observed = bytes - self.position;
        self.take(observed).read_to_end(&mut end)?;
        Ok(end)
    }

    /// What the capture holds: its rows or file, or with a stream its target is
    /// keeping, all the target has counted of it.
    pub(super) fn index(&self) -> Result<LineIndex, ToolError> {
        let extent = match &self.latest {
            Some(latest) => latest.extent,
            None => (self.reads.capture_extent(self.capture)).map_err(std::io::Error::other)?,
        };
        Ok(LineIndex {
            bytes: extent.bytes,
            total_lines: extent.lines(),
        })
    }

    /// Position the reader at or before the start of one-based `line`, returning
    /// that offset and its line number.
    fn checkpoint(&mut self, line: usize) -> Result<(u64, usize), ToolError> {
        let (offset, line) =
            (self.reads.capture_line(self.capture, line as u64)).map_err(std::io::Error::other)?;
        self.position = offset;
        Ok((offset, usize::try_from(line).unwrap_or(usize::MAX)))
    }
}

impl Read for CaptureReader {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        let held = self.window.take();
        let window = self.fetch(held)?;
        if self.position < window.start {
            return Err(changed());
        }
        let remaining = window.extent.bytes.saturating_sub(self.position);
        let available = (window.data)
            .get((self.position - window.start) as usize..)
            .unwrap_or_default();
        let count = available
            .len()
            .min(buffer.len())
            .min(usize::try_from(remaining).unwrap_or(usize::MAX));
        buffer[..count].copy_from_slice(&available[..count]);
        self.position += count as u64;
        self.window = Some(window);
        Ok(count)
    }
}

fn changed() -> std::io::Error {
    std::io::Error::other("saved output changed while reading")
}

/// The first line of a capture's last page of up to `limit` lines: its trailing
/// whole lines that such a page holds, or its last line when that alone is
/// over one.
pub(super) fn last_page_start(reader: CaptureReader, limit: usize) -> Result<usize, ToolError> {
    let index = reader.index()?;
    // A page's lines take no fewer bytes of it than they have.
    let end = reader.end(index.bytes, CONTENT_BYTES)?;
    let whole = end.len() as u64 == index.bytes;
    let size = |line: &[u8]| line_size(without_terminator(&String::from_utf8_lossy(line)));
    let (_, lines) = preview::trailing_lines(&end, whole, limit, CONTENT_BYTES, size);
    Ok(index.total_lines.saturating_sub(lines.max(1)) + 1)
}

pub(super) fn not_utf8() -> ToolError {
    ToolError::failed("saved output is not UTF-8")
}

/// A line's text without its LF or CRLF terminator.
fn without_terminator(line: &str) -> &str {
    line.strip_suffix('\n')
        .map_or(line, |line| line.strip_suffix('\r').unwrap_or(line))
}

pub(super) fn empty(query: &Query, total: Option<usize>, terminal: bool) -> LinePage {
    let page = query.page();
    let next = (!terminal).then_some((page.start, page.offset));
    response(query, total, PageLines::Text(Vec::new()), next)
}

fn response(
    query: &Query,
    total: Option<usize>,
    lines: PageLines,
    next: Option<(usize, usize)>,
) -> LinePage {
    LinePage {
        field: Some(query.field.clone()),
        lines,
        total_lines: total,
        next_start: next.map(|(start, _)| start),
        next_offset: next.map(|(_, offset)| offset).filter(|offset| *offset != 0),
    }
}

fn invalid_offset() -> ToolError {
    ToolError::invalid_arguments(
        "offset must be within the starting line at a UTF-8 character boundary",
    )
}

/// A text field read forward from a checkpoint, counting the lines it passes.
struct Text<R> {
    reader: R,
    /// The line the next byte belongs to.
    line: usize,
    /// Whether the next byte starts a line. A checkpoint may fall inside its line,
    /// but only before the line a page skips to, so this is exact once it matters.
    line_start: bool,
    /// The field's line count, when its extent was counted up front.
    total: Option<usize>,
    /// The bytes read of it so far.
    consumed: u64,
    /// Whether it is the part of a finished field the session holds, which goes on past
    /// it: a page whose offset runs past it starts past it.
    part: bool,
    /// Whether its bytes start where the page does, at its line and offset.
    placed: bool,
}

impl<R: BufRead> Text<R> {
    fn new(reader: R, line: usize, total: Option<usize>) -> Self {
        Self {
            reader,
            line,
            line_start: true,
            total,
            consumed: 0,
            part: false,
            placed: false,
        }
    }

    /// The text whose bytes start `offset` bytes into `line`, where a page starts.
    fn at(reader: R, line: usize, offset: usize, total: Option<usize>) -> Self {
        Self {
            line_start: offset == 0,
            placed: true,
            ..Self::new(reader, line, total)
        }
    }

    fn part(self) -> Self {
        Self { part: true, ..self }
    }

    /// The next piece of at most `maximum` bytes: up to and including a newline,
    /// or as far as the text goes.
    fn read_piece(&mut self, maximum: usize) -> std::io::Result<Vec<u8>> {
        let mut raw = Vec::new();
        (&mut self.reader)
            .take(maximum as u64)
            .read_until(b'\n', &mut raw)?;
        if let Some(&last) = raw.last() {
            self.line_start = last == b'\n';
            self.line += usize::from(self.line_start);
        }
        self.consumed += raw.len() as u64;
        Ok(raw)
    }

    fn at_end(&mut self) -> std::io::Result<bool> {
        Ok(self.reader.fill_buf()?.is_empty())
    }

    fn skip_to(
        &mut self,
        line: usize,
        cancellation: &super::super::CancellationToken,
    ) -> Result<(), ToolError> {
        // A spill can start far before the page. Count whole buffers without
        // copying lines; only locate individual line ends in the last buffer.
        while self.line < line {
            check_cancelled(cancellation)?;
            let buffer = match self.reader.fill_buf() {
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                result => result?,
            };
            if buffer.is_empty() {
                break;
            }
            let buffer = &buffer[..buffer.len().min(IO_BUFFER_BYTES)];
            let mut ends = memchr::memchr_iter(b'\n', buffer);
            let needed = line - self.line;
            let available = ends.clone().count();
            let bytes = if available < needed {
                buffer.len()
            } else {
                ends.nth(needed - 1).expect("counted line end") + 1
            };
            self.line_start = buffer[bytes - 1] == b'\n';
            self.line += available.min(needed);
            self.consumed += bytes as u64;
            self.reader.consume(bytes);
        }
        Ok(())
    }

    /// Whether `line`, which this text was just skipped to, does not exist.
    fn beyond(&mut self, line: usize) -> std::io::Result<bool> {
        Ok(self.line < line || (self.line_start && self.at_end()?))
    }

    /// The field's line count: as counted, or read through to the end.
    fn total(
        &mut self,
        cancellation: &super::super::CancellationToken,
    ) -> Result<usize, ToolError> {
        if let Some(total) = self.total {
            return Ok(total);
        }
        self.skip_to(usize::MAX, cancellation)?;
        Ok(self.line - usize::from(self.line_start))
    }

    /// Move `offset` bytes into the line, as far as the text goes: whether it got there.
    fn seek_offset(
        &mut self,
        offset: usize,
        cancellation: &super::super::CancellationToken,
    ) -> Result<bool, ToolError> {
        let mut remaining = offset;
        let mut previous = None;
        while remaining > 0 {
            check_cancelled(cancellation)?;
            let buffer = self.reader.fill_buf()?;
            let count = remaining.min(buffer.len());
            if count == 0 {
                return Ok(false);
            }
            if buffer[..count].contains(&b'\n') {
                return Err(invalid_offset());
            }
            previous = Some(buffer[count - 1]);
            self.reader.consume(count);
            self.consumed += count as u64;
            self.line_start = false;
            remaining -= count;
        }
        check_offset_end(previous, self.reader.fill_buf()?.first().copied())?;
        Ok(true)
    }
}

/// An offset may not split a character or a CRLF terminator.
fn check_offset_end(previous: Option<u8>, next: Option<u8>) -> Result<(), ToolError> {
    if next.is_some_and(|byte| byte & 0xc0 == 0x80)
        || (previous == Some(b'\r') && next == Some(b'\n'))
    {
        return Err(invalid_offset());
    }
    Ok(())
}

/// Validate `offset` against a starting line read whole, or as far as it exists.
fn check_offset(raw: &[u8], offset: usize) -> Result<(), ToolError> {
    if offset > raw.len() || raw[..offset].contains(&b'\n') {
        return Err(invalid_offset());
    }
    let previous = offset.checked_sub(1).map(|index| raw[index]);
    check_offset_end(previous, raw.get(offset).copied())
}

/// The bytes of a page's budget a line showing `text` takes: its JSON encoding,
/// rather than an assumed six output bytes per source byte, and its separator.
fn line_size(text: &str) -> usize {
    preview::json_bytes(&text) + 1
}

// Prefer a whole line, and only fragment on an otherwise empty page.
// `budget` is the page's content budget less any per-line framing.
fn fit_line(
    text: &str,
    used: usize,
    budget: usize,
    full_line: bool,
) -> Option<(String, usize, usize)> {
    let maximum = text.floor_char_boundary(budget);
    let full_line = full_line && maximum == text.len();
    let text = &text[..maximum];
    if full_line {
        let size = line_size(text);
        if used + size <= budget {
            return Some((text.to_owned(), text.len(), size));
        }
    }
    if used != 0 {
        return None;
    }
    let mut low = 0;
    let boundaries: Vec<usize> = text
        .char_indices()
        .map(|(i, _)| i)
        .chain(std::iter::once(text.len()))
        .collect();
    let mut high = boundaries.len() - 1;
    while low < high {
        let middle = low + (high - low).div_ceil(2);
        let size = line_size(&text[..boundaries[middle]]);
        if size <= budget {
            low = middle;
        } else {
            high = middle - 1;
        }
    }
    let stop = boundaries[low];
    let value = text[..stop].to_owned();
    let size = line_size(&value);
    Some((value, stop, size))
}

pub(super) fn page(
    text: Option<TextField>,
    query: &Query,
    terminal: bool,
    cancellation: &super::super::CancellationToken,
) -> Result<LinePage, ToolError> {
    match text {
        None => Ok(empty(
            query,
            if terminal { Some(0) } else { None },
            terminal,
        )),
        Some(TextField::Bytes(Source::Capture(capture))) => {
            let index = capture.index()?;
            let ending = match terminal {
                true => Ending::Finished,
                false => Ending::Live,
            };
            Ok(observed(capture, index, query, ending, cancellation)?.0)
        }
        // Finished text is read from its start, and counted by reading to its end.
        Some(TextField::Bytes(Source::Memory(text))) => {
            read(Text::new(text, 1, None), query, terminal, cancellation)
        }
        Some(TextField::Stored(mut json)) => {
            let string = json.reader.next_string_reader().map_err(saved_json)?;
            let reader = BufReader::with_capacity(IO_BUFFER_BYTES, string);
            read(Text::new(reader, 1, None), query, terminal, cancellation)
        }
    }
}

/// A page of a file on the job's target, whose `bytes` start where the page does, read
/// from its byte, or else at the first line the page reads, as its target found it, and
/// whose `lines` its target counted; with how many of the bytes come before where the
/// page's next page starts, for a page of lines, which a search does not count.
pub(super) fn file_page(
    bytes: impl Read,
    (lines, from): (usize, ReadFrom),
    query: &Query,
    terminal: bool,
    cancellation: &super::super::CancellationToken,
) -> Result<(LinePage, Option<u64>), ToolError> {
    let reader = BufReader::with_capacity(IO_BUFFER_BYTES, bytes);
    let page = query.page();
    let text = match from {
        ReadFrom::Byte(_) => Text::at(reader, page.start, page.offset, Some(lines)),
        ReadFrom::Start | ReadFrom::Line(_) => Text::new(reader, first_line(page), Some(lines)),
    };
    paged(text, query, terminal, 0, cancellation)
}

/// A page of what the session holds of a finished field, `source`, as one that goes on
/// past it, read from the byte the page before said it starts at, or else by its line:
/// with where in its bytes the next page starts, for a page of lines.
pub(super) fn part(
    source: Source,
    query: &Query,
    cancellation: &super::super::CancellationToken,
) -> Result<(LinePage, Option<u64>), ToolError> {
    let page = query.page();
    match (source, query.byte.filter(|_| page.matcher.is_none())) {
        (Source::Capture(capture), None) => {
            let index = capture.index()?;
            observed(capture, index, query, Ending::Held, cancellation)
        }
        (Source::Capture(mut capture), Some(byte)) => {
            let index = capture.index()?;
            capture.position = byte;
            let bytes = capture.take(index.bytes.saturating_sub(byte));
            let reader = BufReader::with_capacity(IO_BUFFER_BYTES, bytes);
            let text = Text::at(reader, page.start, page.offset, Some(index.total_lines));
            paged(text.part(), query, false, byte, cancellation)
        }
        (Source::Memory(text), None) => {
            let text = Text::new(text, 1, None).part();
            paged(text, query, false, 0, cancellation)
        }
        (Source::Memory(mut text), Some(byte)) => {
            text.set_position(byte);
            let text = Text::at(text, page.start, page.offset, None).part();
            paged(text, query, false, byte, cancellation)
        }
    }
}

/// Where the bytes a page of saved output reads end.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Ending {
    /// Where the field does, which is finished.
    Finished,
    /// Where it has got to: it may go on.
    Live,
    /// Where the part of a finished field the session holds does: it goes on past it.
    Held,
}

/// A page of saved bytes, read no further than the extent `index` observed as the
/// page started; with where in them the line the next page starts on begins, for a page
/// of lines read from the rows.
fn observed(
    mut capture: CaptureReader,
    mut index: LineIndex,
    query: &Query,
    ending: Ending,
    cancellation: &super::super::CancellationToken,
) -> Result<(LinePage, Option<u64>), ToolError> {
    let page = query.page();
    let terminal = ending == Ending::Finished;
    // Of a stream its target is keeping, the last whole lines are read from what the
    // target last told, and those before from the rows as far as they hold: what lies
    // between is on the target until the command ends.
    if let Some(latest) = capture.latest.take() {
        let text = latest.text.as_bytes();
        let whole = latest.extent.bytes == text.len() as u64;
        let (tail, lines) = preview::trailing_lines(text, whole, usize::MAX, usize::MAX, |_| 0);
        let first = index.total_lines.saturating_sub(lines) + 1;
        if lines > 0 && first_line(page) >= first {
            let total = Some(index.total_lines);
            let text = Text::new(Cursor::new(tail.to_vec()), first, total);
            return Ok((read(text, query, terminal, cancellation)?, None));
        }
        let held = capture.reads.capture_extent(capture.capture);
        index.bytes = held.map_err(std::io::Error::other)?.bytes;
    }
    // Checked against the observed extent before checkpointing: chunks a producer
    // appends later are chosen only for lines past that extent.
    if page.start > index.total_lines {
        let page = match ending {
            Ending::Held => empty(query, None, false),
            Ending::Finished | Ending::Live => beyond(query, index.total_lines, terminal)?,
        };
        return Ok((page, None));
    }
    let (offset, line) = capture.checkpoint(first_line(page))?;
    let observed = index.bytes.saturating_sub(offset);
    let reader = BufReader::with_capacity(IO_BUFFER_BYTES, capture.take(observed));
    let input = Text::new(reader, line, Some(index.total_lines));
    let input = match ending {
        Ending::Held => input.part(),
        Ending::Finished | Ending::Live => input,
    };
    paged(input, query, terminal, offset, cancellation)
}

/// A page of `input`, whose bytes start at byte `at` of their field; with where in them
/// the next page starts, for a page of lines.
fn paged<R: BufRead>(
    input: Text<R>,
    query: &Query,
    terminal: bool,
    at: u64,
    cancellation: &super::super::CancellationToken,
) -> Result<(LinePage, Option<u64>), ToolError> {
    match query.page().matcher {
        Some(_) => Ok((search(input, query, terminal, cancellation)?, None)),
        None => {
            let (page, next) = counted(input, query, terminal, cancellation)?;
            Ok((page, Some(at + next)))
        }
    }
}

fn read<R: BufRead>(
    input: Text<R>,
    query: &Query,
    terminal: bool,
    cancellation: &super::super::CancellationToken,
) -> Result<LinePage, ToolError> {
    match query.page().matcher {
        Some(_) => search(input, query, terminal, cancellation),
        None => Ok(counted(input, query, terminal, cancellation)?.0),
    }
}

/// A page of lines, with how many bytes of `input` come before where its next page
/// starts.
fn counted<R: BufRead>(
    mut input: Text<R>,
    query: &Query,
    terminal: bool,
    cancellation: &super::super::CancellationToken,
) -> Result<(LinePage, u64), ToolError> {
    let page = query.page();
    input.skip_to(page.start, cancellation)?;
    // A page that starts past the part of a field the text is starts past it.
    let past = |input: &Text<R>| Ok((empty(query, None, false), input.consumed));
    if input.beyond(page.start)? {
        if input.part {
            return past(&input);
        }
        let next = input.consumed;
        return Ok((beyond(query, input.total(cancellation)?, terminal)?, next));
    }
    if !input.placed && !input.seek_offset(page.offset, cancellation)? {
        return match input.part {
            true => past(&input),
            false => Err(invalid_offset()),
        };
    }
    let mut next = input.consumed;
    let mut line = page.start;
    let mut offset = page.offset;
    let mut lines = Vec::new();
    let mut used = 0;
    let exhausted = loop {
        if input.at_end()? {
            break true;
        }
        if lines.len() == query.limit {
            break false;
        }
        check_cancelled(cancellation)?;
        let before = input.consumed;
        let mut raw = input.read_piece(CONTENT_BYTES + 4)?;
        let newline = raw.ends_with(b"\n");
        let full = newline || input.at_end()?;
        let valid = match std::str::from_utf8(&raw) {
            Ok(_) => raw.len(),
            Err(error) if error.error_len().is_none() => error.valid_up_to(),
            Err(_) => return Err(not_utf8()),
        };
        if terminal && full && valid < raw.len() {
            return Err(not_utf8());
        }
        // A live trailing CR may become part of CRLF. Keep the returned offset
        // valid if the LF arrives between requests.
        let valid = if !terminal && full && raw.last() == Some(&b'\r') {
            valid.saturating_sub(1)
        } else {
            valid
        };
        let deferred = valid < raw.len();
        raw.truncate(valid);
        if raw.is_empty() {
            break false;
        }
        let piece = without_terminator(std::str::from_utf8(&raw).expect("validated UTF-8"));
        let Some((value, count, size)) = fit_line(piece, used, CONTENT_BYTES, full && !deferred)
        else {
            break false;
        };
        used += size;
        lines.push(value);
        offset += count;
        next = before + count as u64;
        if count < piece.len() || !full || deferred {
            break false;
        }
        if newline {
            line += 1;
            offset = 0;
            next = input.consumed;
        }
    };
    let total = input.total(cancellation)?;
    let page = response(
        query,
        Some(total),
        PageLines::Text(lines),
        if exhausted && terminal {
            None
        } else {
            Some((line, offset))
        },
    );
    Ok((page, next))
}

/// The empty page of a starting line past the end, where only offset 0 is valid.
fn beyond(query: &Query, total: usize, terminal: bool) -> Result<LinePage, ToolError> {
    if query.page().offset != 0 {
        return Err(invalid_offset());
    }
    Ok(empty(query, Some(total), terminal))
}

/// The first line a page reads: its start, or with a pattern, its leading context.
pub(super) fn first_line(page: &Page) -> usize {
    match page.matcher {
        Some(_) => page.start.saturating_sub(page.context).max(1),
        None => page.start,
    }
}

fn search<R: BufRead>(
    mut input: Text<R>,
    query: &Query,
    terminal: bool,
    cancellation: &super::super::CancellationToken,
) -> Result<LinePage, ToolError> {
    let page = query.page();
    let matcher = page.matcher.as_ref().expect("search matcher");
    let mut line = first_line(page);
    input.skip_to(line, cancellation)?;
    // The starting line is validated when it is read, whether or not it matches.
    let mut reached = false;
    let mut lookahead = VecDeque::<(String, bool)>::new();
    let mut after = 0;
    let mut lines = Vec::new();
    let mut used = 0;
    let mut offset = if line == page.start { page.offset } else { 0 };
    let mut exhausted = false;
    loop {
        check_cancelled(cancellation)?;
        if lines.len() >= query.limit {
            break;
        }
        while lookahead.len() <= page.context {
            let starting = line + lookahead.len() == page.start;
            if starting && input.beyond(page.start)? {
                return beyond(query, input.total(cancellation)?, terminal);
            }
            let raw = input.read_piece(REGEX_LINE_BYTES + 1)?;
            if raw.len() > REGEX_LINE_BYTES {
                // Leading context is only read for a starting line that exists; a
                // stored string learns whether it does by reading on to it.
                if line + lookahead.len() < page.start {
                    input.skip_to(page.start, cancellation)?;
                    if input.beyond(page.start)? {
                        return beyond(query, input.total(cancellation)?, terminal);
                    }
                }
                return Err(ToolError::failed(format!(
                    "regex source line exceeds {} MiB; read this field without a pattern",
                    REGEX_LINE_BYTES >> 20
                )));
            }
            if starting {
                check_offset(&raw, page.offset)?;
                reached = true;
            }
            if raw.is_empty() || (!terminal && !raw.ends_with(b"\n")) {
                break;
            }
            let raw = String::from_utf8(raw).map_err(|_| not_utf8())?;
            let text = without_terminator(&raw).to_owned();
            let matched = matcher
                .is_match(text.as_bytes())
                .map_err(ToolError::failed)?;
            lookahead.push_back((text, matched));
        }
        if lookahead.is_empty() {
            exhausted = terminal;
            break;
        }
        if !terminal && lookahead.len() <= page.context {
            break;
        }
        let selected = after > 0 || lookahead.iter().any(|(_, matched)| *matched);
        let (text, matched) = lookahead.front().expect("lookahead");
        offset = if line == page.start { page.offset } else { 0 };
        if line >= page.start && selected {
            let framing = serde_json::to_vec(&NumberedLine {
                line,
                text: String::new(),
            })?
            .len();
            let budget = CONTENT_BYTES - framing;
            let Some((fitted, count, size)) = fit_line(&text[offset..], used, budget, true) else {
                break;
            };
            used += size + framing;
            lines.push(NumberedLine { line, text: fitted });
            if count < text.len() - offset {
                offset += count;
                break;
            }
        }
        after = if *matched {
            page.context
        } else {
            after.saturating_sub(1)
        };
        lookahead.pop_front();
        line += 1;
        offset = if line == page.start { page.offset } else { 0 };
        if terminal && lookahead.is_empty() && input.at_end()? {
            exhausted = true;
            break;
        }
    }
    if !reached {
        return beyond(query, input.total(cancellation)?, terminal);
    }
    if line < page.start {
        line = page.start;
        offset = page.offset;
    }
    let total = input.total(cancellation)?;
    Ok(response(
        query,
        Some(total),
        PageLines::Numbered(lines),
        if exhausted {
            None
        } else {
            Some((line, offset))
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(start: usize, offset: usize) -> Page {
        Page {
            matcher: None,
            context: 0,
            start,
            offset,
        }
    }

    fn query(page: Page) -> Query {
        Query {
            field: "/result/stdout".parse().unwrap(),
            limit: super::args::count(DEFAULT_LIMIT),
            position: super::args::Position::Page(page),
            unit: None,
            byte: None,
        }
    }

    fn selection(start: usize, offset: usize) -> Query {
        query(at(start, offset))
    }

    /// Encode an immutable fixture once, reopening independent raw or stored readers.
    fn saved(text: &str) -> impl Fn(bool) -> Option<TextField> + use<> {
        let json: std::rc::Rc<[u8]> = serde_json::to_vec(text).unwrap().into();
        let text = text.as_bytes().to_vec();
        move |stored| {
            Some(if stored {
                let json = Box::new(Cursor::new(json.clone()));
                TextField::Stored(super::super::stream::JsonField::new(
                    json,
                    Default::default(),
                ))
            } else {
                TextField::Bytes(Source::Memory(Cursor::new(text.clone())))
            })
        }
    }

    /// A string streamed from a stored container pages exactly as its own bytes.
    #[test]
    fn whole_lines_are_preferred_and_large_lines_are_fully_accessible() {
        let escaped = "🦀\"\\";
        let text = format!(
            "{}\n{}\n{}",
            "a".repeat(CONTENT_BYTES / 2),
            "b".repeat(CONTENT_BYTES / 2),
            escaped.repeat((IO_BUFFER_BYTES + CONTENT_BYTES).div_ceil(escaped.len()))
        );
        let source = saved(&text);
        let read =
            |query: &Query, stored| page(source(stored), query, true, &Default::default()).unwrap();
        let mut query = selection(1, 0);
        let mut reconstructed = String::new();
        let mut previous = 1;
        let mut continuations = 0;
        for index in 0..100 {
            let view = read(&query, false);
            if index == 0 {
                assert_eq!(view.lines(), [text.lines().next().unwrap()]);
                assert_eq!((view.next_start, view.next_offset), (Some(2), None));
            }
            assert!(serde_json::to_vec(&view).unwrap().len() <= PAGE_BYTES);
            assert_eq!(view, read(&query, true));
            for (index, row) in view.lines().into_iter().enumerate() {
                let number = (query.page().start + index) as u64;
                if number != previous {
                    reconstructed.push('\n');
                }
                reconstructed.push_str(row);
                previous = number;
            }
            let Some(start) = view.next_start else {
                break;
            };
            continuations += usize::from(start == query.page().start);
            query = selection(start, view.next_offset.unwrap_or(0));
        }
        assert!(continuations > 1);
        assert_eq!(reconstructed, text);
    }

    #[test]
    fn live_search_defers_unfinished_context_and_resumes_without_duplicates() {
        let searching = |start, offset| {
            query(Page {
                matcher: Some(super::super::args::pattern_matcher("ERROR").unwrap()),
                context: 1,
                ..at(start, offset)
            })
        };
        let live = "before\nERROR\npar";
        let source = saved(live);
        let first = page(source(false), &searching(1, 0), false, &Default::default()).unwrap();
        let numbered = |line, text: &str| NumberedLine {
            line,
            text: text.into(),
        };
        assert_eq!(
            first.lines,
            PageLines::Numbered(vec![numbered(1, "before")])
        );
        assert_eq!(first.next_start.unwrap(), 2);
        // The producer appends before the next page is read.
        let text = format!("{live}tial\nlast\n");
        let source = saved(&text);
        let rest = page(source(false), &searching(2, 0), true, &Default::default()).unwrap();
        assert_eq!(
            rest.lines,
            PageLines::Numbered(vec![numbered(2, "ERROR"), numbered(3, "partial")])
        );
        assert!(rest.next_start.is_none());
        let rest = page(source(false), &searching(3, 1), true, &Default::default()).unwrap();
        assert_eq!(rest.lines, PageLines::Numbered(vec![numbered(3, "artial")]));
    }

    /// Offsets are validated at the starting line, whether or not a search
    /// matches it, and a start past the end pages nothing.
    #[test]
    fn offsets_stay_within_the_starting_line_and_past_the_end_is_empty() {
        let source = saved("é\r\nab\n");
        let matcher = super::super::args::pattern_matcher("zzz").unwrap();
        for (stored, matcher) in [false, true]
            .into_iter()
            .flat_map(|stored| [None, Some(matcher.clone())].map(|matcher| (stored, matcher)))
        {
            let read = |start, offset| {
                let query = query(Page {
                    matcher: matcher.clone(),
                    ..at(start, offset)
                });
                page(source(stored), &query, true, &Default::default())
            };
            for (start, offset) in [(1, 1), (1, 3), (2, 3), (3, 1)] {
                let error = read(start, offset).unwrap_err();
                assert_eq!(error.to_string(), invalid_offset().to_string());
            }
            for (start, offset) in [(1, 2), (2, 2)] {
                assert!(read(start, offset).is_ok(), "{start}:{offset}");
            }
            let past = read(3, 0).unwrap();
            assert_eq!((past.total_lines, past.next_start), (Some(2), None));
            assert!(past.lines().is_empty());
        }
    }

    /// Skipping whole buffers and part of a split line still positions the
    /// continuation at the exact byte past the page, including both CRLF bytes.
    #[test]
    fn a_page_after_a_long_prefix_counts_the_bytes_it_skipped() {
        let prefix = "a\nb\r\n".repeat(IO_BUFFER_BYTES / 4);
        let start = prefix.lines().count() + 1;
        let text = format!("{prefix}éone\r\ntwo");
        let source = Source::Memory(Cursor::new(text.as_bytes().to_vec()));
        let query = Query {
            limit: 1,
            ..selection(start, 2)
        };
        let (page, next) = part(source, &query, &Default::default()).unwrap();
        assert_eq!(page.lines(), ["one"]);
        assert_eq!(page.next_start, Some(start + 1));
        assert_eq!(page.total_lines, Some(start + 1));
        assert_eq!(next, Some(text.find("two").unwrap() as u64));
    }

    /// A pattern sees a whole line far longer than any argument a model supplies.
    #[test]
    fn patterns_match_lines_longer_than_a_read_ahead() {
        let line = format!("{}needle\n", "x".repeat(READ_AHEAD));
        let source = saved(&line);
        let matcher = super::super::args::pattern_matcher("needle").unwrap();
        for stored in [false, true] {
            let query = query(Page {
                matcher: Some(matcher.clone()),
                ..at(1, 0)
            });
            let found = page(source(stored), &query, true, &Default::default()).unwrap();
            assert_eq!(found.lines().len(), 1, "stored: {stored}");
        }
    }

    /// A running job's capture, appended one chunk per string.
    async fn captured(
        chunks: &[&str],
    ) -> (
        tempfile::TempDir,
        crate::job::JobManager,
        super::super::Output,
        i64,
    ) {
        let (root, manager, id) = super::super::tests::fixture(None).await;
        let output = manager.test_output(id).await;
        let field = FieldPointer::result().property("stdout");
        let capture = (output.db).create_capture(output.run(), &field, CaptureKind::Text);
        let capture = capture.unwrap().unwrap();
        append(&output, capture, chunks);
        (root, manager, output, capture)
    }

    fn append(output: &super::super::Output, capture: i64, chunks: &[&str]) {
        let mut extent = output.reads.capture_extent(capture).unwrap();
        for chunk in chunks {
            extent = (output.db)
                .append_capture(capture, extent, chunk.as_bytes())
                .unwrap();
        }
    }

    #[tokio::test]
    async fn readers_leave_appended_rows_for_the_next_reader() {
        let (_root, _manager, output, capture) = captured(&[]).await;
        let reader = || CaptureReader::new(output.reads.clone(), capture);
        let mut empty = reader();
        assert_eq!(empty.read(&mut [0; 1]).unwrap(), 0);

        append(&output, capture, &["one\n"]);
        let mut first = reader();
        let extent = first.extent().unwrap();
        assert_eq!(reader().end(extent.bytes, 2).unwrap(), b"e\n");

        let middle = "x".repeat(READ_AHEAD);
        append(&output, capture, &[&middle, "two"]);
        let mut growing = reader();
        assert_eq!(growing.extent().unwrap().lines(), 2);
        append(&output, capture, &[" more\n"]);

        let text = |mut reader: CaptureReader| {
            let mut text = String::new();
            reader.read_to_string(&mut text).unwrap();
            text
        };
        assert_eq!(text(empty), "");
        assert_eq!(text(first), "one\n");
        assert_eq!(text(growing), format!("one\n{middle}two"));
        assert_eq!(text(reader()), format!("one\n{middle}two more\n"));
    }

    #[tokio::test]
    async fn a_reader_of_a_discarded_capture_does_not_read_its_replacement() {
        let (_root, _manager, output, _) = captured(&["original"]).await;
        let field = FieldPointer::result().property("stdout");
        let mut reader = output.test_saved().held(&field).unwrap();
        output.test_capture(field.as_str(), CaptureKind::Text, b"replacement");
        assert_eq!(reader.read(&mut [0; 1]).unwrap(), 0);
        assert_eq!(output.test_bytes(field.as_str()).unwrap(), b"replacement");
    }

    /// A capture that passes the saved-field limit moves from its rows to a file of
    /// its user's alone, where it goes on growing. A reader that began on the rows
    /// goes on in the file, as far as it first observed; later readers read the file.
    /// A capture whose file cannot be made keeps the rows it had.
    #[tokio::test]
    async fn a_capture_past_the_limit_moves_to_a_file_under_its_readers() {
        let (root, manager, id) = super::super::tests::fixture(None).await;
        let mut output = manager.test_output(id).await;
        let line = format!("{}\n", "x".repeat(1023));
        output.spill.bytes = 400 * 1024;
        let field = FieldPointer::result().property("stdout");
        let create = |output: &super::super::Output, field: &FieldPointer| {
            crate::job::output::tests::StoredCapture::reserve(output, field, CaptureKind::Text)
                .unwrap()
        };
        let mut writer = create(&output, &field);
        writer.append(line.repeat(300).as_bytes()).unwrap();
        let capture = output.test_saved().captures[&field].id;
        let reader = || CaptureReader::new(output.reads.clone(), capture);
        let (paging, index) = (reader(), reader().index().unwrap());
        let mut reading = reader();
        reading.read_exact(&mut [0; 10]).unwrap();

        writer.append(line.repeat(200).as_bytes()).unwrap();
        let (extent, stored) = output.reads.capture_window(capture, 0, 1, None).unwrap();
        let crate::session::Stored::File(file) = stored else {
            panic!("the capture is a file")
        };
        assert!(file.starts_with(root.path().join("spills")));
        assert_eq!(extent.bytes, std::fs::metadata(&file).unwrap().len());
        assert_eq!((extent.bytes, extent.newlines), (500 * 1024, 500));
        let mode = std::os::unix::fs::PermissionsExt::mode(&file.metadata().unwrap().permissions());
        assert_eq!(mode & 0o777, 0o600);

        let mut rest = Vec::new();
        reading.read_to_end(&mut rest).unwrap();
        assert_eq!(rest.len(), 300 * 1024 - 10);
        let cancellation = Default::default();
        let (observed, _) = observed(
            paging,
            index,
            &selection(300, 0),
            Ending::Live,
            &cancellation,
        )
        .unwrap();
        assert_eq!(
            (observed.lines().len(), observed.total_lines),
            (1, Some(300))
        );
        let later = TextField::Bytes(Source::Capture(reader()));
        let later = page(Some(later), &selection(500, 0), false, &cancellation).unwrap();
        assert_eq!(
            (later.lines(), later.total_lines),
            (vec![line.trim_end()], Some(500))
        );

        // No other place is tried: the write that needed the file fails, telling
        // its tool why.
        output.spill.root = Some(file.clone());
        let kept = FieldPointer::result().property("stderr");
        let mut writer = create(&output, &kept);
        writer.append(line.repeat(300).as_bytes()).unwrap();
        let failed = writer.append(line.repeat(200).as_bytes()).unwrap_err();
        let failed = ToolError::io(failed).to_string();
        assert_eq!(failed, "execute failed: not a directory");
        let held = output.test_bytes("/result/stderr").unwrap();
        assert!((300 * 1024..=400 * 1024).contains(&held.len()));
    }

    /// While its target keeps a stream past the capture's rows, the capture reads as
    /// all the target has counted: its first lines from the rows, its last from what
    /// the target last told, and nothing yet of the lines between.
    #[tokio::test]
    async fn a_stream_its_target_is_keeping_reads_at_both_ends_as_it_runs() {
        let (_root, _manager, output, capture) = captured(&["one\ntwo\n", "thr"]).await;
        let latest = crate::session::LiveTail {
            extent: crate::session::CaptureExtent {
                bytes: 4096,
                newlines: 100,
                ends_line: true,
            },
            text: "98\nline 99\nline 100\n".into(),
        };
        let reader =
            || CaptureReader::new(output.reads.clone(), capture).following(Some(latest.clone()));
        let read = |start| {
            let field = TextField::Bytes(Source::Capture(reader()));
            page(
                Some(field),
                &selection(start, 0),
                false,
                &Default::default(),
            )
            .unwrap()
        };
        let last = read(99);
        assert_eq!(last.lines(), ["line 99", "line 100"]);
        assert_eq!((last.total_lines, last.next_start), (Some(100), Some(101)));
        let first = read(1);
        assert_eq!(first.lines(), ["one", "two", "thr"]);
        assert_eq!((first.total_lines, first.next_start), (Some(100), Some(3)));
        let between = read(50);
        assert!(between.lines().is_empty());
        assert_eq!(
            (between.total_lines, between.next_start),
            (Some(100), Some(50))
        );
        assert_eq!(last_page_start(reader(), 1).unwrap(), 100);

        // A line longer than what the target last told starts where the rows hold it.
        let (_root, _manager, output, capture) = captured(&["begins"]).await;
        let latest = crate::session::LiveTail {
            extent: crate::session::CaptureExtent {
                bytes: 4096,
                newlines: 0,
                ends_line: false,
            },
            text: "latest".into(),
        };
        let reader = CaptureReader::new(output.reads.clone(), capture).following(Some(latest));
        let field = TextField::Bytes(Source::Capture(reader));
        let line = page(Some(field), &selection(1, 0), false, &Default::default()).unwrap();
        assert_eq!(line.lines(), ["begins"]);
        assert_eq!((line.next_start, line.next_offset), (Some(1), Some(6)));
    }

    /// A capture page starts from the checkpoint of the first line it reads, a
    /// search's leading context included, whether chunks end at lines or split them.
    #[tokio::test]
    async fn capture_pages_checkpoint_at_their_first_line() {
        let numbered = |line, text: &str| NumberedLine {
            line,
            text: text.into(),
        };
        for chunks in [
            &["one\n", "two\n", "three\n", "four\n"][..],
            &["one\nt", "wo\nthr", "ee\nfour\n"],
        ] {
            let (_root, _manager, output, capture) = captured(chunks).await;
            let read = |start, context, limit, pattern: bool| {
                let query = Query {
                    limit,
                    ..query(Page {
                        matcher: pattern.then(|| super::super::args::pattern_matcher(".").unwrap()),
                        context,
                        ..at(start, 0)
                    })
                };
                let source = Source::Capture(CaptureReader::new(output.reads.clone(), capture));
                page(
                    Some(TextField::Bytes(source)),
                    &query,
                    true,
                    &Default::default(),
                )
                .unwrap()
            };
            let plain = read(3, 0, super::args::count(DEFAULT_LIMIT), false);
            assert_eq!(plain.lines(), ["three", "four"]);
            assert_eq!(plain.total_lines, Some(4));
            let found = read(3, 2, super::args::count(DEFAULT_LIMIT), true);
            let expected = vec![numbered(3, "three"), numbered(4, "four")];
            assert_eq!(found.lines, PageLines::Numbered(expected));
            let first = read(3, 2, 1, true);
            assert_eq!(first.lines, PageLines::Numbered(vec![numbered(3, "three")]));
            assert_eq!(first.next_start, Some(4));
            let rest = read(4, 2, 1, true);
            assert_eq!(rest.lines, PageLines::Numbered(vec![numbered(4, "four")]));
            assert_eq!(rest.next_start, None);
        }
    }

    /// A page reads the extent observed as it started; chunks appended since, even
    /// ones holding lines it asks for, are left for the next page.
    #[tokio::test]
    async fn pages_stop_at_the_extent_observed_as_they_start() {
        let (_root, _manager, output, capture) = captured(&[]).await;
        let source = || CaptureReader::new(output.reads.clone(), capture);
        let cancellation = Default::default();
        let before = source().index().unwrap();
        append(&output, capture, &["one\n", "tw"]);
        let partial = source().index().unwrap();
        append(&output, capture, &["o\n", "three\n", "four\n"]);
        let read = |index, start, offset| {
            observed(
                source(),
                index,
                &selection(start, offset),
                Ending::Live,
                &cancellation,
            )
            .map(|(page, _)| page)
        };
        let error = read(before, 4, 1).unwrap_err();
        assert_eq!(error.to_string(), invalid_offset().to_string());
        let past = read(before, 4, 0).unwrap();
        assert_eq!((past.total_lines, past.next_start), (Some(0), Some(4)));
        let past = read(partial, 4, 0).unwrap();
        assert!(past.lines().is_empty());
        let live = read(partial, 1, 0).unwrap();
        assert_eq!(live.lines(), ["one", "tw"]);
        assert_eq!((live.total_lines, live.next_start), (Some(2), Some(2)));
        assert_eq!(live.next_offset, Some(2));
    }
}
