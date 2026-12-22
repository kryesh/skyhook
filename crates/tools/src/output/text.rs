//! Stateless line selection over immutable or append-only text. Saved fields
//! held by a session and files held by the root use the same reader.
use super::preview::{CONTENT_BYTES, json_bytes};
use super::products::NumberedLine;
use grep_matcher::Matcher as _;
use grep_regex::RegexMatcher;
use serde::{Deserialize, Serialize};
use skyhook_base::limits::WHOLE_VALUE_BYTES as REGEX_LINE_BYTES;
use std::{
    collections::VecDeque,
    io::{self, BufRead, BufReader, Read, Seek},
};
use tokio_util::sync::CancellationToken;

use skyhook_worker::{
    fs::OpenFile,
    op::{Extent, FsError, line_matcher},
};

pub const PIECE_BYTES: usize = CONTENT_BYTES + 4;
pub const IO_BUFFER_BYTES: usize = 64 * 1024;

#[derive(Debug, Deserialize, Serialize)]
pub struct Selection {
    pub start: usize,
    pub offset: usize,
    pub context: usize,
    pub limit: usize,
    pub terminal: bool,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct FilePage {
    pub extent: Extent,
    pub selection: Selection,
    pub byte: Option<u64>,
    pub pattern: Option<String>,
}

#[derive(Debug, Deserialize, Serialize)]
pub enum Lines {
    Text(Vec<String>),
    Numbered(Vec<NumberedLine>),
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Page {
    pub lines: Lines,
    pub total: Option<usize>,
    pub next: Option<(usize, usize)>,
    /// Bytes to the next page from the start of the input, for consecutive lines.
    pub byte: Option<u64>,
}

#[derive(Debug, Deserialize, Serialize)]
pub enum Refusal {
    Unavailable,
    InvalidOffset,
    InvalidUtf8,
    LineTooLong,
    Cancelled,
}

#[derive(Debug)]
pub enum Error {
    Read(io::Error),
    Refused(Refusal),
}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        Self::Read(error)
    }
}

impl FilePage {
    /// Open on the target, through the guard appropriate to the caller. Even a
    /// prefix needs the recorded length. Never include a subsequent append.
    pub async fn read(
        self,
        open: impl FnOnce() -> Result<OpenFile, FsError> + Send + 'static,
    ) -> Result<Page, Refusal> {
        let stop = CancellationToken::new();
        let _cancel = stop.clone().drop_guard();
        skyhook_base::blocking(move || {
            let mut file = open().map_err(|_| Refusal::Unavailable)?;
            if file.opening_length() < self.extent.bytes {
                return Err(Refusal::Unavailable);
            }
            let matcher = self
                .pattern
                .as_deref()
                .map(|pattern| line_matcher().build(pattern))
                .transpose()
                .map_err(|_| Refusal::Unavailable)?;
            let placed = self.byte.filter(|_| matcher.is_none());
            let at = placed.unwrap_or(0).min(self.extent.bytes);
            if at != 0 {
                file.seek(io::SeekFrom::Start(at))
                    .map_err(|_| Refusal::Unavailable)?;
            }
            let reader =
                BufReader::with_capacity(IO_BUFFER_BYTES, file.take(self.extent.bytes - at));
            let total = Some(self.extent.lines());
            let input = match placed {
                Some(_) => Text::at(reader, self.selection.start, self.selection.offset, total),
                None => Text::new(reader, 1, total),
            };
            let mut page = input
                .select(&self.selection, matcher.as_ref(), &stop)
                .map_err(|error| match error {
                    Error::Read(_) => Refusal::Unavailable,
                    Error::Refused(why) => why,
                })?;
            page.byte = page.byte.map(|byte| at + byte);
            Ok(page)
        })
        .await
    }
}

fn check_cancelled(stop: &CancellationToken) -> Result<(), Error> {
    if stop.is_cancelled() {
        Err(Error::Refused(Refusal::Cancelled))
    } else {
        Ok(())
    }
}

impl Selection {
    /// A search needs leading context even when continuing from a later line.
    pub fn first_line(&self) -> usize {
        self.start.saturating_sub(self.context).max(1)
    }

    pub fn empty(&self, total: Option<usize>) -> Page {
        Page {
            lines: Lines::Text(Vec::new()),
            total,
            next: (!self.terminal).then_some((self.start, self.offset)),
            byte: None,
        }
    }

    /// Past the end only offset zero is valid.
    pub fn beyond(&self, total: usize) -> Result<Page, Error> {
        if self.offset != 0 {
            return Err(Error::Refused(Refusal::InvalidOffset));
        }
        Ok(self.empty(Some(total)))
    }
}

/// A text field read forward from a checkpoint, counting the lines it passes.
pub struct Text<R> {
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
    pub fn select(
        self,
        selection: &Selection,
        matcher: Option<&RegexMatcher>,
        stop: &CancellationToken,
    ) -> Result<Page, Error> {
        match matcher {
            Some(matcher) => search(self, selection, matcher, stop),
            None => counted(self, selection, stop),
        }
    }

    pub fn new(reader: R, line: usize, total: Option<usize>) -> Self {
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
    pub fn at(reader: R, line: usize, offset: usize, total: Option<usize>) -> Self {
        Self {
            line_start: offset == 0,
            placed: true,
            ..Self::new(reader, line, total)
        }
    }

    pub fn part(self) -> Self {
        Self { part: true, ..self }
    }

    /// The next piece of at most `maximum` bytes: up to and including a newline,
    /// or as far as the text goes.
    fn read_piece(
        &mut self,
        maximum: usize,
        raw: &mut Vec<u8>,
        stop: &CancellationToken,
    ) -> Result<(), Error> {
        raw.clear();
        loop {
            let limit = (maximum - raw.len()).min(IO_BUFFER_BYTES);
            let read = (&mut self.reader)
                .take(limit as u64)
                .read_until(b'\n', raw)?;
            if read < limit || raw.len() == maximum || raw.ends_with(b"\n") {
                break;
            }
            check_cancelled(stop)?;
        }
        if let Some(&last) = raw.last() {
            self.line_start = last == b'\n';
            self.line += usize::from(self.line_start);
        }
        self.consumed += raw.len() as u64;
        Ok(())
    }

    fn at_end(&mut self) -> std::io::Result<bool> {
        Ok(self.reader.fill_buf()?.is_empty())
    }

    fn skip_to(&mut self, line: usize, cancellation: &CancellationToken) -> Result<(), Error> {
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
    fn total(&mut self, cancellation: &CancellationToken) -> Result<usize, Error> {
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
        cancellation: &CancellationToken,
    ) -> Result<bool, Error> {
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
                return Err(Error::Refused(Refusal::InvalidOffset));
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
fn check_offset_end(previous: Option<u8>, next: Option<u8>) -> Result<(), Error> {
    if next.is_some_and(|byte| byte & 0xc0 == 0x80)
        || (previous == Some(b'\r') && next == Some(b'\n'))
    {
        return Err(Error::Refused(Refusal::InvalidOffset));
    }
    Ok(())
}

/// Validate `offset` against a starting line read whole, or as far as it exists.
fn check_offset(raw: &[u8], offset: usize) -> Result<(), Error> {
    if offset > raw.len() || raw[..offset].contains(&b'\n') {
        return Err(Error::Refused(Refusal::InvalidOffset));
    }
    let previous = offset.checked_sub(1).map(|index| raw[index]);
    check_offset_end(previous, raw.get(offset).copied())
}

/// The bytes of a page's budget a line showing `text` takes: its JSON encoding,
/// rather than an assumed six output bytes per source byte, and its separator.
pub fn line_size(text: &str) -> usize {
    json_bytes(&text) + 1
}

// Prefer a whole line, and only fragment on an otherwise empty page.
// `budget` is the page's content budget less any per-line framing.
fn fit_line(text: &str, used: usize, budget: usize, full_line: bool) -> Option<(usize, usize)> {
    let maximum = text.floor_char_boundary(budget);
    let full_line = full_line && maximum == text.len();
    let text = &text[..maximum];
    if full_line {
        let size = line_size(text);
        if used + size <= budget {
            return Some((text.len(), size));
        }
    }
    if used != 0 {
        return None;
    }
    // Charge only the unmeasured suffix at each step: the JSON cost of
    // adjoining fragments is additive apart from the quotes and separator.
    let framing = line_size("");
    let (mut low, mut high) = (0, text.len());
    let mut size = framing;
    while low < high {
        let middle = text.ceil_char_boundary(low + (high - low).div_ceil(2));
        let extra = line_size(&text[low..middle]) - framing;
        if size + extra <= budget {
            size += extra;
            low = middle;
        } else {
            high = text.floor_char_boundary(middle - 1);
        }
    }
    Some((low, size))
}

/// A line's text without its LF or CRLF terminator.
pub fn without_terminator(line: &str) -> &str {
    line.strip_suffix('\n')
        .map_or(line, |line| line.trim_suffix('\r'))
}

fn counted<R: BufRead>(
    mut input: Text<R>,
    page: &Selection,
    cancellation: &CancellationToken,
) -> Result<Page, Error> {
    let terminal = page.terminal;
    input.skip_to(page.start, cancellation)?;
    // A page that starts past the part of a field the text is starts past it.
    let past = |input: &Text<R>| {
        Ok(Page {
            byte: Some(input.consumed),
            ..page.empty(None)
        })
    };
    if input.beyond(page.start)? {
        if input.part {
            return past(&input);
        }
        let next = input.consumed;
        return Ok(Page {
            byte: Some(next),
            ..page.beyond(input.total(cancellation)?)?
        });
    }
    if !input.placed && !input.seek_offset(page.offset, cancellation)? {
        return match input.part {
            true => past(&input),
            false => Err(Error::Refused(Refusal::InvalidOffset)),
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
        if lines.len() == page.limit {
            break false;
        }
        check_cancelled(cancellation)?;
        let before = input.consumed;
        let mut raw = Vec::new();
        input.read_piece(PIECE_BYTES, &mut raw, cancellation)?;
        let newline = raw.ends_with(b"\n");
        let full = newline || input.at_end()?;
        let bytes = raw.len();
        let mut text = match String::from_utf8(raw) {
            Ok(text) => text,
            Err(error) if !(terminal && full) && error.utf8_error().error_len().is_none() => {
                let valid = error.utf8_error().valid_up_to();
                let mut raw = error.into_bytes();
                raw.truncate(valid);
                String::from_utf8(raw).expect("validated UTF-8")
            }
            Err(_) => return Err(Error::Refused(Refusal::InvalidUtf8)),
        };
        // A live trailing CR may become part of CRLF. Keep the returned offset
        // valid if the LF arrives between requests.
        if !terminal && full && text.len() == bytes && text.ends_with('\r') {
            text.pop();
        }
        if text.is_empty() {
            break false;
        }
        let complete = full && text.len() == bytes;
        let piece = without_terminator(&text);
        let Some((count, size)) = fit_line(piece, used, CONTENT_BYTES, complete) else {
            break false;
        };
        let fragment = count < piece.len() || !complete;
        text.truncate(count);
        used += size;
        lines.push(text);
        offset += count;
        next = before + count as u64;
        if fragment {
            break false;
        }
        if newline {
            line += 1;
            offset = 0;
            next = input.consumed;
        }
    };
    let total = input.total(cancellation)?;
    Ok(Page {
        lines: Lines::Text(lines),
        total: Some(total),
        next: (!(exhausted && terminal)).then_some((line, offset)),
        byte: Some(next),
    })
}

fn search<R: BufRead>(
    mut input: Text<R>,
    page: &Selection,
    matcher: &RegexMatcher,
    cancellation: &CancellationToken,
) -> Result<Page, Error> {
    let terminal = page.terminal;
    let mut line = page.first_line();
    let mut raw = Vec::new();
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
        if lines.len() >= page.limit {
            break;
        }
        while lookahead.len() <= page.context {
            check_cancelled(cancellation)?;
            let starting = line + lookahead.len() == page.start;
            if starting && input.beyond(page.start)? {
                return page.beyond(input.total(cancellation)?);
            }
            input.read_piece(REGEX_LINE_BYTES + 1, &mut raw, cancellation)?;
            if raw.len() > REGEX_LINE_BYTES {
                // Leading context is only read for a starting line that exists; a
                // stored string learns whether it does by reading on to it.
                if line + lookahead.len() < page.start {
                    input.skip_to(page.start, cancellation)?;
                    if input.beyond(page.start)? {
                        return page.beyond(input.total(cancellation)?);
                    }
                }
                return Err(Error::Refused(Refusal::LineTooLong));
            }
            if starting {
                check_offset(&raw, page.offset)?;
                reached = true;
            }
            if raw.is_empty() || (!terminal && !raw.ends_with(b"\n")) {
                break;
            }
            let mut text = String::from_utf8(std::mem::take(&mut raw))
                .map_err(|_| Error::Refused(Refusal::InvalidUtf8))?;
            text.truncate(without_terminator(&text).len());
            let matched = matcher
                .is_match(text.as_bytes())
                .expect("infallible regex matcher");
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
            let framing = json_bytes(&NumberedLine {
                line,
                text: String::new(),
            });
            let budget = CONTENT_BYTES - framing;
            let Some((count, size)) = fit_line(&text[offset..], used, budget, true) else {
                break;
            };
            used += size + framing;
            lines.push(NumberedLine {
                line,
                text: text[offset..offset + count].to_owned(),
            });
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
        raw = lookahead.pop_front().expect("lookahead").0.into_bytes();
        line += 1;
        offset = if line == page.start { page.offset } else { 0 };
        if terminal && lookahead.is_empty() && input.at_end()? {
            exhausted = true;
            break;
        }
    }
    if !reached {
        return page.beyond(input.total(cancellation)?);
    }
    if line < page.start {
        line = page.start;
        offset = page.offset;
    }
    let total = input.total(cancellation)?;
    Ok(Page {
        lines: Lines::Numbered(lines),
        total: Some(total),
        next: (!exhausted).then_some((line, offset)),
        byte: None,
    })
}
