//! Stateless line reads over immutable or append-only saved fields.
use super::args::Query;
use super::*;
use crate::session::CaptureExtent;
use skyhook_base::files::ReadFrom;
use skyhook_tools::output::page::{self, failed};
pub(super) use skyhook_tools::output::page::{empty, refused, response};
use skyhook_tools::output::text::{PIECE_BYTES, Text, line_size, without_terminator};
use skyhook_worker::{
    fs::spill::SpillError,
    op::{ReadPage, ReadRange},
};

const READ_AHEAD: usize = 256 * 1024;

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
    extent: CaptureExtent,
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
    pub(super) fn extent(&mut self) -> std::io::Result<CaptureExtent> {
        Ok(self.window()?.extent)
    }

    /// The window holding `position`, fetched only on a miss.
    fn window(&mut self) -> std::io::Result<&Window> {
        let position = self.position;
        let observed = match self.window.take() {
            Some(window)
                if position >= window.extent.bytes
                    || (window.start..window.start + window.data.len() as u64)
                        .contains(&position) =>
            {
                return Ok(self.window.insert(window));
            }
            Some(window) => Some(window.extent),
            None => None,
        };
        let (extent, stored) = self
            .reads
            .capture_window(self.capture, position, READ_AHEAD, observed)
            .map_err(std::io::Error::other)?;
        let (start, data) = match stored {
            crate::session::Stored::Rows(chunks) => join(chunks, position)?,
            // The file's failures are its spill's, never the session's: its job's
            // to fail with when it is read to be saved.
            crate::session::Stored::File(path) => {
                let data = self.file_window(&path, extent.bytes);
                (position, data.map_err(SpillError::At)?)
            }
        };
        Ok(self.window.insert(Window {
            extent,
            start,
            data,
        }))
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
    pub(super) fn end(&mut self, bytes: u64, limit: usize) -> std::io::Result<Vec<u8>> {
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

    /// The last line starts before the preview window. A target reports
    /// where its tail starts; locally look back only to the preceding newline.
    fn last_line_bytes(
        &mut self,
        extent: CaptureExtent,
        held: usize,
        cancellation: &super::super::CancellationToken,
    ) -> Result<u64, ToolError> {
        if let Some(latest) = &self.latest {
            let text = latest.text.as_bytes();
            return Ok(match memchr::memrchr(b'\n', &text[..text.len() - held]) {
                Some(at) => (text.len() - at - 1) as u64,
                None => latest.offset + text.len() as u64,
            });
        }
        let mut before = extent.bytes - held as u64;
        while extent.lines() > 1 && before > 0 {
            check_cancelled(cancellation)?;
            self.position = before.saturating_sub(READ_AHEAD as u64);
            let window = self.window()?;
            let block = window
                .data
                .get(..(before - window.start) as usize)
                .ok_or_else(changed)?;
            if let Some(at) = memchr::memrchr(b'\n', block) {
                return Ok(extent.bytes - window.start - at as u64 - 1);
            }
            before = window.start;
        }
        Ok(extent.bytes)
    }

    /// What the capture holds: its rows or file, or with a stream its target is
    /// keeping, all the target has counted of it.
    pub(super) fn page_extent(&self) -> std::io::Result<CaptureExtent> {
        match &self.latest {
            Some(latest) => Ok(latest.extent),
            None => self
                .reads
                .capture_extent(self.capture)
                .map_err(std::io::Error::other),
        }
    }

    /// The offset and line number at or before the start of one-based `line`.
    fn checkpoint(&self, line: usize) -> Result<(u64, usize), ToolError> {
        let (offset, line) =
            (self.reads.capture_line(self.capture, line as u64)).map_err(std::io::Error::other)?;
        Ok((offset, usize::try_from(line).unwrap_or(usize::MAX)))
    }
}

impl Read for CaptureReader {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        let position = self.position;
        let window = self.window()?;
        let relative = position.checked_sub(window.start).ok_or_else(changed)?;
        let remaining = window.extent.bytes.saturating_sub(position);
        let available = (window.data).get(relative as usize..).unwrap_or_default();
        let count = available
            .len()
            .min(buffer.len())
            .min(usize::try_from(remaining).unwrap_or(usize::MAX));
        buffer[..count].copy_from_slice(&available[..count]);
        self.position += count as u64;
        Ok(count)
    }
}

pub(super) fn join(chunks: Vec<(u64, Vec<u8>)>, position: u64) -> std::io::Result<(u64, Vec<u8>)> {
    let mut chunks = chunks.into_iter();
    let (start, mut data) = chunks.next().unwrap_or((position, Vec::new()));
    if position < start {
        return Err(changed());
    }
    for (offset, chunk) in chunks {
        if offset != start + data.len() as u64 {
            return Err(changed());
        }
        data.extend_from_slice(&chunk);
    }
    Ok((start, data))
}

fn changed() -> std::io::Error {
    std::io::Error::other("saved output changed while reading")
}

/// The first line of a capture's last page of up to `limit` lines: its trailing
/// whole lines that such a page holds, or its last line when that alone is
/// over one.
pub(super) fn last_page_start(mut reader: CaptureReader, limit: usize) -> Result<usize, ToolError> {
    let extent = reader.page_extent()?;
    // A page's lines take no fewer bytes of it than they have.
    let end = reader.end(extent.bytes, CONTENT_BYTES)?;
    let (_, lines) = last_lines(&end, extent, limit, CONTENT_BYTES);
    Ok(extent.lines().saturating_sub(lines.max(1)) + 1)
}

fn last_lines(end: &[u8], extent: CaptureExtent, limit: usize, budget: usize) -> (&[u8], usize) {
    let whole = end.len() as u64 == extent.bytes;
    let size = |line: &[u8]| line_size(without_terminator(&String::from_utf8_lossy(line)));
    preview::trailing_lines(end, whole, limit, budget, size)
}

/// Read the page directly from the bounded tail. Looking up its first line
/// again could scan a whole spill file or follow a newer tail on the target.
pub(super) fn latest(
    mut reader: CaptureReader,
    mut args: OutputArgs,
    budget: usize,
    cancellation: &super::super::CancellationToken,
) -> Result<Option<LinePage>, ToolError> {
    let extent = reader.page_extent()?;
    let end = reader.end(extent.bytes, budget)?;
    let (tail, lines) = last_lines(&end, extent, args::count(LIVE_LINES), budget);
    let tail = if lines == 0 {
        let start = memchr::memrchr(b'\n', end.trim_suffix(b"\n")).map_or(0, |at| at + 1);
        let Some(suffix) = fit_suffix(&end[start..], budget) else {
            return Ok(None);
        };
        let bytes = if start > 0 {
            (end.len() - start) as u64
        } else {
            reader.last_line_bytes(extent, end.len(), cancellation)?
        };
        args.offset = Some((bytes - suffix.len() as u64) as usize);
        suffix
    } else {
        tail
    };
    args.start = Some(extent.lines() - lines.max(1) + 1);
    let query = args.admit()?;
    let text = Text::at(tail, query.start, query.offset, Some(extent.lines()));
    let (mut page, _) = query.read_lines(text, false, cancellation)?;
    if query.offset > 0 {
        page.start = Some(query.start);
        page.offset = Some(query.offset);
    }
    Ok(Some(page))
}

/// The largest UTF-8 suffix of a line that fits after JSON escaping. Keep
/// terminators and unfinished characters for the normal live line reader.
fn fit_suffix(mut line: &[u8], budget: usize) -> Option<&[u8]> {
    while line.first().is_some_and(|byte| byte & 0xc0 == 0x80) {
        line = &line[1..];
    }
    let valid = line.utf8_chunks().next()?.valid();
    let body = if valid.len() == line.len() {
        without_terminator(valid.trim_suffix('\r'))
    } else {
        valid
    };
    let (mut low, mut high) = (0, body.len());
    let framing = line_size("");
    let mut left = budget.checked_sub(framing)?;
    // Charge only the newly considered bytes on each step.
    while low < high {
        let mid = body.floor_char_boundary(low + (high - low) / 2);
        let extra = line_size(&body[mid..high]) - framing;
        if extra <= left {
            high = mid;
            left -= extra;
        } else {
            low = body.ceil_char_boundary(mid + 1);
        }
    }
    (high < line.len()).then_some(&line[high..])
}

pub(super) fn not_utf8() -> ToolError {
    page::not_utf8().into()
}

/// A counted page can consume the offset, whole lines (their JSON size
/// covers even CRLF), then one more piece that does not fit, with one byte
/// of lookahead to distinguish a partial piece from EOF. A search may need
/// the entire remaining field.
pub(super) fn file_range(query: &Query, end: u64) -> ReadRange {
    let page = query.lines(false);
    let (from, skip) = match (query.byte, query.pattern()) {
        (Some(byte), None) => (ReadFrom::Byte(byte), 0),
        _ => (ReadFrom::Line(page.first_line() as u64), page.offset as u64),
    };
    let page = query.pattern().is_none().then_some(ReadPage {
        lines: query.limit as u64,
        bytes: skip.saturating_add((CONTENT_BYTES + PIECE_BYTES + 1) as u64),
    });
    ReadRange {
        from,
        end: Some(end),
        page,
    }
}

/// A page of a file on the job's target, whose `bytes` start where the page does, read
/// from its byte, or else at the first line the page reads, as its target found it, and
/// whose `lines` its target counted; with how many of the bytes come before where the
/// page's next page starts, for a page of lines, which a search does not count.
pub(super) fn file_page(
    reader: impl BufRead,
    (lines, from): (usize, ReadFrom),
    query: &Query,
    terminal: bool,
    cancellation: &super::super::CancellationToken,
) -> Result<(LinePage, Option<u64>), ToolError> {
    let page = query.lines(false);
    let text = match from {
        ReadFrom::Byte(_) => Text::at(reader, page.start, page.offset, Some(lines)),
        ReadFrom::Start | ReadFrom::Line(_) => Text::new(reader, page.first_line(), Some(lines)),
    };
    Ok(query.read_lines(text, terminal, cancellation)?)
}

/// Where the bytes a page of saved output reads end.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Ending {
    /// Where the field does, which is finished.
    Finished,
    /// Where it has got to: it may go on.
    Live,
    /// Where the part of a finished field the session holds does: it goes on past it.
    Held,
}

/// Read no further than the extent observed when the page started. For a page
/// of consecutive lines, also return where the next page starts in the capture.
pub(super) fn page(
    mut capture: CaptureReader,
    extent: CaptureExtent,
    query: &Query,
    ending: Ending,
    cancellation: &super::super::CancellationToken,
) -> Result<(LinePage, Option<u64>), ToolError> {
    let total = extent.lines();
    let mut bytes = extent.bytes;
    let terminal = ending == Ending::Finished;
    let page = query.lines(terminal);
    let first_line = page.first_line();
    // Of a stream its target is keeping, the last whole lines are read from what the
    // target last told, and those before from the rows as far as they hold: what lies
    // between is on the target until the command ends.
    if let Some(latest) = capture.latest.take() {
        let text = latest.text.as_bytes();
        let (tail, lines) =
            preview::trailing_lines(text, latest.offset == 0, usize::MAX, usize::MAX, |_| 0);
        let first = total.saturating_sub(lines) + 1;
        if lines > 0 && first_line >= first {
            let text = Text::new(tail, first, Some(total));
            return Ok((query.read_lines(text, terminal, cancellation)?.0, None));
        }
        // A clipped line can be continued at an exact offset still in the tail.
        if latest.offset != 0
            && page.start == first - 1
            && query.pattern().is_none()
            && let Some(offset) = page.offset.checked_sub(latest.offset as usize)
        {
            let text = Text::new(text, page.start, Some(total));
            let mut selection = page;
            selection.offset = offset;
            let mut page = text
                .select(&selection, None, cancellation)
                .map_err(failed(query))?;
            if let Some((line, offset)) = &mut page.next
                && *line == selection.start
            {
                *offset += latest.offset as usize;
            }
            return Ok((response(query, page).0, None));
        }
        let held = capture.reads.capture_extent(capture.capture);
        bytes = held.map_err(std::io::Error::other)?.bytes;
    }
    let placed = query
        .byte
        .filter(|_| ending == Ending::Held && query.pattern().is_none());
    // Check before checkpointing: later appends can supply lines past this extent.
    if placed.is_none() && page.start > total {
        let page = match ending {
            Ending::Held => empty(query, None, false),
            Ending::Finished | Ending::Live => {
                let beyond = page.beyond(total).map_err(failed(query))?;
                response(query, beyond).0
            }
        };
        return Ok((page, None));
    }
    let (offset, line) = match placed {
        Some(byte) => (byte, page.start),
        None => capture.checkpoint(first_line)?,
    };
    capture.position = offset;
    let reader =
        BufReader::with_capacity(IO_BUFFER_BYTES, capture.take(bytes.saturating_sub(offset)));
    let mut input = match placed {
        Some(_) => Text::at(reader, line, page.offset, Some(total)),
        None => Text::new(reader, line, Some(total)),
    };
    if ending == Ending::Held {
        input = input.part();
    }
    let (page, byte) = query.read_lines(input, terminal, cancellation)?;
    Ok((page, byte.map(|byte| offset + byte)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use skyhook_display::job::output::{NumberedLine, PageLines};
    use skyhook_tools::error::AdmissionError;
    use skyhook_tools::output::page::{Expression, Request, invalid_offset};

    fn at(start: usize, offset: usize) -> Request {
        Request {
            field: "/result/stdout".parse().unwrap(),
            limit: count(DEFAULT_LIMIT),
            start,
            offset,
            filter: None,
            unit: None,
            context: 0,
            byte: None,
        }
    }

    fn selection(start: usize, offset: usize) -> Query {
        at(start, offset).compile().unwrap()
    }

    /// Reopen independent raw and streamed JSON readers for each page.
    fn saved(text: &str) -> impl Fn(&Query, bool) -> Result<LinePage, AdmissionError> {
        let json = serde_json::to_vec(&json!({"stdout":text})).unwrap();
        move |query, terminal| {
            let stop = Default::default();
            let input = Text::new(text.as_bytes(), 1, None);
            let raw = query
                .read_lines(input, terminal, &stop)
                .map(|(page, _)| page);
            let mut stored = JsonField::new(Box::new(json.as_slice()), Default::default());
            let stored = stored
                .page(&FieldPointer::result(), query, terminal, &stop)
                .map(|preview| match preview {
                    OutputPreview::Lines(page) => page,
                    _ => panic!("expected text"),
                });
            assert_eq!(
                raw.as_ref().map_err(AdmissionError::facts),
                stored.as_ref().map_err(AdmissionError::facts)
            );
            raw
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
            escaped.repeat(IO_BUFFER_BYTES.div_ceil(escaped.len()))
        );
        let source = saved(&text);
        let mut query = selection(1, 0);
        let mut reconstructed = String::new();
        let mut previous = 1;
        let mut continuations = 0;
        for index in 0..100 {
            let view = source(&query, true).unwrap();
            if index == 0 {
                assert_eq!(view.lines(), [text.lines().next().unwrap()]);
                assert_eq!((view.next_start, view.next_offset), (Some(2), None));
            }
            assert!(serde_json::to_vec(&view).unwrap().len() <= PAGE_BYTES);
            for (index, row) in view.lines().into_iter().enumerate() {
                let number = (query.start + index) as u64;
                if number != previous {
                    reconstructed.push('\n');
                }
                reconstructed.push_str(row);
                previous = number;
            }
            let Some(start) = view.next_start else {
                break;
            };
            continuations += usize::from(start == query.start);
            query = selection(start, view.next_offset.unwrap_or(0));
        }
        assert!(continuations > 1);
        assert_eq!(reconstructed, text);
    }

    #[test]
    fn live_search_defers_unfinished_context_and_resumes_without_duplicates() {
        let searching = |start, offset| {
            Request {
                filter: Some(Expression::Pattern("ERROR".into())),
                context: 1,
                ..at(start, offset)
            }
            .compile()
            .unwrap()
        };
        let live = "before\nERROR\npar";
        let source = saved(live);
        let first = source(&searching(1, 0), false).unwrap();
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
        let rest = source(&searching(2, 0), true).unwrap();
        assert_eq!(
            rest.lines,
            PageLines::Numbered(vec![numbered(2, "ERROR"), numbered(3, "partial")])
        );
        assert!(rest.next_start.is_none());
        let rest = source(&searching(3, 1), true).unwrap();
        assert_eq!(rest.lines, PageLines::Numbered(vec![numbered(3, "artial")]));
    }

    /// Offsets are validated at the starting line, whether or not a search
    /// matches it, and a start past the end pages nothing.
    #[test]
    fn offsets_stay_within_the_starting_line_and_past_the_end_is_empty() {
        let source = saved("é\r\nab\n");
        for matcher in [None, Some(Expression::Pattern("zzz".into()))] {
            let read = |start, offset| {
                let query = Request {
                    filter: matcher.clone(),
                    ..at(start, offset)
                }
                .compile()
                .unwrap();
                source(&query, true)
            };
            for (start, offset) in [(1, 1), (1, 3), (2, 3), (3, 1)] {
                let error = read(start, offset).unwrap_err();
                assert_eq!(error.facts(), invalid_offset().facts());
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
    #[tokio::test]
    async fn a_page_after_a_long_prefix_counts_the_bytes_it_skipped() {
        let prefix = "a\nb\r\n".repeat(IO_BUFFER_BYTES / 4);
        let start = prefix.lines().count() + 1;
        let text = format!("{prefix}éone\r\ntwo");
        let (_root, _manager, output, capture) = captured(&[&text]).await;
        for byte in [None, Some(text.find("one").unwrap() as u64)] {
            let source = CaptureReader::new(output.reads.clone(), capture);
            let extent = source.page_extent().unwrap();
            let query = Request {
                byte,
                limit: 1,
                ..at(start, 2)
            }
            .compile()
            .unwrap();
            let (page, next) =
                page(source, extent, &query, Ending::Held, &Default::default()).unwrap();
            assert_eq!(page.lines(), ["one"]);
            assert_eq!(page.next_start, Some(start + 1));
            assert_eq!(page.total_lines, Some(start + 1));
            assert_eq!(next, Some(text.find("two").unwrap() as u64));
        }
    }

    /// A pattern sees a whole line far longer than any argument a model supplies.
    #[test]
    fn patterns_match_lines_longer_than_a_read_ahead() {
        let line = format!("{}needle\n", "x".repeat(READ_AHEAD));
        let source = saved(&line);
        let query = Request {
            filter: Some(Expression::Pattern("needle".into())),
            ..at(1, 0)
        }
        .compile()
        .unwrap();
        let found = source(&query, true).unwrap();
        assert_eq!(found.lines().len(), 1);
    }

    fn capture_page(source: CaptureReader, query: &Query, ending: Ending) -> LinePage {
        let extent = source.page_extent().unwrap();
        page(source, extent, query, ending, &Default::default())
            .unwrap()
            .0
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
        let before = reader().page_extent().unwrap();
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
        let (observed, _) = page(
            reader(),
            before,
            &selection(300, 0),
            Ending::Live,
            &cancellation,
        )
        .unwrap();
        assert_eq!(
            (observed.lines().len(), observed.total_lines),
            (1, Some(300))
        );
        let later = capture_page(reader(), &selection(500, 0), Ending::Live);
        assert_eq!(
            (later.lines(), later.total_lines),
            (vec![line.trim_end()], Some(500))
        );

        let progress = "x".repeat(READ_AHEAD * 2);
        writer.append(progress.as_bytes()).unwrap();
        let mut args = OutputArgs::new(id);
        args.field = Some(field.clone());
        let page = latest(reader(), args, CONTENT_BYTES, &cancellation)
            .unwrap()
            .unwrap();
        assert_eq!(page.start, Some(501));
        assert_eq!(page.lines(), [&progress[page.offset.unwrap()..]]);
        assert_eq!(page.next_offset, Some(progress.len()));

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
        let latest = std::sync::Arc::new(skyhook_worker::op::LiveTail {
            extent: CaptureExtent {
                bytes: 4096,
                newlines: 100,
                ends_line: true,
            },
            offset: 5,
            text: "98\nline 99\nline 100\n".into(),
        });
        let reader =
            || CaptureReader::new(output.reads.clone(), capture).following(Some(latest.clone()));
        let read = |start| capture_page(reader(), &selection(start, 0), Ending::Live);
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
        let mut args = OutputArgs::new(JobId::new(1).unwrap());
        args.field = Some(selection(1, 0).field.clone());
        args.limit = Some(LIVE_LINES);
        let preview = super::latest(reader(), args.clone(), CONTENT_BYTES, &Default::default());
        assert_eq!(preview.unwrap().unwrap(), last);

        // A line longer than what the target last told starts where the rows hold it.
        let (_root, _manager, output, capture) = captured(&["begins"]).await;
        let latest = std::sync::Arc::new(skyhook_worker::op::LiveTail {
            extent: CaptureExtent {
                bytes: 4096,
                newlines: 0,
                ends_line: false,
            },
            offset: 4090,
            text: "latest".into(),
        });
        let reader =
            || CaptureReader::new(output.reads.clone(), capture).following(Some(latest.clone()));
        let line = capture_page(reader(), &selection(1, 0), Ending::Live);
        assert_eq!(line.lines(), ["begins"]);
        assert_eq!((line.next_start, line.next_offset), (Some(1), Some(6)));
        let tail = super::latest(reader(), args, CONTENT_BYTES, &Default::default())
            .unwrap()
            .unwrap();
        assert_eq!(tail.lines(), ["latest"]);
        assert_eq!((tail.start, tail.offset), (Some(1), Some(4090)));
        assert_eq!((tail.next_start, tail.next_offset), (Some(1), Some(4096)));
        let next = capture_page(reader(), &selection(1, 4093), Ending::Live);
        assert_eq!(next.lines(), ["est"]);
        assert_eq!(next.next_offset, tail.next_offset);
        let aligned = skyhook_worker::op::LiveTail {
            extent: latest.extent.after(b"\nnext"),
            offset: 0,
            text: "next".into(),
        };
        let aligned = || reader().following(Some(aligned.clone().into()));
        assert_eq!(
            capture_page(aligned(), &selection(2, 0), Ending::Live).lines(),
            ["next"]
        );
        assert_eq!(
            capture_page(aligned(), &selection(1, 1), Ending::Live).lines(),
            ["egins"]
        );
        let later = skyhook_worker::op::LiveTail {
            extent: latest.extent.after(b"!\nhi"),
            offset: 4094,
            text: "st!\nhi".into(),
        };
        let reader = reader().following(Some(later.into()));
        let next = capture_page(reader, &selection(1, 4096), Ending::Live);
        assert_eq!(next.lines(), ["!", "hi"]);
        assert_eq!((next.next_start, next.next_offset), (Some(2), Some(2)));
    }

    #[tokio::test]
    async fn live_tails_fit_a_progress_line_and_continue_at_its_last_byte() {
        let progress = "🦀\r".repeat(9500);
        let (_root, _manager, output, capture) = captured(&["first\n", &progress]).await;
        let reader = || CaptureReader::new(output.reads.clone(), capture);
        let mut args = OutputArgs::new(JobId::new(1).unwrap());
        args.field = Some(FieldPointer::result().property("stdout"));
        for budget in [CONTENT_BYTES, CONTENT_BYTES / 2, 19] {
            let page = latest(reader(), args.clone(), budget, &Default::default())
                .unwrap()
                .unwrap();
            let offset = page.offset.unwrap();
            let next = progress.len() - 1;
            assert_eq!(page.field, args.field);
            assert_eq!(
                (page.start, page.next_start, page.next_offset),
                (Some(2), Some(2), Some(next))
            );
            assert_eq!(page.lines(), [&progress[offset..next]]);
            let line = page.lines()[0];
            assert!(line.ends_with('🦀') && line_size(line) <= budget);
        }
        append(&output, capture, &["\n"]);
        let page = latest(reader(), args, CONTENT_BYTES, &Default::default())
            .unwrap()
            .unwrap();
        assert_eq!((page.next_start, page.next_offset), (Some(3), None));
        assert_eq!(
            page.lines(),
            [&progress[page.offset.unwrap()..progress.len() - 1]]
        );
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
                let query = Request {
                    limit,
                    filter: pattern.then(|| Expression::Pattern(".".into())),
                    context,
                    ..at(start, 0)
                }
                .compile()
                .unwrap();
                let source = CaptureReader::new(output.reads.clone(), capture);
                capture_page(source, &query, Ending::Finished)
            };
            let plain = read(3, 0, count(DEFAULT_LIMIT), false);
            assert_eq!(plain.lines(), ["three", "four"]);
            assert_eq!(plain.total_lines, Some(4));
            let found = read(3, 2, count(DEFAULT_LIMIT), true);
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
        let before = source().page_extent().unwrap();
        append(&output, capture, &["one\n", "tw"]);
        let partial = source().page_extent().unwrap();
        append(&output, capture, &["o\n", "three\n", "four\n"]);
        let read = |extent, start, offset| {
            page(
                source(),
                extent,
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
