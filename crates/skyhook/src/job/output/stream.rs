//! Streaming access to saved fields, which pages read without hydrating them.
use super::*;
use preview::{Clipped, ClippedText};
use skyhook_tools::output::{
    page::{self, Query},
    text::Text,
};
use std::{collections::VecDeque, io::Cursor};

/// One extra byte lets a cut see what follows it.
pub(super) const PREFIX_BYTES: u64 = preview::STRING_BYTES as u64 + 1;

/// How much of each stored string a reading needs.
#[derive(Clone, Copy)]
pub(super) enum Reading<'a> {
    /// Every byte of each stored field, for values read whole. A field its job's
    /// target holds in a file is read there first. A partial or missing field
    /// fails the reading as unavailable.
    Whole,
    /// Just the inline JSON on either side of a single stored field.
    Around,
    /// Enough of each stored string to show or sample it: its prefix, with its
    /// whole extent from storage rather than from scanning the rest, and its
    /// last bytes too where its field keeps both ends. Strings in complete
    /// fields are read whole.
    Sampled { presented: &'a Presented },
}

impl<'a> Reading<'a> {
    /// Sampling what no declared presentation covers.
    pub(super) const SAMPLED: Reading<'static> = Reading::Sampled {
        presented: &Presented::new(),
    };

    /// What a stored string at `field` is clipped for; none when it is read whole.
    pub(super) fn clips(self, field: &FieldPointer) -> Option<&'a Presented> {
        match self {
            Self::Whole | Self::Around => None,
            Self::Sampled { presented } => {
                let complete = (presented.complete().iter())
                    .any(|complete| complete == field || complete.contains(field));
                (!complete).then_some(presented)
            }
        }
    }
}

/// Compact JSON text of the saved value at `field`, splicing stored fields in as
/// they are read, so memory holds only the compact document's inline parts.
pub(super) fn json_text(
    saved: &Saved,
    field: &FieldPointer,
    value: &Value,
    reading: Reading<'_>,
) -> Result<Spliced, ToolError> {
    let mut spliced = Spliced {
        parts: VecDeque::new(),
        inline: Vec::new(),
        clipped: BTreeMap::new(),
    };
    spliced.push(saved, field, value, reading)?;
    spliced.flush();
    Ok(spliced)
}

/// Send only the root's own delegated data. A selection within the
/// snapshot needs no inline result; enclosing pages and automatic previews
/// can include the skipped files the same search reported. Keep small reads
/// local when sending the selector and a budgeted page can cost more.
pub(super) fn selection(
    saved: &Saved,
    field: &FieldPointer,
    tool: &str,
    bytes: u64,
    query: Option<&Query>,
) -> Option<skyhook_root::Selection> {
    let budget = match query {
        Some(query) => preview::Accounting::Page.budget() + query.selector_bytes(),
        None => preview::Accounting::Preview.budget(),
    };
    if bytes <= budget as u64
        || saved.captures.len() != 1
        || saved.presented.fields().next().is_some()
    {
        return None;
    }
    let result = saved.product.as_ref()?.result.as_ref()?;
    let root = FieldPointer::result();
    let key = skyhook_tools::reads::json_field(tool, result)?;
    if root.property(key) != *field {
        return None;
    }
    if let Some(query) = query
        && !query.field.contains(field)
    {
        return Some(skyhook_root::Selection {
            before: Vec::new(),
            after: Vec::new(),
            page: Some((field.clone(), query.request())),
        });
    }
    let mut input = json_text(saved, &root, result, Reading::Around).ok()?;
    let Part::Inline(before) = input.parts.pop_front()? else {
        return None;
    };
    let Part::Inline(after) = input.parts.pop_front()? else {
        return None;
    };
    let (mut before, mut after) = (before.into_inner(), after.into_inner());
    if query.is_some_and(|query| query.field.is_root()) {
        before.splice(..0, br#"{"result":"#.iter().copied());
        after.push(b'}');
    }
    let sent = budget + before.len() + after.len();
    ((sent as u64) < bytes).then(|| skyhook_root::Selection {
        before,
        after,
        page: query.map(|query| (query.field.clone(), query.request())),
    })
}

pub(super) struct Spliced {
    parts: VecDeque<Part>,
    inline: Vec<u8>,
    clipped: Clipped,
}

enum Part {
    Inline(Cursor<Vec<u8>>),
    Json(Box<dyn Read>),
    Text(EscapedText),
}

impl Spliced {
    fn into_json(mut self) -> Box<JsonField<'static>> {
        let clipped = self.take_clipped();
        JsonField::new(Box::new(self), clipped)
    }

    /// The stored strings spliced as a prefix, with their whole extents.
    pub(super) fn take_clipped(&mut self) -> Clipped {
        std::mem::take(&mut self.clipped)
    }

    fn push(
        &mut self,
        saved: &Saved,
        field: &FieldPointer,
        value: &Value,
        reading: Reading<'_>,
    ) -> Result<(), ToolError> {
        // A field whose file cannot be read stays the placeholder the document holds
        // where it is sampled, and fails what reads it whole.
        if let Some(capture) = saved.referenced(field)
            && (matches!(reading, Reading::Whole) || !saved.unreadable.contains_key(field))
        {
            self.flush();
            if matches!(reading, Reading::Around) {
                return Ok(());
            }
            let clips = reading.clips(field);
            let target = match &capture.bytes {
                crate::session::CaptureBytes::Target(kept) => Some(&kept.file),
                _ => None,
            };
            let part = if !value.is_string() {
                Part::Json(saved.whole(capture)?)
            } else if matches!(reading, Reading::Whole) || (clips.is_none() && target.is_none()) {
                Part::Text(EscapedText::new(saved.whole(capture)?))
            } else {
                let ends = clips.is_some_and(|presented| presented.ends().contains(field));
                let (mut prefix, extent, end) = if let Some(file) = target {
                    let limit = clips.map_or(file.extent.bytes, |_| PREFIX_BYTES);
                    let prefix = match saved.fetched.get(field) {
                        Some(bytes) => bytes.clone(),
                        None => saved.retained(capture.id, limit)?,
                    };
                    let end = if ends { file.tail.clone() } else { Vec::new() };
                    (prefix, file.extent, end)
                } else {
                    let mut source = saved.reader(capture);
                    let mut prefix = Vec::new();
                    (&mut source).take(PREFIX_BYTES).read_to_end(&mut prefix)?;
                    let extent = source.extent()?;
                    let end = if ends {
                        source.end(extent.bytes, preview::TEXT_BYTES)?
                    } else {
                        Vec::new()
                    };
                    (prefix.into(), extent, end)
                };
                self.clipped
                    .insert(field.clone(), ClippedText { extent, end });
                // Cut at a character boundary, so the prefix is still text.
                if let Err(error) = std::str::from_utf8(&prefix) {
                    prefix.truncate(error.valid_up_to());
                }
                Part::Text(EscapedText::new(Box::new(Cursor::new(prefix))))
            };
            self.parts.push_back(part);
            return Ok(());
        }
        if !saved.fields().any(|stored| field.contains(&stored.pointer)) {
            serde_json::to_writer(&mut self.inline, value)?;
            return Ok(());
        }
        match value {
            Value::Object(map) => {
                self.inline.push(b'{');
                for (index, (key, value)) in map.iter().enumerate() {
                    if index > 0 {
                        self.inline.push(b',');
                    }
                    serde_json::to_writer(&mut self.inline, key)?;
                    self.inline.push(b':');
                    self.push(saved, &field.property(key), value, reading)?;
                }
                self.inline.push(b'}');
            }
            Value::Array(items) => {
                self.inline.push(b'[');
                for (index, value) in items.iter().enumerate() {
                    if index > 0 {
                        self.inline.push(b',');
                    }
                    self.push(saved, &field.index(index), value, reading)?;
                }
                self.inline.push(b']');
            }
            scalar => serde_json::to_writer(&mut self.inline, scalar)?,
        }
        Ok(())
    }

    fn flush(&mut self) {
        if !self.inline.is_empty() {
            let inline = std::mem::take(&mut self.inline);
            self.parts.push_back(Part::Inline(Cursor::new(inline)));
        }
    }
}

impl Read for Spliced {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        while let Some(part) = self.parts.front_mut() {
            let count = match part {
                Part::Inline(cursor) => cursor.read(buffer)?,
                Part::Json(source) => source.read(buffer)?,
                Part::Text(text) => text.read(buffer)?,
            };
            if count > 0 {
                return Ok(count);
            }
            self.parts.pop_front();
        }
        Ok(0)
    }
}

/// A stored string's bytes as a JSON string, escaped as they are read.
struct EscapedText {
    input: Option<BufReader<Box<dyn Read>>>,
    pending: Cursor<Vec<u8>>,
}

impl EscapedText {
    fn new(source: Box<dyn Read>) -> Self {
        Self {
            input: Some(BufReader::with_capacity(IO_BUFFER_BYTES, source)),
            pending: Cursor::new(vec![b'"']),
        }
    }
}

impl Read for EscapedText {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        if self.pending.position() == self.pending.get_ref().len() as u64 {
            let Some(input) = &mut self.input else {
                return Ok(0);
            };
            let bytes = input.fill_buf()?;
            self.pending.set_position(0);
            let out = self.pending.get_mut();
            out.clear();
            if bytes.is_empty() {
                out.push(b'"');
                self.input = None;
            } else {
                escape(bytes, out);
                let count = bytes.len();
                input.consume(count);
            }
        }
        self.pending.read(buffer)
    }
}

/// Match the compact encoding used to meter inline JSON. A buffer can split
/// a UTF-8 character, so pass non-ASCII bytes through without decoding them.
fn escape(bytes: &[u8], out: &mut Vec<u8>) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut run = 0;
    for (index, &byte) in bytes.iter().enumerate() {
        if !matches!(byte, b'"' | b'\\' | 0..=31) {
            continue;
        }
        out.extend_from_slice(&bytes[run..index]);
        match byte {
            b'"' | b'\\' => out.extend_from_slice(&[b'\\', byte]),
            8 => out.extend_from_slice(br"\b"),
            b'\t' => out.extend_from_slice(br"\t"),
            b'\n' => out.extend_from_slice(br"\n"),
            12 => out.extend_from_slice(br"\f"),
            b'\r' => out.extend_from_slice(br"\r"),
            _ => out.extend_from_slice(&[
                b'\\',
                b'u',
                b'0',
                b'0',
                HEX[usize::from(byte >> 4)],
                HEX[usize::from(byte & 0xf)],
            ]),
        }
        run = index + 1;
    }
    out.extend_from_slice(&bytes[run..]);
}

/// Page a field of the saved product, streaming through any stored container
/// that holds it. An absent product gives an empty page.
pub(super) fn page(
    saved: &mut Saved,
    query: &Query,
    terminal: bool,
    reading: Reading<'_>,
    cancellation: &crate::job::CancellationToken,
) -> Result<OutputPreview, ToolError> {
    let field = &query.field;
    let show = |mut json: Box<JsonField>, at: &FieldPointer| {
        json.page(at, query, terminal, cancellation)
            .map_err(ToolError::from)
    };
    let Some(product) = &mut saved.product else {
        let total = terminal.then_some(0);
        return Ok(OutputPreview::Lines(page::empty(query, total, terminal)));
    };
    let mut document = product.take_document();
    if let Some(value) = document.pointer_mut(field.as_str()) {
        let bytes = match value {
            Value::String(text) => std::mem::take(text).into_bytes(),
            Value::Object(_) | Value::Array(_) => {
                return show(json_text(saved, field, value, reading)?.into_json(), field);
            }
            scalar => serde_json::to_vec(scalar)?,
        };
        query.validate_lines()?;
        let text = Text::new(bytes.as_slice(), 1, None);
        let (page, _) = query.read_lines(text, terminal, cancellation)?;
        return Ok(OutputPreview::Lines(page));
    }
    let ancestor = saved
        .fields()
        .map(|capture| &capture.pointer)
        .find(|stored| stored.contains(field))
        .ok_or_else(page::missing)?;
    saved.readable(ancestor)?;
    let placeholder = document
        .pointer(ancestor.as_str())
        .ok_or_else(page::missing)?;
    show(
        json_text(saved, ancestor, placeholder, reading)?.into_json(),
        ancestor,
    )
}
