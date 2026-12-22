//! How one string is shortened, with the record of what that leaves out.
use serde_json::Value;

use super::{HEAD_SHARE, TEXT_BYTES, TEXT_LINES, json_bytes, pool::Text, serialized_bytes};
use crate::output::FieldPointer;
use crate::output::OutputTruncation;

/// The prefix of `text` kept within `bytes` (and `lines`, preferring whole lines
/// there), and its record when it is shorter than the string.
fn shorten<'a>(
    text: &'a Text,
    field: &FieldPointer,
    bytes: usize,
    lines: Option<usize>,
) -> (&'a str, Option<OutputTruncation>) {
    let prefix = &text.prefix;
    let line_end = lines.and_then(|lines| {
        prefix
            .iter()
            .enumerate()
            .filter(|(_, byte)| **byte == b'\n')
            .nth(lines - 1)
            .map(|(index, _)| index + 1)
    });
    let limit = bytes.min(prefix.len()).min(line_end.unwrap_or(usize::MAX));
    let valid = std::str::from_utf8(&prefix[..limit]).unwrap_or_else(|error| {
        std::str::from_utf8(&prefix[..error.valid_up_to()]).expect("valid UTF-8 prefix")
    });
    let mut end = valid.len();
    if lines.is_some()
        && end < text.bytes
        && let Some(last) = prefix[..end].iter().rposition(|&byte| byte == b'\n')
    {
        end = last + 1;
    }
    // A cut between CR and LF would split one line terminator across pages.
    if end > 0 && prefix.get(end) == Some(&b'\n') && prefix[end - 1] == b'\r' {
        end -= 1;
    }
    let kept = &valid[..end];
    if end >= text.bytes {
        return (kept, None);
    }
    let line = 1 + prefix[..end].iter().filter(|&&byte| byte == b'\n').count();
    let offset =
        (prefix[..end].iter().rposition(|&byte| byte == b'\n')).map_or(end, |last| end - last - 1);
    let record = OutputTruncation::Text {
        field: field.clone(),
        total_lines: text.lines,
        next_start: line,
        next_offset: (offset != 0).then_some(offset),
    };
    (kept, Some(record))
}

pub(super) fn sample(
    text: &Text,
    field: &FieldPointer,
    clip: usize,
) -> (Value, Option<OutputTruncation>) {
    let (kept, cut) = shorten(text, field, clip, None);
    // Cut only when the omitted suffix saves more than the record costs.
    // The shared prefix and surrounding quotes cancel; escaping can only add bytes.
    if let Some(record) = &cut
        && clip < text.limit
        && text.bytes <= text.limit
    {
        let saved = json_bytes(record);
        if text.bytes - kept.len() <= saved
            && let (whole, None) = shorten(text, field, text.limit, None)
            && serialized_bytes(&whole[kept.len()..], saved + 2).is_ok()
        {
            return (whole.into(), None);
        }
    }
    (kept.into(), cut)
}

pub(super) fn head_only(text: &Text, field: &FieldPointer) -> (Value, Option<OutputTruncation>) {
    let (kept, record) = shorten(text, field, TEXT_BYTES, Some(TEXT_LINES));
    (kept.into(), record)
}

/// `text` within the text-field limits, keeping its first and last whole lines
/// around a marker line when it is over them: the head its share of the limits,
/// the tail what that leaves. Text whose last line alone is over the tail's
/// bytes is cut at its end instead, which a position inside a line continues.
pub(super) fn ends(text: &Text, field: &FieldPointer) -> (Value, Option<OutputTruncation>) {
    if text.bytes <= TEXT_BYTES && text.lines <= TEXT_LINES && text.prefix.len() >= text.bytes {
        return head_only(text, field);
    }
    let total_lines = text.lines;
    let share = |limit: usize| limit * HEAD_SHARE.0 / HEAD_SHARE.1;
    let (head, head_lines) = leading_lines(&text.prefix, share(TEXT_LINES), share(TEXT_BYTES));
    let (tail, tail_lines) = trailing_lines(
        &text.end,
        text.end.len() == text.bytes,
        (TEXT_LINES - share(TEXT_LINES)).min(total_lines - head_lines),
        (TEXT_BYTES - head.len()).min(text.bytes - head.len()),
        <[u8]>::len,
    );
    if tail_lines == 0 {
        return head_only(text, field);
    }
    let (next_start, tail_start) = (head_lines + 1, total_lines - tail_lines + 1);
    let kept = format!(
        "{}… lines {next_start}–{} omitted …\n{}",
        String::from_utf8_lossy(head),
        tail_start - 1,
        String::from_utf8_lossy(tail),
    );
    let record = OutputTruncation::TextGap {
        field: field.clone(),
        total_lines,
        next_start,
        tail_start,
    };
    (kept.into(), Some(record))
}

/// The leading whole lines of `prefix` within `lines` and `bytes`, and their count.
fn leading_lines(prefix: &[u8], lines: usize, bytes: usize) -> (&[u8], usize) {
    let ends = prefix
        .iter()
        .enumerate()
        .filter(|(_, byte)| **byte == b'\n')
        .map(|(index, _)| index + 1);
    let (count, end) = (ends.take(lines).take_while(|end| *end <= bytes).enumerate())
        .last()
        .map_or((0, 0), |(index, end)| (index + 1, end));
    (&prefix[..end], count)
}

/// The trailing whole lines of `end`, a string's last bytes, and their count:
/// at most `lines`, whose `cost`s, each line's with its terminator, are together
/// within `budget`. Its first bytes start a line only when it is the `whole`
/// string.
pub fn trailing_lines(
    end: &[u8],
    whole: bool,
    lines: usize,
    budget: usize,
    cost: impl Fn(&[u8]) -> usize,
) -> (&[u8], usize) {
    let body = end.trim_suffix(b"\n");
    let (mut start, mut count, mut used) = (end.len(), 0, 0);
    while count < lines && start > 0 {
        let line_end = if count == 0 { body.len() } else { start - 1 };
        let line_start = match body[..line_end].iter().rposition(|&byte| byte == b'\n') {
            Some(newline) => newline + 1,
            None if whole => 0,
            None => break,
        };
        used += cost(&end[line_start..start]);
        if used > budget {
            break;
        }
        (start, count) = (line_start, count + 1);
    }
    (&end[start..], count)
}
