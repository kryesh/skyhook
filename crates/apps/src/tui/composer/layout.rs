//! Visual composer rows, source-to-cell cursor mapping, and atomic paste clipping.
use super::{Composer, OBJECT};
use crate::tui::wrapping::{cells, fitting_prefix};
use std::{ops::Range, sync::Arc};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Word,
    Space,
    Newline,
    Tab,
    Paste,
}

/// One insertion point before each grapheme or atomic paste, and one at EOF.
struct Stop {
    source: usize,
    display: usize,
    column: usize,
    width: usize,
    kind: Kind,
}

/// Only edits and resizing affect wrapping. A moving selection just changes
/// which stops are highlighted, including the space standing for a newline.
#[derive(Default)]
pub(super) struct Geometry {
    text: String,
    stops: Vec<Stop>,
    rows: Vec<usize>,
    width: usize,
}

impl Geometry {
    fn layout(
        mut self,
        text: &str,
        pastes: impl Iterator<Item = (usize, String)>,
        width: usize,
    ) -> Self {
        self.width = width.max(1);
        self.text = String::with_capacity(text.len());
        self.stops.clear();
        self.stops.reserve(text.chars().count() + 1);
        self.rows.clear();
        self.rows.push(0);
        let mut offset = 0;
        for (start, label) in pastes {
            self.plain(&text[offset..start], offset);
            let (label, used) = fitting_prefix(&label, self.width);
            self.push(start, Kind::Paste, label, used);
            offset = start + OBJECT.len();
        }
        self.plain(&text[offset..], offset);
        self.push(text.len(), Kind::Space, "", 0);
        self.wrap();
        self
    }

    fn plain(&mut self, text: &str, offset: usize) {
        for (i, g, width) in cells(text) {
            let start = offset + i;
            match g {
                "\n" | "\r\n" => self.push(start, Kind::Newline, "", 0),
                "\t" => {
                    let n = self.width.min(4);
                    self.push(start, Kind::Tab, &"    "[..n], n);
                }
                " " => self.push(start, Kind::Space, g, width),
                _ if matches!(g.as_bytes(), [b'!'..=b'~']) => {
                    self.push(start, Kind::Word, g, width)
                }
                _ => {
                    let kind = if g.chars().all(char::is_whitespace) {
                        Kind::Space
                    } else {
                        Kind::Word
                    };
                    // Controls form their own grapheme (except CRLF above).
                    if g.contains(char::is_control) {
                        self.push(start, kind, "�", 1);
                    } else if width > self.width {
                        self.push(start, kind, "�", width);
                    } else {
                        self.push(start, kind, g, width);
                    }
                }
            }
        }
    }

    fn push(&mut self, source: usize, kind: Kind, text: &str, width: usize) {
        self.stops.push(Stop {
            source,
            display: self.text.len(),
            column: 0,
            width,
            kind,
        });
        self.text.push_str(text);
    }

    /// Move a word as a whole if it fits on a fresh row, otherwise split it at
    /// grapheme boundaries. Whitespace and atomic paste labels wrap individually.
    fn wrap(&mut self) {
        let mut column = 0;
        for i in 0..self.stops.len() {
            let stop = &self.stops[i];
            if stop.kind == Kind::Newline {
                // Even an exactly full explicit line has its insertion point at
                // the exclusive edge; only its *next* stop starts a fresh row.
                self.stops[i].column = column;
                self.rows.push(i + 1);
                column = 0;
                continue;
            }
            let mut needed = stop.width;
            if column > 0 && stop.kind == Kind::Word && self.stops[i - 1].kind != Kind::Word {
                let word: usize = self.stops[i..]
                    .iter()
                    .take_while(|s| s.kind == Kind::Word)
                    .map(|s| s.width)
                    .sum();
                if word <= self.width {
                    needed = word;
                }
            }
            if column >= self.width || (column > 0 && column + needed > self.width) {
                self.rows.push(i);
                column = 0;
            }
            self.stops[i].column = column;
            // An oversized grapheme still wraps at its full width, but the
            // visible replacement consumes just one cell on its fresh row.
            let width = self.stops[i].width;
            column += if width > self.width { 1 } else { width };
        }
    }

    fn stop(&self, offset: usize) -> usize {
        self.stops.partition_point(|s| s.source <= offset) - 1
    }

    fn position(&self, index: usize) -> (usize, usize) {
        (
            self.rows.partition_point(|&start| start <= index) - 1,
            self.stops[index].column,
        )
    }

    fn view(self: Arc<Self>, cursor: usize, anchor: Option<usize>) -> ComposerLayout {
        let index = self.stop(cursor);
        let anchor = anchor.map_or(index, |a| self.stop(a));
        ComposerLayout {
            cursor: self.position(index),
            selection: index.min(anchor)..index.max(anchor),
            geometry: self,
        }
    }
}

pub struct ComposerLayout {
    geometry: Arc<Geometry>,
    selection: Range<usize>,
    /// (visual row, terminal-cell column). Before a newline terminating an
    /// exactly full row, column equals width; renderers must reserve one padding
    /// cell for that exclusive edge rather than clamp onto the final character.
    pub(crate) cursor: (usize, usize),
}

pub(crate) struct Glyph<'a> {
    pub column: usize,
    pub text: &'a str,
    pub paste: bool,
    pub selected: bool,
    pub expanded: bool,
}

impl ComposerLayout {
    pub fn plain_text(text: &str, cursor: usize, anchor: Option<usize>, width: usize) -> Self {
        Arc::new(Geometry::default().layout(text, std::iter::empty(), width)).view(cursor, anchor)
    }

    pub fn rows(&self) -> usize {
        self.geometry.rows.len()
    }

    /// Follow the caret unless the user scrolled, clamping a pinned top after resize.
    pub(crate) fn visible(&self, height: usize, scroll: Option<usize>) -> Range<usize> {
        let top = match scroll {
            Some(row) => row.min(self.rows().saturating_sub(height)),
            None => self.cursor.0.saturating_sub(height.saturating_sub(1)),
        };
        top..(top + height).min(self.rows())
    }

    fn indices(&self, row: usize) -> Range<usize> {
        let g = &self.geometry;
        g.rows[row]..g.rows.get(row + 1).copied().unwrap_or(g.stops.len())
    }

    pub(crate) fn row(&self, row: usize) -> impl Iterator<Item = Glyph<'_>> {
        let g = &self.geometry;
        self.indices(row).filter_map(move |i| {
            let stop = &g.stops[i];
            let selected = self.selection.contains(&i);
            let text = if stop.kind == Kind::Newline && selected && stop.column < g.width {
                " "
            } else if stop.width == 0 {
                return None;
            } else {
                &g.text[stop.display..g.stops[i + 1].display]
            };
            Some(Glyph {
                column: stop.column,
                text,
                paste: stop.kind == Kind::Paste,
                selected,
                expanded: matches!(stop.kind, Kind::Tab | Kind::Paste),
            })
        })
    }

    #[cfg(test)]
    pub fn cursor_position(&self, offset: usize) -> (usize, usize) {
        self.geometry.position(self.geometry.stop(offset))
    }

    pub(crate) fn closest(&self, row: usize, column: usize) -> usize {
        self.geometry.stops[self.indices(row)]
            .iter()
            .min_by_key(|s| s.column.abs_diff(column))
            .unwrap()
            .source
    }
}

impl Composer {
    pub fn layout(&self) -> ComposerLayout {
        let key = (self.revision, self.width);
        let mut cache = self.layout_cache.borrow_mut();
        if let Some((cached, geometry)) = &*cache
            && *cached == key
        {
            return geometry.clone().view(self.draft.cursor, self.draft.anchor);
        }
        // Reuse the previous row and stop buffers when no view still needs them.
        let previous = cache
            .take()
            .and_then(|(_, g)| Arc::into_inner(g))
            .unwrap_or_default();
        let pastes = self
            .draft
            .pastes
            .iter()
            .map(|(&start, paste)| (start, paste.label()));
        let geometry = Arc::new(previous.layout(&self.draft.text, pastes, self.width));
        *cache = Some((key, geometry.clone()));
        geometry.view(self.draft.cursor, self.draft.anchor)
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{key, plain};
    use super::*;
    use crate::tui::editor::TextField;
    use crossterm::event::{KeyCode, KeyModifiers as M};

    impl ComposerLayout {
        pub(in super::super) fn assert_units(&self, editor: &Composer) {
            let g = &self.geometry;
            for position in [Some(editor.cursor()), editor.anchor()]
                .into_iter()
                .flatten()
            {
                assert_eq!(g.stops[g.stop(position)].source, position);
            }
            for pair in g.stops.windows(2) {
                let source = pair[0].source..pair[1].source;
                assert_eq!(
                    pair[0].kind == Kind::Paste,
                    editor.draft.pastes.contains_key(&source.start)
                );
                for offset in source
                    .clone()
                    .filter(|&i| editor.text().is_char_boundary(i))
                {
                    assert_eq!(editor.unit(offset), source);
                }
            }
        }
    }

    fn rows(layout: &ComposerLayout) -> Vec<String> {
        (0..layout.rows())
            .map(|row| layout.row(row).map(|s| s.text).collect())
            .collect()
    }

    #[test]
    fn word_wrapping_preserves_whitespace_empty_lines_and_a_visible_caret_row() {
        for (text, width, expected) in [
            (
                "one two   three\n\nlast\n",
                8,
                &["one two ", "  three", "", "last", ""][..],
            ),
            ("hello world", 8, &["hello ", "world"]),
            ("abcdefghijk", 4, &["abcd", "efgh", "ijk"]),
            ("abcd", 4, &["abcd", ""]),
            ("abcd\n", 4, &["abcd", ""]),
            ("", 0, &[""]),
            ("a\tb", 2, &["a", "  ", "b"]),
            ("a\tb", 6, &["a    b", ""]),
            ("\u{1b}[31m", 80, &["�[31m"]),
            ("界", 1, &["�", ""]),
            ("a\u{600}界", 2, &["a", "�"]),
            ("a\r\nb", 4, &["a", "b"]),
        ] {
            let layout = ComposerLayout::plain_text(text, text.len(), None, width);
            assert_eq!(rows(&layout), expected, "{text:?}");
        }
        assert_eq!(
            ComposerLayout::plain_text("abcd", 4, None, 4).cursor,
            (1, 0)
        );
        // The cursor uses the full word layout, not prefix wrapping.
        let layout = ComposerLayout::plain_text("hello world", "hello w".len(), None, 8);
        assert_eq!((layout.cursor, layout.cursor_position(6)), ((1, 1), (1, 0)));
    }

    #[test]
    fn unicode_width_and_tabs() {
        let text = "界界 e\u{301} 👩‍💻";
        let layout = ComposerLayout::plain_text(text, text.len(), None, 5);
        let lines = rows(&layout);
        assert_eq!(lines, ["界界 ", "e\u{301} 👩‍💻"]);
        let widths = lines
            .iter()
            .map(|line| crate::tui::wrapping::cells_width(line));
        assert_eq!(widths.collect::<Vec<_>>(), [5, 4]);
        assert_eq!(layout.cursor, (1, 4));
        // A literal object marker stays ordinary text in a plain editor.
        let literal = ComposerLayout::plain_text(OBJECT, OBJECT.len(), None, 4);
        assert!(!literal.row(0).next().unwrap().paste);
        let layout = ComposerLayout::plain_text("界e\u{301}\tq", 5, Some(3), 8);
        assert_eq!(layout.cursor, (0, 2)); // Inside the combining grapheme.
        assert_eq!(layout.cursor_position(2), (0, 0)); // Inside the wide UTF-8 glyph.
        let positions = [6, 7, 8].map(|byte| layout.cursor_position(byte));
        assert_eq!(positions, [(0, 3), (0, 7), (1, 0)]);
    }

    #[test]
    fn paste_label_wraps_as_one_item_and_clips_on_narrow_terminal() {
        let mut editor = plain("prefix ");
        editor.insert_paste("one\ntwo\n".into());
        let label = editor.draft.pastes.values().next().unwrap().label();
        editor.set_width(label.len());
        assert_eq!(rows(&editor.layout()), ["prefix ", &label]);
        editor.set_width(5);
        let narrow = editor.layout();
        let spans = (0..narrow.rows()).flat_map(|r| narrow.row(r));
        let pastes: Vec<_> = spans.filter(|s| s.paste).map(|s| s.text).collect();
        assert_eq!(pastes, ["[Past"]);
        assert_eq!(
            (narrow.cursor_position(7).1, narrow.cursor_position(10).1),
            (0, 0)
        );
        assert_eq!(editor.expanded_text(), "prefix one\ntwo\n");
    }

    #[test]
    fn selection_styling_tracks_wrapped_source_and_atomic_paste() {
        let plain_layout = ComposerLayout::plain_text("a\t界\nx", 6, Some(1), 8);
        assert_eq!(plain_layout.cursor, (1, 0));
        let spans = plain_layout.row(0);
        let selected: Vec<_> = spans.map(|s| (s.text, s.selected)).collect();
        assert_eq!(
            selected,
            [("a", false), ("    ", true), ("界", true), (" ", true)]
        );
        assert!(!plain_layout.row(1).next().unwrap().selected);
        let mut editor = plain("hello ");
        editor.insert_paste("contents".into());
        editor.insert(" end");
        editor.set_selection(Some(6), 10);
        editor.set_width(10);
        let layout = editor.layout();
        let spans: Vec<_> = (0..layout.rows()).flat_map(|r| layout.row(r)).collect();
        assert!(spans.iter().find(|s| s.paste).unwrap().selected);
        assert!(!spans[0].selected);
    }

    #[test]
    fn full_width_newline_caret_uses_exclusive_edge() {
        for (text, newline) in [("abcd\nx", 4), ("ab界\nx", 5)] {
            let mut editor = plain(text);
            editor.set_cursor(newline);
            editor.set_width(4);
            let layout = editor.layout();
            assert_eq!(layout.cursor, (0, 4));
            assert_eq!(layout.cursor_position(newline + 1), (1, 0));
            assert_eq!(
                layout.rows(),
                2,
                "full explicit lines are not double-spaced"
            );
            assert_eq!(rows(&layout), [text.split('\n').next().unwrap(), "x"]);
            for code in [KeyCode::Down, KeyCode::Up] {
                key(&mut editor, code, M::NONE);
            }
            assert_eq!(
                editor.draft.cursor, newline,
                "vertical movement preserves edge column"
            );
        }
    }
}
