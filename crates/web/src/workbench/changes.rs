//! What a diff shows of a file: each line of a hunk with its number on each side it is of,
//! either in one column or paired side by side, a hunk's header, and the marks an editor's
//! gutter draws for the lines its file changed; and the session's edits, newest first.
use skyhook_display::Edit;
use skyhook_display::session::RecordSeq;
use skyhook_root::{Hunk, Sign};

use super::Keyed;

/// An edit is known by its record, a later one's above an earlier's.
impl Keyed for Edit {
    type Key = RecordSeq;
    type Cursor = RecordSeq;

    fn key(&self) -> RecordSeq {
        self.at
    }
}

/// A line of a hunk as a diff draws it: its number in `HEAD`'s file where it was removed, in
/// the workspace's where it was added, and in both where both hold it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Numbered {
    pub old: Option<u32>,
    pub new: Option<u32>,
    pub sign: Sign,
}

/// The lines of `hunk`, numbered on their sides.
pub fn numbered(hunk: &Hunk) -> Vec<Numbered> {
    let (mut old, mut new) = (hunk.old.start, hunk.new.start);
    let next = |at: &mut u32| {
        *at += 1;
        *at
    };
    hunk.lines
        .iter()
        .map(|line| Numbered {
            old: (line.sign != Sign::Added).then(|| next(&mut old)),
            new: (line.sign != Sign::Removed).then(|| next(&mut new)),
            sign: line.sign,
        })
        .collect()
}

/// Unchanged lines pair with themselves. In each change the hunk lists all
/// removals before additions; the longer side's remaining lines stand alone.
pub fn sides(lines: &[Numbered]) -> Vec<(Option<Numbered>, Option<Numbered>)> {
    let mut rows = Vec::new();
    let unchanged = |line: &Numbered| line.sign == Sign::Unchanged;
    for run in lines.chunk_by(|a, b| unchanged(a) == unchanged(b)) {
        if unchanged(&run[0]) {
            rows.extend(run.iter().map(|&line| (Some(line), Some(line))));
        } else {
            let (old, new) = run.split_at(run.partition_point(|line| line.sign == Sign::Removed));
            for i in 0..old.len().max(new.len()) {
                rows.push((old.get(i).copied(), new.get(i).copied()));
            }
        }
    }
    rows
}

/// `hunk`'s header as a unified diff writes it: `@@ -118,7 +122,10 @@`, an empty side
/// numbered by the line before it.
pub fn header(hunk: &Hunk) -> String {
    let side = |span: skyhook_root::Span| {
        let first = if span.len == 0 {
            span.start
        } else {
            span.start + 1
        };
        format!("{first},{}", span.len)
    };
    format!("@@ -{} +{} @@", side(hunk.old), side(hunk.new))
}

/// How a line of the workspace's file differs from `HEAD`'s, as its gutter marks it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LineMark {
    Added,
    Modified,
}

/// The marks of the workspace's lines `hunks` show changed, by line number from 1: a change
/// that only adds marks its lines added, and one that replaces lines marks them modified; a
/// change that only removes leaves no line of the workspace's to mark.
pub fn marks(hunks: &[Hunk]) -> Vec<(u32, LineMark)> {
    let mut marks = Vec::new();
    for hunk in hunks {
        let lines = numbered(hunk);
        for change in lines.split(|line| line.sign == Sign::Unchanged) {
            let mark = match change.iter().any(|line| line.sign == Sign::Removed) {
                true => LineMark::Modified,
                false => LineMark::Added,
            };
            marks.extend((change.iter()).filter_map(|line| Some((line.new?, mark))));
        }
    }
    marks
}

#[cfg(test)]
mod tests {
    use super::*;
    use skyhook_root::{Line, Span};

    fn hunk(old: (u32, u32), new: (u32, u32), lines: &[(Sign, &str)]) -> Hunk {
        let span = |(start, len)| Span { start, len };
        Hunk {
            old: span(old),
            new: span(new),
            lines: (lines.iter())
                .map(|(sign, text)| Line {
                    sign: *sign,
                    text: (*text).to_owned(),
                    end: skyhook_root::LineEnd::Lf,
                    cut: false,
                })
                .collect(),
        }
    }

    /// A replaced line is numbered on its side and paired with what replaced it, and an
    /// unchanged line numbered on both and beside itself; the header as a unified diff writes
    /// it, an empty side by the line before it; the gutter marks replaced lines modified and
    /// added ones added, and nothing for a removal or an unchanged line.
    #[test]
    fn a_hunk_numbers_its_lines_and_marks_the_workspace_s() {
        let replaced = hunk(
            (116, 3),
            (120, 4),
            &[
                (Sign::Unchanged, "x"),
                (Sign::Removed, "a"),
                (Sign::Added, "b"),
                (Sign::Added, "c"),
                (Sign::Unchanged, "y"),
            ],
        );
        let lines = numbered(&replaced);
        let paired: Vec<_> = (sides(&lines).into_iter())
            .map(|(old, new)| (old.and_then(|line| line.old), new.and_then(|line| line.new)))
            .collect();
        assert_eq!(
            paired,
            [
                (Some(117), Some(121)),
                (Some(118), Some(122)),
                (None, Some(123)),
                (Some(119), Some(124))
            ]
        );
        let numbers: Vec<_> = (lines.iter()).map(|line| (line.old, line.new)).collect();
        assert_eq!(
            numbers,
            [
                (Some(117), Some(121)),
                (Some(118), None),
                (None, Some(122)),
                (None, Some(123)),
                (Some(119), Some(124))
            ]
        );
        assert_eq!(header(&replaced), "@@ -117,3 +121,4 @@");
        let added = hunk((3, 0), (3, 1), &[(Sign::Added, "d")]);
        assert_eq!(header(&added), "@@ -3,0 +4,1 @@");
        let removed = hunk(
            (9, 2),
            (10, 0),
            &[(Sign::Removed, "e"), (Sign::Removed, "f")],
        );
        assert_eq!(
            marks(&[replaced, added, removed]),
            [
                (122, LineMark::Modified),
                (123, LineMark::Modified),
                (4, LineMark::Added)
            ]
        );
    }
}
