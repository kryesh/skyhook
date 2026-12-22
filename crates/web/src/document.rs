//! The text shared by a mounted editor and its caller. Replacements count UTF-16
//! units as JavaScript does, with the file's actual line endings on both sides.

use std::sync::Arc;

#[derive(Default)]
pub(crate) struct Document {
    text: Arc<String>,
    // Locate the next edit from the last one, not from the start of the file.
    unit: usize,
    byte: usize,
}

impl Document {
    /// The caller replaced the text. Send just a new page where one was appended,
    /// unless a CRLF split across pages replaces a break the editor already holds.
    pub fn set(&mut self, next: Arc<String>) -> Option<(&str, bool)> {
        if self.text == next {
            return None;
        }
        let append = next
            .strip_prefix(self.text.as_str())
            .is_some_and(|rest| !self.text.ends_with('\r') || !rest.starts_with('\n'));
        let from = if append { self.text.len() } else { 0 };
        self.text = next;
        self.unit = 0;
        self.byte = 0;
        Some((&self.text[from..], append))
    }

    pub fn edit(&mut self, from: usize, removed: usize, insert: String) -> Arc<String> {
        if removed == 0 && insert.is_empty() {
            return self.text.clone();
        }
        let start = self.at(from);
        self.byte = start;
        self.unit = from;
        let end = self.at(from + removed);
        self.text = Arc::new(if start == 0 && end == self.text.len() {
            insert
        } else {
            [&self.text[..start], &insert, &self.text[end..]].concat()
        });
        self.text.clone()
    }

    fn at(&self, target: usize) -> usize {
        // For a jump back towards the top, start at the nearer of the two known offsets.
        if target < self.unit / 2 {
            bytes(self.text.chars(), target)
        } else if target < self.unit {
            self.byte - bytes(self.text[..self.byte].chars().rev(), self.unit - target)
        } else {
            self.byte + bytes(self.text[self.byte..].chars(), target - self.unit)
        }
    }
}

// Editor replacements always cover complete Unicode scalars, even when
// a CodeMirror operation splits a surrogate pair.
fn bytes(chars: impl Iterator<Item = char>, mut units: usize) -> usize {
    let mut bytes = 0;
    for c in chars {
        if units == 0 {
            break;
        }
        units -= c.len_utf16();
        bytes += c.len_utf8();
    }
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn editor_moves_in_utf16_without_normalizing_the_file() {
        let mut doc = Document::default();
        doc.set(Arc::new("a\r\né🙂\rb\nc".to_owned()));
        let first = doc.edit(7, 1, "😐".to_owned());
        assert_eq!(*first, "a\r\né🙂\r😐\nc");
        assert_eq!(doc.set(first.clone()), None);
        assert_eq!(*doc.edit(9, 0, "!".to_owned()), "a\r\né🙂\r😐!\nc");
        assert_eq!(*doc.edit(7, 2, "b".to_owned()), "a\r\né🙂\rb!\nc");
        assert_eq!(*doc.edit(3, 4, String::new()), "a\r\nb!\nc");
        assert_eq!(doc.set(first), Some(("a\r\né🙂\r😐\nc", false)));
        assert_eq!(*doc.edit(0, 11, "x\r".to_owned()), "x\r");
        assert_eq!(
            doc.set(Arc::new("x\r\ny".to_owned())),
            Some(("x\r\ny", false))
        );
        assert_eq!(
            doc.set(Arc::new("x\r\ny\nz".to_owned())),
            Some(("\nz", true))
        );
    }
}
