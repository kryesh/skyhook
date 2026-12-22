//! Lossless grapheme and word wrapping for terminal lines.

use ratatui::style::Style;
use ratatui::text::{Line, Span};
use unicode_segmentation::GraphemeCursor;
use unicode_width::UnicodeWidthStr;

/// Printable ASCII: every byte is its own grapheme, one cell wide.
fn narrow_ascii(text: &str) -> bool {
    text.bytes().all(|byte| matches!(byte, b' '..=b'~'))
}

/// A string's graphemes as `(byte offset, grapheme, cell width)`. A printable ASCII
/// byte followed by ASCII is a one-cell grapheme of its own, as only a non-ASCII
/// character extends one; that skips segmentation, which dominates layout of
/// ordinary text.
pub(crate) fn cells(text: &str) -> impl Iterator<Item = (usize, &str, usize)> {
    let bytes = text.as_bytes();
    let mut cursor = GraphemeCursor::new(0, text.len(), true);
    let mut at = 0;
    std::iter::from_fn(move || {
        let start = at;
        let narrow = matches!(bytes.get(start)?, b' '..=b'~')
            && bytes.get(start + 1).is_none_or(u8::is_ascii);
        if narrow {
            at += 1;
            return Some((start, &text[start..at], 1));
        }
        // Seek only across skipped ASCII. Consecutive flags rely on the cursor
        // retaining the regional-indicator count instead of rescanning the run.
        cursor.set_cursor(start);
        at = cursor.next_boundary(text, 0).expect("complete text")?;
        let grapheme = &text[start..at];
        Some((start, grapheme, grapheme.width()))
    })
}

/// The cells a string paints, grapheme by grapheme (which can differ from its
/// width measured as a whole).
pub(crate) fn cells_width(text: &str) -> usize {
    if narrow_ascii(text) {
        text.len()
    } else {
        cells(text).map(|(_, _, width)| width).sum()
    }
}

pub(crate) fn wrap_plain(text: &str, width: usize) -> Vec<String> {
    text.split('\n')
        .flat_map(|line| wrap_words(Line::from(line.to_owned()), width))
        .map(|line| line.to_string())
        .collect()
}
pub(crate) fn wrap_line(
    line: Line<'static>,
    width: usize,
    continuation_width: usize,
) -> Vec<Line<'static>> {
    let mut width = width.max(1);
    let template = Line {
        style: line.style,
        alignment: line.alignment,
        ..Line::default()
    };
    let mut result = Vec::new();
    let mut spans = Vec::new();
    let mut used = 0;
    for span in line.spans {
        let mut start = 0;
        for (byte, _, size) in cells(&span.content) {
            if used + size > width && used > 0 {
                if byte > start {
                    let chunk = span.content[start..byte].to_owned();
                    spans.push(Span::styled(chunk, span.style));
                }
                result.push(Line {
                    spans: std::mem::take(&mut spans),
                    ..template.clone()
                });
                start = byte;
                width = continuation_width.max(1);
                used = 0;
            }
            used += size;
        }
        if start == 0 && !span.content.is_empty() {
            spans.push(span);
        } else if start < span.content.len() {
            spans.push(Span::styled(span.content[start..].to_owned(), span.style));
        }
    }
    result.push(Line { spans, ..template });
    result
}

/// A boundary in a styled line. A token and a row may both cross spans.
#[derive(Clone, Copy, Default)]
struct Position {
    span: usize,
    byte: usize,
}

impl Position {
    /// Measure one run of whitespace or non-whitespace without cutting spans.
    fn advance(&mut self, spans: &[Span<'_>], whitespace: bool) -> usize {
        let mut width = 0;
        while let Some(span) = spans.get(self.span) {
            let rest = &span.content[self.byte..];
            if let Some(end) = rest.find(|ch: char| ch.is_whitespace() != whitespace) {
                self.byte += end;
                return width + rest[..end].width();
            }
            width += rest.width();
            self.span += 1;
            self.byte = 0;
        }
        width
    }

    /// Separators were measured separately. A combining mark following a space
    /// (or a prepend character before one) must not attach to it during painting.
    fn joins_grapheme(self, spans: &[Span<'_>]) -> bool {
        if self.byte == 0 {
            return false;
        }
        let text = &spans[self.span].content;
        let bytes = text.as_bytes();
        if bytes[self.byte - 1].is_ascii() && bytes[self.byte].is_ascii() {
            return false;
        }
        GraphemeCursor::new(self.byte, text.len(), true).is_boundary(text, 0) == Ok(false)
    }

    /// Move whole spans to the row, copying only where a break cuts a span.
    fn append_to(&mut self, end: Self, spans: &mut [Span<'static>], row: &mut Line<'static>) {
        if row.spans.is_empty() {
            row.spans
                .reserve_exact(end.span - self.span + usize::from(end.byte > 0));
        }
        for span in &mut spans[self.span..end.span] {
            if self.byte > 0 {
                row.push_span(Span::styled(
                    span.content[self.byte..].to_owned(),
                    span.style,
                ));
                self.byte = 0;
            } else if !span.content.is_empty() {
                row.push_span(std::mem::take(span));
            }
        }
        if self.byte < end.byte {
            let span = &spans[end.span];
            row.push_span(Span::styled(
                span.content[self.byte..end.byte].to_owned(),
                span.style,
            ));
        }
        *self = end;
    }
}

/// Wrap prose at whitespace without losing source bytes or inline styles.
/// Only an unbroken token wider than the viewport may be split. Keeping the
/// separating whitespace also preserves copy/selection and streaming offsets.
pub(crate) fn wrap_words(mut line: Line<'static>, width: usize) -> Vec<Line<'static>> {
    let width = width.max(1);
    if line.width() <= width {
        return vec![line];
    }
    let template = Line {
        style: line.style,
        alignment: line.alignment,
        ..Line::default()
    };
    let mut result = Vec::new();
    let mut row = template.clone();
    let mut used = 0;
    let mut start = Position::default();
    let mut at = start;
    loop {
        // Keep separators on the preceding row even beyond its visible edge.
        // Clipping preserves selection without a blank-only continuation row.
        used += at.advance(&line.spans, true);
        if at.span == line.spans.len() {
            start.append_to(at, &mut line.spans, &mut row);
            result.push(row);
            return result;
        }
        let word = at;
        let word_width = at.advance(&line.spans, false);
        if word_width > 0
            && used > 0
            && (used >= width || word_width <= width && used + word_width > width)
        {
            start.append_to(word, &mut line.spans, &mut row);
            result.push(std::mem::replace(&mut row, template.clone()));
            used = 0;
        } else if word.joins_grapheme(&line.spans) {
            start.append_to(word, &mut line.spans, &mut row);
        }
        used += word_width;
        if used > width {
            // An overlong word cannot fit even on a row of its own.
            start.append_to(at, &mut line.spans, &mut row);
            let mut wrapped = wrap_line(row, width, width);
            row = wrapped.pop().unwrap_or_default();
            used = row.width();
            result.extend(wrapped);
        } else if at.joins_grapheme(&line.spans) {
            start.append_to(at, &mut line.spans, &mut row);
        }
    }
}

/// The longest prefix of whole graphemes that fits, and the cells it uses.
pub(super) fn fitting_prefix(text: &str, width: usize) -> (&str, usize) {
    let mut used = 0;
    for (byte, _, size) in cells(text) {
        if used + size > width {
            return (&text[..byte], used);
        }
        used += size;
    }
    (text, used)
}

/// The leading graphemes of styled text that fit in `width` cells.
pub(crate) fn truncated(mut line: Line<'static>, mut width: usize) -> Line<'static> {
    for (i, span) in line.spans.iter_mut().enumerate() {
        let (prefix, used) = fitting_prefix(&span.content, width);
        if prefix.len() < span.content.len() {
            if prefix.is_empty() {
                line.spans.truncate(i);
            } else {
                span.content = prefix.to_owned().into();
                line.spans.truncate(i + 1);
            }
            break;
        }
        width -= used;
    }
    line
}

/// Text that fits in `width` cells, ending a cut with `…`.
pub(crate) fn clipped(line: Line<'static>, width: usize) -> Line<'static> {
    if line.width() <= width {
        return line;
    }
    let mut line = truncated(line, width.saturating_sub(1));
    if width > 0 {
        let style = line
            .spans
            .last()
            .map_or_else(Style::default, |span| span.style);
        line.spans.push(Span::styled("…", style));
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::style::Color;
    use unicode_segmentation::UnicodeSegmentation as _;

    #[test]
    fn cells_match_grapheme_segmentation_around_the_ascii_fast_path() {
        for text in [
            "",
            "plain ascii ~!@#$%^&*()_+{}|:<>?",
            "tab\tnewline\ncarriage\r\nnul\0",
            "pré e\u{301}lan",
            "👩‍💻 世界 ﻻ",
            "a·b 1\u{fe0f}\u{20e3} \u{600}1 🇦🇺🇳🇿a",
            "🇦🇺🇳🇿🇦 then 🇺🇸🇨🇦🇬🇧🇫",
        ] {
            let expected: Vec<_> = text
                .grapheme_indices(true)
                .map(|(byte, grapheme)| (byte, grapheme, grapheme.width()))
                .collect();
            assert_eq!(cells(text).collect::<Vec<_>>(), expected, "{text:?}");
            let width: usize = expected.iter().map(|(_, _, width)| width).sum();
            assert_eq!(cells_width(text), width, "{text:?}");
        }
    }

    #[test]
    fn prose_separators_do_not_join_adjacent_graphemes() {
        let rows = wrap_words(Line::from("a \u{301}b c"), 3);
        let symbols: Vec<_> = rows[0]
            .spans
            .iter()
            .flat_map(|span| span.content.graphemes(true))
            .collect();
        assert_eq!(symbols, ["a", " ", "\u{301}", "b", " "]);
        let rows = wrap_words(Line::from(" aa\u{600} \u{301}"), 3);
        let rows: Vec<_> = rows.iter().map(Line::to_string).collect();
        assert_eq!(rows, [" ", "aa\u{600}", " \u{301}"]);
    }

    #[test]
    fn prose_word_wrap_preserves_graphemes_styles_and_cross_span_words() {
        let line = Line::from(vec![
            Span::styled("a pré", Style::default().fg(Color::Red)),
            Span::styled(
                "fix e\u{301}lan 👩‍💻 世界  fin  ",
                Style::default().fg(Color::Blue),
            ),
        ]);
        let graphemes = |lines: &[Line<'_>]| {
            let spans = lines.iter().flat_map(|line| &line.spans);
            let graphemes = spans.flat_map(|span| {
                span.content
                    .graphemes(true)
                    .map(|g| (g.to_owned(), span.style))
                    .collect::<Vec<_>>()
            });
            graphemes.collect::<Vec<_>>()
        };
        for width in [0, 1, 2, 3, 5, 7, 12, 40] {
            let parts = wrap_words(line.clone(), width);
            assert_eq!(graphemes(&parts), graphemes(std::slice::from_ref(&line)));
        }
        let parts = wrap_words(line, 7);
        let rows: Vec<_> = parts.iter().map(Line::to_string).collect();
        assert_eq!(
            rows,
            ["a ", "préfix ", "e\u{301}lan 👩‍💻 ", "世界  ", "fin  "]
        );
    }
}
