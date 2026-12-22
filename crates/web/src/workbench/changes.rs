//! What a diff shows of a file: each line of a hunk with its number on each side it is of,
//! either in one column or paired side by side, a hunk's header, and the marks an editor's
//! gutter draws for the lines its file changed.
use crate::opens::{Opens, Read};
use skyhook_base::failure::Fault;
use skyhook_base::path::TargetPath;
use skyhook_base::workspace::{Details, Difference, FileDiff, Hunk, Sign, Span, Unread};
use skyhook_display::{Differences, FilesPush};

/// Changes keeps the last details it showed even if the root goes offline while
/// following just the marks and open files. A full answer serves both views.
#[derive(Default)]
pub struct Comparison {
    pub details: Option<Differences>,
    inventory: Option<Differences>,
    pub unanswered: Option<String>,
    readable: Option<u64>,
}

impl Comparison {
    pub fn current(&self) -> Option<&Differences> {
        self.inventory.as_ref().or(self.details.as_ref())
    }

    /// Include a newly opened file once its first page has landed, so the
    /// comparison can check that read regardless of observation delivery.
    pub fn request(opens: &Opens<String, [u8; 32]>, full: bool) -> Details {
        let open = opens
            .files()
            .iter()
            .filter(|file| !matches!(file.read, Read::Loading))
            .map(|file| TargetPath::new(&file.key))
            .collect();
        Details {
            open,
            inventory: !full,
        }
    }

    /// A new readability generation or recovery from a failed comparison
    /// requires refreshing everything. Otherwise report just changed paths.
    pub fn take(
        &mut self,
        full: bool,
        push: FilesPush,
        readable: u64,
        opens: &Opens<String, [u8; 32]>,
        moved: impl FnMut(&TargetPath, bool),
    ) -> bool {
        let mut all = self.readable.replace(readable) != Some(readable);
        if let FilesPush::Unanswered(refusal) = push {
            self.unanswered = Some(refusal.to_string());
            return all;
        }
        if let FilesPush::Afresh(answer) = push {
            let missed = self.unanswered.take().is_some()
                || self.current().is_some_and(|held| held.answer().is_err());
            all |= missed && answer.is_ok();
            let next = Differences::of(answer);
            if !all
                && !missed
                && let Some(previous) = self.current()
            {
                let keep = |old: &FileDiff, now: &FileDiff| {
                    if now.difference == Difference::Omitted {
                        return true;
                    }
                    let file = opens.files().iter().find(|f| f.key == now.path.as_str());
                    file.is_some_and(|file| confirms(&file.read, old, now))
                };
                next.changed_since(previous, keep, moved);
            }
            if full {
                self.inventory = None;
                self.details = Some(next);
            } else {
                self.inventory = Some(next);
            }
        } else if let Some(held) = self.inventory.as_mut().or(self.details.as_mut()) {
            held.pushed(push, moved);
        }
        all
    }
}

/// Acquiring detail can be the only notice of a change, e.g. to a link
/// target. Keep only a read that agrees with the newly acquired detail.
fn confirms(read: &Read<[u8; 32]>, old: &FileDiff, now: &FileDiff) -> bool {
    let (length, digest) = match read {
        Read::Text(text, Some(at)) => (text.len() as u64, Some(at)),
        Read::Bytes(length, at) => (*length, at.as_ref()),
        Read::Partial { length, .. } => (*length, None),
        _ => return false,
    };
    match (&now.digest, &now.difference) {
        (Some(at), _) => old.digest.is_none() && digest == Some(at),
        (None, Difference::Unread(Unread::Workspace(error))) => {
            old.difference == Difference::Omitted
                && matches!(error.fault, Fault::TooLarge { limit } if length > limit)
        }
        _ => false,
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
    let side = |span: Span| {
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
    use skyhook_base::workspace::{Diffed, Line, LineEnd, Mark, Part, Refusal, Unreadable};

    fn answer(name: &str, difference: Difference) -> FilesPush {
        FilesPush::Afresh(Ok(Diffed::Files {
            files: vec![FileDiff {
                path: name.into(),
                mark: Mark::Modified,
                difference,
                digest: None,
            }],
            more: false,
        }))
    }

    #[test]
    fn an_inventory_tracks_the_latest_marks_but_keeps_the_last_displayed_details() {
        let mut held = Comparison::default();
        let mut opens = Opens::default();
        let take = |held: &mut Comparison, opens: &Opens<_, _>, full, push| {
            let mut changed = Vec::new();
            held.take(full, push, 1, opens, |path, moved| {
                changed.push((path.clone(), moved))
            });
            changed
        };
        assert!(take(&mut held, &opens, false, answer("a", Difference::Omitted)).is_empty());
        assert!(held.details.is_none());
        // Changes sees a new link target while the editor is reading the old
        // destination. Opening the path adds no digest or other Git delta.
        let key = "a".to_owned();
        let first = opens.tab(key.clone()).unwrap();
        let link = answer(
            &key,
            Difference::Lines {
                added: 1,
                removed: 1,
                hunks: vec![],
                more: true,
            },
        );
        assert_eq!(
            take(&mut held, &opens, true, link.clone()),
            [("a".into(), false)]
        );
        let (_, again) = opens.changed_where(|path| *path == key).pop().unwrap();
        opens.read(first, Read::Text("old".into(), Some([0; 32])));
        assert_eq!(opens.shown().unwrap().read, Read::Loading);
        opens.read(again, Read::Text("new".into(), Some([1; 32])));
        assert!(take(&mut held, &opens, true, link).is_empty());
        assert_eq!(opens.shown().unwrap().text(), "new");
        assert_eq!(
            take(&mut held, &opens, true, answer("a", Difference::Submodule)),
            [("a".into(), false)]
        );
        let previous = held.details.clone();
        opens.close(&key);
        opens.tab(key).unwrap();
        assert!(Comparison::request(&opens, false).open.is_empty());
        assert!(take(&mut held, &opens, false, answer("a", Difference::Omitted)).is_empty());
        let push = FilesPush::Changed {
            files: vec![FileDiff {
                path: "b".into(),
                mark: Mark::Added,
                difference: Difference::Omitted,
                digest: None,
            }],
            gone: vec!["a".into()],
            more: true,
        };
        assert_eq!(
            take(&mut held, &opens, false, push),
            [("a".into(), true), ("b".into(), true)]
        );
        assert_eq!(held.details, previous);
        let current = held.current().unwrap();
        assert!(current.more());
        assert_eq!(current.file("b").unwrap().mark, Mark::Added);
        assert!(current.file("a").is_none());
        // A different mark invalidates an open read even without detail.
        opens.tab("b".to_owned()).unwrap();
        assert_eq!(
            take(&mut held, &opens, false, answer("b", Difference::Omitted)),
            [("b".into(), false)]
        );
        assert_eq!(
            take(&mut held, &opens, true, answer("b", Difference::Binary)),
            [("b".into(), false)]
        );
        assert_eq!(held.current(), held.details.as_ref());
    }

    #[test]
    fn only_matching_over_limit_detail_preserves_pages_without_a_digest() {
        use skyhook_base::files::ReadFrom;
        use skyhook_display::{FileRead, PageEnd};

        let key = "a".to_owned();
        let check = |opens: &Opens<_, _>| {
            let unread = |fault: Fault| Difference::Unread(Unread::Workspace(fault.into()));
            let denied = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
            for (detail, refresh) in [
                (unread(Fault::TooLarge { limit: 3 }), false),
                (unread(denied.into()), true),
                (unread(Fault::TooLarge { limit: 4 }), true),
                (Difference::Binary, true),
            ] {
                let mut held = Comparison::default();
                let marks = answer(&key, Difference::Omitted);
                held.take(false, marks, 1, opens, |_, _| unreachable!());
                let mut changed = false;
                let push = answer(&key, detail);
                assert!(!held.take(false, push, 1, opens, |_, _| changed = true));
                assert_eq!(changed, refresh);
            }
        };
        let mut opens = Opens::default();
        let first = opens.tab(key.clone()).unwrap();
        opens.page(
            first,
            FileRead {
                offset: 0,
                bytes: b"nex".to_vec().into(),
                end: PageEnd::More { length: 4 },
            },
        );
        check(&opens);
        assert_eq!(opens.whole(&key), Some((first, ReadFrom::Byte(3))));
        opens.page(
            first,
            FileRead {
                offset: 3,
                bytes: b"t".to_vec().into(),
                end: PageEnd::File,
            },
        );
        check(&opens);
        for digest in [None, Some([0; 32])] {
            let (_, again) = opens.changed_where(|_| true).pop().unwrap();
            opens.read(again, Read::Bytes(4, digest));
            check(&opens);
        }
    }

    #[test]
    fn an_edit_on_either_side_of_the_first_detail_refreshes_the_read_once() {
        use skyhook_base::hex::Sha256;

        // The visible detail can stay identical (e.g. a cut line). A command
        // that wrote before this answer but exits later prompts no further push.
        let detail = |text: &str| {
            Differences::of(Ok(Diffed::Files {
                files: vec![FileDiff {
                    path: "a".into(),
                    mark: Mark::Modified,
                    difference: Difference::Binary,
                    digest: Some(*Sha256::of(text).as_bytes()),
                }],
                more: false,
            }))
        };
        let (old, new) = (detail("old"), detail("new"));
        for first in [&old, &new] {
            let mut held = Comparison::default();
            let mut opens = Opens::default();
            let full = answer("a", Difference::Binary);
            held.take(true, full, 1, &opens, |_, _| unreachable!());
            let read = opens.tab("a".to_owned()).unwrap();
            assert!(Comparison::request(&opens, false).open.is_empty());
            let at = *Sha256::of("old").as_bytes();
            opens.read(read, Read::Text("old".into(), Some(at)));
            assert_eq!(Comparison::request(&opens, false).open, ["a".into()].into());

            let mut changed = Vec::new();
            let mut take = |push| {
                assert!(!held.take(false, push, 1, &opens, |path, _| changed.push(path.clone())))
            };
            // The inventory requested when leaving Changes arrives just after
            // the editor read. Only the subsequent detail can invalidate it.
            take(answer("a", Difference::Omitted));
            take(first.since(None).unwrap());
            if let Some(delta) = new.since(Some(first)) {
                take(delta);
            }
            assert_eq!(changed, ["a".into()]);
        }
    }

    #[test]
    fn recovery_waits_for_a_usable_comparison_even_across_subscriptions() {
        for refused in [false, true] {
            let mut held = Comparison::default();
            let mut opens = Opens::default();
            let failed = FilesPush::Unanswered(skyhook_display::Refusal::Disconnected);
            assert!(held.take(false, failed, 1, &opens, |_, _| unreachable!()));
            let first = opens.tab("a".to_owned()).unwrap();
            opens.read(first, Read::Text("old".into(), Some([0; 32])));
            if refused {
                let refusal = Refusal::Repository(Unreadable {
                    part: Part::Index,
                    reason: "unreadable".into(),
                });
                let error = FilesPush::Afresh(Err(refusal));
                assert!(!held.take(true, error, 1, &opens, |_, _| unreachable!()));
                assert!(held.current().unwrap().answer().is_err());
            }
            let clean = FilesPush::Afresh(Ok(Diffed::Files {
                files: vec![],
                more: false,
            }));
            let all = held.take(false, clean.clone(), 1, &opens, |_, _| unreachable!());
            assert!(all);
            assert!(held.unanswered.is_none());
            assert!(!held.take(false, clean, 1, &opens, |_, _| unreachable!()));
        }
    }

    fn hunk(old: (u32, u32), new: (u32, u32), lines: &[(Sign, &str)]) -> Hunk {
        let span = |(start, len)| Span { start, len };
        Hunk {
            old: span(old),
            new: span(new),
            lines: (lines.iter())
                .map(|(sign, text)| Line {
                    sign: *sign,
                    text: (*text).to_owned(),
                    end: LineEnd::Lf,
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
