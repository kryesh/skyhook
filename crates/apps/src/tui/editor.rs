use super::composer::ComposerLayout;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers as M};
use unicode_segmentation::{GraphemeCursor, UnicodeSegmentation};

use std::{collections::VecDeque, ops::Range};
use zeroize::Zeroizing;

pub(super) const HISTORY_LIMIT: usize = 100;

/// Push onto a bounded undo/redo stack, forgetting the oldest entry.
pub(super) fn push_history<T>(history: &mut VecDeque<T>, entry: T) {
    if history.len() >= HISTORY_LIMIT {
        history.pop_front();
    }
    history.push_back(entry);
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum EditOutcome {
    #[default]
    Ignored,
    /// Handled without changing text: navigation or a boundary no-op.
    Handled,
    Changed,
}
impl EditOutcome {
    pub const fn handled(text_changed: bool) -> Self {
        if text_changed {
            Self::Changed
        } else {
            Self::Handled
        }
    }
    pub fn text_changed(self) -> bool {
        self == Self::Changed
    }
}

/// Where a movement or deletion reaches from the cursor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Motion {
    Previous,
    Next,
    WordBack,
    WordForward,
    LineStart,
    LineEnd,
    Start,
    End,
    /// The visual row above or below, keeping the column.
    Up,
    Down,
}

/// One editing action, read from a key the same way for every text field.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Edit {
    Move {
        motion: Motion,
        extend: bool,
    },
    /// The selection, or else the text up to where `motion` reaches.
    Delete(Motion),
    /// The text to the line boundary, whatever is selected. Forward at the end
    /// of a line joins the next one.
    DeleteLine {
        forward: bool,
    },
    Insert(char),
    Undo,
    Redo,
}
impl Edit {
    pub fn parse(key: KeyEvent) -> Option<Self> {
        let ctrl = key.modifiers.contains(M::CONTROL);
        let alt = key.modifiers.contains(M::ALT);
        let word = ctrl || alt;
        let motion = match key.code {
            KeyCode::Left if word => Motion::WordBack,
            KeyCode::Left => Motion::Previous,
            KeyCode::Right if word => Motion::WordForward,
            KeyCode::Right => Motion::Next,
            KeyCode::Home if ctrl => Motion::Start,
            KeyCode::End if ctrl => Motion::End,
            KeyCode::Home => Motion::LineStart,
            KeyCode::End => Motion::LineEnd,
            KeyCode::Up => Motion::Up,
            KeyCode::Down => Motion::Down,
            KeyCode::Char('a') if ctrl => Motion::LineStart,
            KeyCode::Char('e') if ctrl => Motion::LineEnd,
            KeyCode::Char('b') if alt => Motion::WordBack,
            KeyCode::Char('b') if ctrl => Motion::Previous,
            KeyCode::Char('f') if alt => Motion::WordForward,
            KeyCode::Char('f') if ctrl => Motion::Next,
            // Legacy terminals send Ctrl+Shift+Z as Ctrl+Z, so only some can redo with it.
            KeyCode::Char('z') if ctrl && key.modifiers.contains(M::SHIFT) => {
                return Some(Self::Redo);
            }
            KeyCode::Char('Z') if ctrl => return Some(Self::Redo),
            KeyCode::Char('-' | 'z') if ctrl => return Some(Self::Undo),
            KeyCode::Char('.' | 'y') if ctrl => return Some(Self::Redo),
            KeyCode::Char('u') if ctrl => return Some(Self::DeleteLine { forward: false }),
            KeyCode::Char('k') if ctrl => return Some(Self::DeleteLine { forward: true }),
            KeyCode::Backspace if word => return Some(Self::Delete(Motion::WordBack)),
            KeyCode::Char('w') if ctrl => return Some(Self::Delete(Motion::WordBack)),
            KeyCode::Backspace => return Some(Self::Delete(Motion::Previous)),
            KeyCode::Delete | KeyCode::Char('d') if word => {
                return Some(Self::Delete(Motion::WordForward));
            }
            KeyCode::Delete => return Some(Self::Delete(Motion::Next)),
            KeyCode::Char(c) if !word => return Some(Self::Insert(c)),
            _ => return None,
        };
        let extend = key.modifiers.contains(M::SHIFT);
        Some(Self::Move { motion, extend })
    }
}

/// A text field that carries out every [`Edit`] through its own primitives.
pub trait TextField {
    fn text(&self) -> &str;
    fn cursor(&self) -> usize;
    fn anchor(&self) -> Option<usize>;
    /// The run containing `offset`. Each inline object forms a run of its own,
    /// so neither graphemes nor words can straddle it.
    fn run(&self, _offset: usize) -> Range<usize> {
        0..self.text().len()
    }
    /// The grapheme holding `offset`; empty at the end of the text.
    fn unit(&self, offset: usize) -> Range<usize> {
        let run = self.run(offset);
        let start = run.start;
        let text = &self.text()[run];
        let mut cursor = GraphemeCursor::new(offset - start, text.len(), true);
        if !cursor.is_boundary(text, 0).expect("complete text") {
            cursor.prev_boundary(text, 0).expect("complete text");
        }
        let from = cursor.cur_cursor();
        cursor.next_boundary(text, 0).expect("complete text");
        start + from..start + cursor.cur_cursor()
    }
    /// Where Up or Down lands, keeping a column across shorter visual rows.
    /// A field drawn on a single row stays put.
    fn vertical(&mut self, _down: bool) -> usize {
        self.cursor()
    }
    /// Forget the column vertical movement keeps.
    fn forget_column(&mut self) {}
    /// Move the cursor to a unit boundary, selecting from `anchor`.
    fn place(&mut self, cursor: usize, anchor: Option<usize>);
    /// Delete `range` as one undoable edit; only an actual deletion enters history.
    fn erase(&mut self, range: Range<usize>) -> bool;
    fn insert(&mut self, text: &str) -> EditOutcome;
    /// Undo (or redo) one edit, moving the current state onto the opposite stack.
    fn step_history(&mut self, redo: bool) -> bool;

    fn selection(&self) -> Range<usize> {
        let cursor = self.cursor();
        let anchor = self.anchor().unwrap_or(cursor);
        anchor.min(cursor)..anchor.max(cursor)
    }

    fn handle(&mut self, key: KeyEvent) -> EditOutcome {
        Edit::parse(key).map_or(EditOutcome::Ignored, |edit| self.apply(edit))
    }

    fn apply(&mut self, edit: Edit) -> EditOutcome {
        let cursor = self.cursor();
        let text_changed = match edit {
            Edit::Move { motion, extend } => {
                let target = self.target(motion);
                let anchor = extend.then(|| self.anchor().unwrap_or(cursor));
                self.place(target, anchor);
                if !matches!(motion, Motion::Up | Motion::Down) {
                    self.forget_column();
                }
                return EditOutcome::Handled;
            }
            Edit::Delete(motion) => {
                let mut range = self.selection();
                if range.is_empty() {
                    let target = self.target(motion);
                    range = target.min(cursor)..target.max(cursor);
                }
                self.erase(range)
            }
            Edit::DeleteLine { forward: false } => {
                let start = self.target(Motion::LineStart);
                self.erase(start..cursor)
            }
            Edit::DeleteLine { forward: true } => {
                let end = match self.target(Motion::LineEnd) {
                    end if end == cursor => self.target(Motion::Next),
                    end => end,
                };
                self.erase(cursor..end)
            }
            Edit::Insert(c) => {
                let mut bytes = Zeroizing::new([0; 4]);
                self.insert(c.encode_utf8(&mut bytes[..])).text_changed()
            }
            Edit::Undo => self.step_history(false),
            Edit::Redo => self.step_history(true),
        };
        EditOutcome::handled(text_changed)
    }

    fn target(&mut self, motion: Motion) -> usize {
        let (text, cursor) = (self.text(), self.cursor());
        match motion {
            Motion::Previous => self.step(cursor, false).map_or(0, |unit| unit.start),
            Motion::Next => self.step(cursor, true).map_or(cursor, |unit| unit.end),
            Motion::WordBack => self.word(false),
            Motion::WordForward => self.word(true),
            Motion::LineStart => text[..cursor].rfind('\n').map_or(0, |i| i + 1),
            Motion::LineEnd => {
                let end = text[cursor..].find('\n').map_or(text.len(), |i| cursor + i);
                self.unit(end).start
            }
            Motion::Start => 0,
            Motion::End => text.len(),
            Motion::Up | Motion::Down => self.vertical(motion == Motion::Down),
        }
    }

    /// The unit beside `offset`, before or after it.
    fn step(&self, offset: usize, forward: bool) -> Option<Range<usize>> {
        if forward {
            (offset < self.text().len()).then(|| self.unit(offset))
        } else {
            let before = self.text()[..offset].chars().next_back()?;
            Some(self.unit(offset - before.len_utf8()))
        }
    }

    fn word(&self, forward: bool) -> usize {
        // Keep one iterator through the word: restarting at each flag would
        // recount all preceding regional indicators.
        fn remaining<'a>(graphemes: impl Iterator<Item = &'a str>) -> usize {
            graphemes
                .take_while(|g| !g.chars().all(char::is_whitespace))
                .map(str::len)
                .sum()
        }

        let text = self.text();
        let mut end = self.cursor();
        while let Some(unit) = self.step(end, forward) {
            end = if forward { unit.end } else { unit.start };
            if text[unit.clone()].chars().all(char::is_whitespace) {
                continue;
            }
            let run = self.run(unit.start);
            return if forward {
                end + remaining(text[end..run.end].graphemes(true))
            } else {
                end - remaining(text[run.start..end].graphemes(true).rev())
            };
        }
        end
    }
}

/// Text whose every allocation, including those retired by growth, is wiped.
/// There is no `DerefMut`: mutation never lets String retire an unwiped
/// allocation. This covers its own buffers, not copies callers make from them
/// (layout, expansion, sending), the allocator's, or the terminal's.
#[derive(Clone, Default, PartialEq, Eq)]
pub(super) struct SensitiveText(Zeroizing<String>);

impl From<String> for SensitiveText {
    fn from(text: String) -> Self {
        Self(text.into())
    }
}

impl std::ops::Deref for SensitiveText {
    type Target = str;
    fn deref(&self) -> &str {
        &self.0
    }
}

impl SensitiveText {
    pub(super) fn replace_range(&mut self, range: Range<usize>, replacement: &str) -> bool {
        if &self.0[range.clone()] == replacement {
            return false;
        }
        let new_len = self.0.len() - range.len() + replacement.len();
        if new_len > self.0.capacity() {
            // Allocate before copying any secret bytes; the old owner wipes on replacement.
            let mut next = Self::from(String::with_capacity(new_len));
            next.0.push_str(&self.0[..range.start]);
            next.0.push_str(replacement);
            next.0.push_str(&self.0[range.end..]);
            *self = next;
        } else {
            self.0.replace_range(range, replacement);
        }
        true
    }
}

#[derive(Clone, Default)]
pub struct Editor {
    text: SensitiveText,
    cursor: usize,
    anchor: Option<usize>,
    undo: VecDeque<(SensitiveText, usize)>,
    redo: VecDeque<(SensitiveText, usize)>,
}
impl Editor {
    /// Use the composer's visual rows without changing plain-text editing.
    pub fn layout(&self, width: usize) -> ComposerLayout {
        ComposerLayout::plain_text(&self.text, self.cursor, self.anchor, width)
    }

    pub fn set(&mut self, text: String) {
        self.text = text.into();
        self.cursor = self.text.len();
        self.anchor = None;
    }
    fn save(&mut self) {
        push_history(&mut self.undo, (self.text.clone(), self.cursor));
        self.redo.clear();
    }
}
impl TextField for Editor {
    fn text(&self) -> &str {
        &self.text
    }
    fn cursor(&self) -> usize {
        self.cursor
    }
    fn anchor(&self) -> Option<usize> {
        self.anchor
    }
    fn place(&mut self, cursor: usize, anchor: Option<usize>) {
        (self.cursor, self.anchor) = (cursor, anchor);
    }
    fn erase(&mut self, range: Range<usize>) -> bool {
        let changed = !range.is_empty();
        if changed {
            self.save();
        }
        self.anchor = None;
        self.text.replace_range(range.clone(), "");
        self.cursor = range.start;
        changed
    }
    fn insert(&mut self, text: &str) -> EditOutcome {
        self.save();
        let range = self.selection();
        let cursor = range.start + text.len();
        let text_changed = self.text.replace_range(range, text);
        self.place(cursor, None);
        EditOutcome::handled(text_changed)
    }
    fn step_history(&mut self, redo: bool) -> bool {
        let (from, to) = if redo {
            (&mut self.redo, &mut self.undo)
        } else {
            (&mut self.undo, &mut self.redo)
        };
        let Some((text, cursor)) = from.pop_back() else {
            return false;
        };
        let changed = *self.text != *text;
        push_history(to, (std::mem::replace(&mut self.text, text), self.cursor));
        self.cursor = cursor;
        self.anchor = None;
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn press(editor: &mut dyn TextField, code: KeyCode, modifiers: M) -> EditOutcome {
        editor.handle(KeyEvent::new(code, modifiers))
    }

    fn undo(editor: &mut Editor) {
        press(editor, KeyCode::Char('-'), M::CONTROL);
    }

    #[test]
    fn line_deletion_clears_selection_before_insert_copy_and_undo() {
        for shortcut in ['u', 'k'] {
            for text in ["abcdef", "a👩‍💻é界xy"] {
                let mut editor = Editor::default();
                editor.insert(text);
                for _ in 0..3 {
                    press(&mut editor, KeyCode::Left, M::SHIFT);
                }
                press(&mut editor, KeyCode::Char(shortcut), M::CONTROL);
                assert_eq!(editor.anchor, None);
                editor.insert("x");
                undo(&mut editor);
                undo(&mut editor);
                assert_eq!((editor.text(), editor.anchor), (text, None));
            }
        }
    }

    #[test]
    fn editor_effects_distinguish_changes_navigation_and_boundary_noops() {
        fn check(editor: &mut dyn TextField) {
            assert_eq!(
                press(editor, KeyCode::Backspace, M::NONE),
                EditOutcome::Handled
            );
            assert_eq!(press(editor, KeyCode::Esc, M::NONE), EditOutcome::Ignored);
            assert!(!editor.insert("").text_changed());
            assert!(editor.insert("aé👩‍💻").text_changed());
            assert_eq!(press(editor, KeyCode::Left, M::SHIFT), EditOutcome::Handled);
            // Replacing the selected grapheme with itself is not a change.
            assert_eq!(editor.insert("👩‍💻"), EditOutcome::Handled);
            assert!(press(editor, KeyCode::Backspace, M::NONE).text_changed());
            assert_eq!(editor.text(), "aé");
            press(editor, KeyCode::Left, M::SHIFT);
            assert!(editor.insert("界").text_changed());
            assert_eq!(editor.text(), "a界");
        }
        check(&mut Editor::default());
        check(&mut crate::tui::composer::Composer::default());
    }

    #[test]
    fn undo_keeps_whole_graphemes_across_replacement_and_deletion() {
        let mut editor = Editor::default();
        // A longer replacement preserves both sides and can be undone.
        editor.set("aé界".into());
        press(&mut editor, KeyCode::Left, M::NONE);
        press(&mut editor, KeyCode::Left, M::SHIFT);
        editor.insert("👩‍💻");
        assert_eq!(editor.text(), "a👩‍💻界");
        undo(&mut editor);
        assert_eq!(editor.text(), "aé界");
        // Deletion and undo keep whole graphemes.
        let mut e = Editor::default();
        e.insert("a👩‍💻é");
        assert_eq!(e.layout(3).cursor, (1, 1));
        assert_eq!(e.layout(3).cursor_position("a👩‍💻".len()), (1, 0));
        press(&mut e, KeyCode::Backspace, M::NONE);
        assert_eq!((e.layout(3).cursor, e.text()), ((1, 0), "a👩‍💻"));
        press(&mut e, KeyCode::Backspace, M::NONE);
        assert_eq!(e.text(), "a");
        undo(&mut e);
        assert_eq!(e.text(), "a👩‍💻");
    }
}
