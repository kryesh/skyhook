//! Exact-text replacement in a UTF-8 file, read, edited and committed in one step.
use skyhook_base::files::Expected;
use skyhook_base::hex::Sha256;
use skyhook_base::limits::WHOLE_VALUE_BYTES;

use crate::fs::{Contents, WriteError};
use crate::op::{Events, Never, Replace, SHOWN_LINES};
use skyhook_base::failure::Operation;
use skyhook_base::failure::{Failure, Fault};

impl crate::op::Operation for Replace {
    type On = crate::local::Local;
    type Event = Never;
    type End = ();
    type Error = Failure;

    fn paths(&mut self) -> Vec<&mut skyhook_base::path::TargetPath> {
        vec![&mut self.path]
    }

    async fn perform(self, _: &super::Local, _: Events<Never>) -> Result<(), Failure> {
        let mut request = self;
        // Each pass edits the file as it is then, and commits only over what it read, so
        // another write committed between the two is kept and the edit is made over it.
        loop {
            let (edit, prepared) = skyhook_base::blocking(move || {
                let prepared = request.prepare();
                (request, prepared)
            })
            .await;
            let Some((contents, read)) = prepared? else {
                return Ok(());
            };
            let written = crate::fs::atomic_write(edit.path.native(), contents, None, read);
            match written.await {
                Ok(_) => return Ok(()),
                Err(WriteError::Changed) => request = edit,
                Err(error) => return Err(error.failure(&edit.path)),
            }
        }
    }
}

impl Replace {
    fn unchanged(&self, operation: Operation, fault: Fault) -> Failure {
        Failure::unchanged(operation, &self.path, fault)
    }

    /// Read and prepare one edit off the async runtime. Only the caller may start
    /// a write, so dropping the operation during preparation cannot commit it.
    fn prepare(&self) -> Result<Option<(Contents<'static>, Option<Expected>)>, Failure> {
        let path = self.path.native();
        // The commit judges the file the path itself names, which the read reads unless
        // a link was put there since the path resolved: that is read through and
        // replaced whole, as any write replaces a link, never written through.
        let named = std::fs::symlink_metadata(path).is_ok_and(|named| named.is_file());
        let input = crate::fs::read_regular_blocking(path, WHOLE_VALUE_BYTES as u64)
            .map_err(|error| self.unchanged(Operation::Read, error.into()))?;
        let mut text = String::from_utf8(input).map_err(|error| {
            let error = error.utf8_error();
            let fault = Fault::NotText {
                valid_up_to: error.valid_up_to(),
                error_len: error.error_len().map(|length| length as u8),
            };
            self.unchanged(Operation::Deserialize, fault)
        })?;
        let (old, new) = (self.old.as_str(), self.new.as_str());
        // Keep the diagnostic offsets, so a mismatch never searches again.
        // A single edit can then reuse the input allocation after hashing it.
        let mut first = [0; SHOWN_LINES + 1];
        let mut found = 0;
        let mut matches = text.match_indices(old);
        for (slot, (offset, _)) in first.iter_mut().zip(&mut matches) {
            *slot = offset;
            found += 1;
        }
        let saved = &first[..found];
        let bytes = replacement_size(text.len(), old.len(), new.len(), self.count);
        let mut output = String::new();
        // A byte-for-byte substitution can count and replace whole blocks rather
        // than appending a pair of slices for every byte of a dense file.
        let bytes_only = old.len() == 1 && new.len() == 1 && found == first.len();
        if bytes_only {
            let rest = &text.as_bytes()[first[SHOWN_LINES] + 1..];
            found += memchr::memchr_iter(old.as_bytes()[0], rest).count();
        } else {
            // Copy a multi-match edit as the offsets arrive, up to the requested
            // count. A count error takes precedence even over a size error.
            if found > 1
                && found == self.count.min(first.len())
                && old != new
                && bytes <= WHOLE_VALUE_BYTES
            {
                let mut copied = 0;
                output.reserve_exact(bytes);
                let mut append = |offset| {
                    output.push_str(&text[copied..offset]);
                    output.push_str(new);
                    copied = offset + old.len();
                };
                for &offset in saved {
                    append(offset);
                }
                while found < self.count
                    && let Some((offset, _)) = matches.next()
                {
                    append(offset);
                    found += 1;
                }
                if found == self.count {
                    output.push_str(&text[copied..]);
                }
            }
            found += matches.count();
        }
        if found != self.count {
            let fault = Fault::CountMismatch {
                expected: self.count,
                found,
                lines: match_lines(&text, saved),
            };
            return Err(self.unchanged(Operation::Validate, fault));
        }
        if found == 0 || old == new {
            return Ok(None);
        }
        if bytes > WHOLE_VALUE_BYTES {
            let limit = WHOLE_VALUE_BYTES;
            return Err(self.unchanged(Operation::Validate, Fault::EditTooLarge { bytes, limit }));
        }
        let read = named.then(|| Expected::Digest(*Sha256::of(text.as_bytes()).as_bytes()));
        if bytes_only {
            output = text.replace(old, new);
        } else if let [offset] = saved {
            text.replace_range(*offset..*offset + old.len(), new);
            output = text;
        }
        Ok(Some((Contents::Bytes(output.into_bytes()), read)))
    }
}

/// Starting lines of the first few matches, one beyond those shown when there are more.
fn match_lines(text: &str, offsets: &[usize]) -> Vec<usize> {
    let mut lines = Vec::with_capacity(offsets.len());
    let (mut line, mut scanned) = (1, 0);
    for &offset in offsets {
        line += memchr::memchr_iter(b'\n', &text.as_bytes()[scanned..offset]).count();
        scanned = offset;
        lines.push(line);
    }
    lines
}

/// The output size if `count` matches fit, or a size beyond the limit if
/// even the matched input wouldn't fit. `count` is not yet trusted.
fn replacement_size(text: usize, old: usize, new: usize, count: usize) -> usize {
    let Some(kept) = text.checked_sub(old.saturating_mul(count)) else {
        return usize::MAX;
    };
    kept.saturating_add(new.saturating_mul(count))
}

#[cfg(test)]
mod tests {
    use super::*;
    use skyhook_base::path::TargetPath;

    #[test]
    fn match_lines_reports_starting_lines_and_one_past_the_shown() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("file");
        let match_lines = |text: &str, old: &str| {
            std::fs::write(&path, text).unwrap();
            let Err(Failure {
                fault: Fault::CountMismatch { lines, .. },
                ..
            }) = edit(&path, old, old, usize::MAX).prepare()
            else {
                panic!("expected a mismatch")
            };
            lines
        };
        assert!(match_lines("a\nb\n", "x").is_empty());
        assert_eq!(match_lines("x x\na\nb\nx\n", "x"), [1, 1, 4]);
        assert_eq!(match_lines("a\nb\nc\nb\nc\n", "b\nc"), [2, 4]);
        assert_eq!(
            match_lines(&"x\n".repeat(12), "x"),
            (1..=SHOWN_LINES + 1).collect::<Vec<_>>()
        );
    }

    #[test]
    fn replacement_size_checks_expansion_shrinkage_and_overflow() {
        assert_eq!(replacement_size(8, 1, 3, 2), 12);
        assert_eq!(replacement_size(8, 3, 1, 2), 4);
        assert_eq!(replacement_size(8, 1, usize::MAX, 2), usize::MAX);
    }

    async fn replace(edit: Replace) -> Result<(), Failure> {
        use crate::target::Target as _;
        let Ok(replaced) = super::super::Local::new(std::env::temp_dir())
            .call(edit)
            .await;
        replaced
    }

    fn edit(path: &std::path::Path, old: &str, new: &str, count: usize) -> Replace {
        Replace {
            path: TargetPath::new(path.to_str().unwrap()),
            old: old.into(),
            new: new.into(),
            count,
        }
    }

    /// A file beyond what a model may supply is still edited, while a replacement
    /// that would grow past the memory guard is refused without mutating; a
    /// mismatch reports counts and lines, never the file's text.
    #[tokio::test]
    async fn replace_edits_large_files_and_refuses_expansion_and_mismatches() {
        use skyhook_base::limits::MODEL_CONTENT_BYTES;
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("large.txt");
        let large = format!("{}needle", "x".repeat(MODEL_CONTENT_BYTES));
        std::fs::write(&path, &large).unwrap();
        replace(edit(&path, "needle", "thread", 1)).await.unwrap();
        let edited = std::fs::read_to_string(&path).unwrap();
        assert_eq!(edited.len(), large.len());
        assert!(edited.ends_with("xthread"));
        let copies = WHOLE_VALUE_BYTES / (MODEL_CONTENT_BYTES - 1) + 1;
        std::fs::write(&path, "x".repeat(copies)).unwrap();
        let new = "y".repeat(MODEL_CONTENT_BYTES - 1);
        let refused = replace(edit(&path, "x", &new, copies)).await;
        assert!(matches!(
            refused,
            Err(Failure {
                fault: Fault::EditTooLarge { .. },
                ..
            })
        ));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "x".repeat(copies));
        std::fs::write(&path, "a a\nb\na\n").unwrap();
        let mismatch = replace(edit(&path, "a", "c", 2)).await.unwrap_err();
        let lines = vec![1, 1, 3];
        let fault = Fault::CountMismatch {
            expected: 2,
            found: 3,
            lines,
        };
        assert_eq!(mismatch.fault, fault);
    }

    #[tokio::test]
    async fn replace_validates_no_ops_and_preserves_hard_links() {
        use crate::fs::live::regular;
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("file");
        std::fs::write(&path, [0xff]).unwrap();
        let invalid = replace(edit(&path, "a", "a", 0)).await.unwrap_err();
        assert!(matches!(invalid.fault, Fault::NotText { .. }));

        let link = root.path().join("link");
        let original = b"a\r\nb\r\n";
        std::fs::write(&path, original).unwrap();
        std::fs::hard_link(&path, &link).unwrap();
        let identity = regular(&link).unwrap();

        let mismatch = replace(edit(&path, "a", "a", 0)).await.unwrap_err();
        assert!(matches!(
            mismatch.fault,
            Fault::CountMismatch { found: 1, .. }
        ));
        assert_eq!(regular(&path).unwrap(), identity);
        for edit in [
            edit(&path, "a\nb", "new", 0),
            edit(&path, "\r\n", "\r\n", 2),
        ] {
            replace(edit).await.unwrap();
            assert_eq!(regular(&path).unwrap(), identity);
            assert_eq!(std::fs::read(&path).unwrap(), original);
        }

        let mismatch = replace(edit(&path, "\r\n", "\n", 1)).await.unwrap_err();
        assert!(matches!(
            mismatch.fault,
            Fault::CountMismatch { found: 2, .. }
        ));
        assert_eq!(regular(&path).unwrap(), identity);
        replace(edit(&path, "\r\n", "\n", 2)).await.unwrap();
        assert_ne!(regular(&path).unwrap(), identity);
        assert_eq!(std::fs::read(&path).unwrap(), b"a\nb\n");
        assert_eq!(std::fs::read(&link).unwrap(), original);
    }

    /// A link at the path is read through and replaced whole by the edited text, what it
    /// leads to left as it was.
    #[tokio::test]
    async fn a_link_at_the_path_is_replaced_by_the_edit() {
        let root = tempfile::tempdir().unwrap();
        let (real, link) = (root.path().join("real.txt"), root.path().join("link.txt"));
        std::fs::write(&real, "alpha").unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        crate::tests::bounded(replace(edit(&link, "alpha", "beta", 1)))
            .await
            .unwrap();
        assert!(std::fs::symlink_metadata(&link).unwrap().is_file());
        assert_eq!(std::fs::read_to_string(&link).unwrap(), "beta");
        assert_eq!(std::fs::read_to_string(&real).unwrap(), "alpha");
    }

    /// Replacements of different text in one file made at once each keep the others'.
    #[tokio::test]
    async fn replacements_made_at_once_keep_each_others_edits() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("shared.txt");
        let words = |prefix| Vec::from_iter((0..16).map(|n| format!("{prefix}{n};")));
        std::fs::write(&path, words("a").concat()).unwrap();
        let edits = (0..16).map(|n| replace(edit(&path, &format!("a{n};"), &format!("b{n};"), 1)));
        for replaced in futures_util::future::join_all(edits).await {
            replaced.unwrap();
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap(), words("b").concat());
    }

    #[tokio::test]
    async fn dense_replacements_keep_non_overlapping_match_counts() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("many");
        let count = SHOWN_LINES + 5;
        let original = "aaa🍎0\0\n".repeat(count);
        for (old, new) in [
            ("aa", ""),
            ("aa", "0\0"),
            ("aa", "longer text"),
            ("0", "\0"),
        ] {
            std::fs::write(&path, &original).unwrap();
            for expected in [1, count - 1, count + 1, usize::MAX] {
                let failure = replace(edit(&path, old, new, expected)).await.unwrap_err();
                assert_eq!(
                    failure.fault,
                    Fault::CountMismatch {
                        expected,
                        found: count,
                        lines: (1..=SHOWN_LINES + 1).collect(),
                    }
                );
            }
            replace(edit(&path, old, new, count)).await.unwrap();
            assert_eq!(
                std::fs::read_to_string(&path).unwrap(),
                original.replace(old, new)
            );
        }
    }

    #[tokio::test]
    async fn replace_matches_and_writes_line_endings_literally() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("endings.txt");
        for (original, old, new, edited) in [
            ("a\r\nb\r\n", "a\nb", "a\nc", None),
            ("a\r\nb\r\n", "a\r\nb", "a\nb", Some("a\nb\r\n")),
            ("a\nb\n", "a\nb", "a\r\nb", Some("a\r\nb\n")),
            ("a\nb\n", "a\r\nb", "a\nc", None),
            ("a\r\nb\nc\r\n", "b\nc", "b\nd", Some("a\r\nb\nd\r\n")),
            ("a\r\nb\nc\r\n", "a\nb", "a\nd", None),
        ] {
            std::fs::write(&path, original).unwrap();
            let result = replace(edit(&path, old, new, 1)).await;
            assert_eq!(result.is_ok(), edited.is_some(), "{original:?} {old:?}");
            let written = std::fs::read_to_string(&path).unwrap();
            assert_eq!(written, edited.unwrap_or(original), "{original:?} {old:?}");
        }
    }
}
