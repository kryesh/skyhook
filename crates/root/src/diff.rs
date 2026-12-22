use std::collections::{BTreeMap, BTreeSet};
use std::ops::ControlFlow;

use gix_object::bstr::ByteSlice as _;
use imara_diff::{Algorithm, IndentHeuristic, IndentLevel, InternedInput};
use serde::{Deserialize, Serialize};
use skyhook_base::{
    bounded::Bounded,
    failure::{Failure, Operation as Step, Subject},
    hex::Sha256,
    path::TargetPath,
    workspace::{
        ANSWER_BYTES, Details, Diffed, Difference, FILES, FileDiff, Hunk, LINE_BYTES, LINES, Line,
        LineEnd, MAX_LINES, Refusal, Sign, Span,
    },
};
use skyhook_worker::{
    local::Local,
    op::{Events, Never, Operation, PathKind},
};

use crate::{
    Root,
    changes::{self, Change, Data, Side},
    git::Repository,
    workspace,
};

/// The most lines a file's two sides may hold where they differ, past their common start
/// and end, for its hunks to be worked out: a file past it says only how many lines each
/// side holds. Diffed with Myers' algorithm, under this and [`DIFF_PAIRS`] one file took
/// under half a second on every adversarial pair measured; nothing bounds it more closely,
/// since the diff cannot be stopped once begun.
const DIFF_LINES: usize = 200_000;

/// The most pairs of equal lines, one on each side, where the two sides differ: what
/// Myers' algorithm is slow on, sides of few distinct lines.
const DIFF_PAIRS: u64 = 20_000_000;

/// The unchanged lines a hunk shows either side of each change, where the file has them.
const CONTEXT: u32 = 3;

/// How the workspace differs from the `HEAD` of the repository it is in, file by file,
/// with at most [`LINES`] lines of hunks shown across all of them, and of each file in
/// `extra` as many more as it names.
#[derive(Debug, Deserialize, Serialize)]
pub struct Diff {
    pub base: Base,
    pub extra: BTreeMap<TargetPath, Bounded<0, MAX_LINES>>,
}

/// What a diff compares.
#[derive(Debug, Deserialize, Serialize)]
pub enum Base {
    /// The workspace, against `HEAD`.
    Head(Details),
    /// Those of these paths, and of the files below them, that the workspace holds,
    /// against `HEAD`. A path that resolves outside the workspace is left out.
    HeadLimitedTo(Vec<TargetPath>),
}

/// What an answer may still take: lines of hunks shared by every file, those of the file
/// being diffed alone, and bytes of paths and lines.
struct Budget {
    lines: usize,
    own: usize,
    bytes: usize,
}

impl Budget {
    fn has_lines(&self) -> bool {
        self.bytes != 0 && (self.lines != 0 || self.own != 0)
    }

    /// Take one line, of the shared lines while any are left and then of the file's own,
    /// so a file's own lines change nothing the files after it are shown: whether one was
    /// left.
    fn line(&mut self) -> bool {
        let left = match (self.lines, self.own) {
            (0, 0) => return false,
            (0, _) => &mut self.own,
            _ => &mut self.lines,
        };
        *left -= 1;
        true
    }

    /// Whether one more file, after `listed`, fits with its path of `bytes`, which it then
    /// takes.
    fn file(&mut self, listed: usize, bytes: usize) -> bool {
        let fits = listed < FILES && bytes <= self.bytes;
        if fits {
            self.bytes -= bytes;
        }
        fits
    }
}

impl Operation for Diff {
    type On = Root;
    type Event = Never;
    type End = Diffed;
    type Error = Refusal;

    async fn perform(self, root: &Root, events: Events<Never>) -> Result<Diffed, Refusal> {
        let local: &Local = root.as_ref();
        let (limited, details) = match self.base {
            Base::Head(details) => (None, details),
            Base::HeadLimitedTo(paths) => {
                let paths = paths
                    .into_iter()
                    .map(|path| (path, PathKind::Writable))
                    .collect();
                let resolved = workspace::resolve(local, paths).await;
                let inside = (resolved.into_iter())
                    .filter_map(|path| path.found().ok())
                    .filter(|path| !path.outside);
                (
                    Some(inside.map(|path| path.path).collect::<Vec<_>>()),
                    Details::default(),
                )
            }
        };
        let (root, workspace) = (root.clone(), local.authorization_root().to_owned());
        let extra = self.extra;
        skyhook_base::blocking(move || {
            let stopped = || events.is_closed();
            let Some(repo) = root.repository(&workspace)? else {
                return Ok(Diffed::NotARepository);
            };
            let Some(top) = repo.worktree.relative(&workspace) else {
                return Ok(Diffed::NotARepository);
            };
            let (index, head) = (repo.index()?, repo.head(top.as_ref())?);
            let scopes = match limited {
                None => vec![top.into_owned()],
                Some(paths) => (paths.iter())
                    .filter_map(|path| repo.worktree.relative(path.native()))
                    .map(std::borrow::Cow::into_owned)
                    .collect(),
            };
            let interrupted = |changes::Stopped| {
                let subject = Subject::path(workspace.to_string_lossy().as_ref());
                let stopped = std::io::Error::from(std::io::ErrorKind::BrokenPipe);
                Refusal::Path(Failure::at(Step::Read, subject, stopped))
            };
            let candidates = changes::candidates(&repo, &index, &head, &scopes, &stopped)
                .map_err(interrupted)?;
            let measure = if details.inventory {
                budget_prefix(&repo, &candidates, &details.open, &extra)
            } else {
                0
            };
            let mut files = Vec::new();
            let mut budget = Budget {
                lines: LINES as usize,
                own: 0,
                bytes: ANSWER_BYTES,
            };
            let mut full = std::path::PathBuf::new();
            let mut each = |change: Change| {
                let path = repo.worktree.file_in(change.path.as_ref(), &mut full);
                let Some(path) = path.map(|path| TargetPath::new(path.to_string_lossy())) else {
                    return ControlFlow::Continue(());
                };
                if !budget.file(files.len(), path.as_str().len()) {
                    return ControlFlow::Break(());
                }
                budget.own = extra.get(&path).map_or(0, |&own| u64::from(own) as usize);
                let mark = change.mark;
                let open = details.open.contains(&path);
                let (difference, digest) = if open || !details.inventory {
                    difference(&repo, change, &mut budget, &stopped, true, open)
                } else {
                    if files.len() < measure && budget.has_lines() {
                        difference(&repo, change, &mut budget, &stopped, false, false);
                    }
                    (Difference::Omitted, None)
                };
                files.push(FileDiff {
                    path,
                    mark,
                    difference,
                    digest,
                });
                ControlFlow::Continue(())
            };
            let compared = candidates
                .compare(&repo, &stopped, &mut each)
                .map_err(interrupted)?;
            let more = compared.is_break();
            Ok(Diffed::Files { files, more })
        })
        .await
    }
}

/// How many files' omitted lines can affect this inventory. If even every candidate
/// path and every possible line fit, only lines before a requested file matter.
/// Its position among candidates bounds its position among changes: some candidates
/// may still prove clean. Count extra lines per candidate: lossy names can collide.
fn budget_prefix(
    repo: &Repository,
    candidates: &changes::Candidates,
    open: &BTreeSet<TargetPath>,
    extra: &BTreeMap<TargetPath, Bounded<0, MAX_LINES>>,
) -> usize {
    let mut measure = 0;
    let mut full = std::path::PathBuf::new();
    let prefix = repo.worktree.top.to_string_lossy().len() + 1;
    let mut left = ANSWER_BYTES - LINES as usize * LINE_BYTES;
    for (at, name) in candidates.paths().enumerate() {
        let mut cost = prefix + name.to_str_lossy().len();
        if !open.is_empty() || !extra.is_empty() {
            let Some(full) = repo.worktree.file_in(name, &mut full) else {
                continue;
            };
            let path = TargetPath::new(full.to_string_lossy());
            if open.contains(&path) {
                measure = at;
            }
            if let Some(&lines) = extra.get(&path) {
                cost += u64::from(lines) as usize * LINE_BYTES;
            }
        }
        let Some(rest) = left.checked_sub(cost) else {
            return FILES;
        };
        left = rest;
    }
    measure
}

/// How `change` differs, reading each side once, its hunks taking what `budget` leaves.
fn difference(
    repo: &Repository,
    change: Change,
    budget: &mut Budget,
    stopped: &dyn Fn() -> bool,
    show: bool,
    open: bool,
) -> (Difference, Option<[u8; 32]>) {
    if matches!(change.before, Side::Commit) || matches!(change.after, Side::Commit) {
        return (Difference::Submodule, None);
    }
    let path = change.path.as_ref();
    let before = match change.before.read(repo, path, stopped) {
        Ok(bytes) => bytes,
        Err(unread) => return (Difference::Unread(unread), None),
    };
    match change.after.read(repo, path, stopped) {
        Ok(after) => {
            let digest = match &after {
                Data::File(bytes) if open => Some(*Sha256::of(bytes).as_bytes()),
                _ => None,
            };
            (lines(before.bytes(), after.bytes(), budget, show), digest)
        }
        Err(unread) => (Difference::Unread(unread), None),
    }
}

/// Whether working out how `input`'s sides differ costs more than [`DIFF_LINES`] and
/// [`DIFF_PAIRS`] allow, judged on what lies between their common start and end.
fn costly(input: &InternedInput<&[u8]>) -> bool {
    let (before, after) = (&input.before[..], &input.after[..]);
    let start = before.iter().zip(after).take_while(|(a, b)| a == b).count();
    let (before, after) = (&before[start..], &after[start..]);
    let end = before
        .iter()
        .rev()
        .zip(after.iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let (before, after) = (&before[..before.len() - end], &after[..after.len() - end]);
    if before.len() + after.len() > DIFF_LINES {
        return true;
    }
    let mut counts = vec![(0u64, 0u64); input.interner.num_tokens() as usize];
    before
        .iter()
        .for_each(|token| counts[token.0 as usize].0 += 1);
    after
        .iter()
        .for_each(|token| counts[token.0 as usize].1 += 1);
    let pairs = counts.iter().map(|(was, is)| was * is).sum::<u64>();
    pairs > DIFF_PAIRS
}

/// The lines `before` and `after` differ by, as [`Difference::Lines`] counts and shows
/// them, the hunks taking what `budget` leaves, unchanged lines with changed ones, each line
/// cut at [`LINE_BYTES`].
fn lines(before: &[u8], after: &[u8], budget: &mut Budget, show: bool) -> Difference {
    // A NUL among the first bytes, as Git judges.
    let binary = |bytes: &[u8]| bytes[..bytes.len().min(8000)].contains(&0);
    if binary(before) || binary(after) {
        return Difference::Binary;
    }
    // The tokens include the line endings. Grow with the actual lines, not an estimate
    // extrapolated from the first few (which might all be empty).
    let mut input = InternedInput::default();
    input.update_before(imara_diff::sources::byte_lines(before));
    input.update_after(imara_diff::sources::byte_lines(after));
    if costly(&input) {
        let (old, new) = (input.before.len() as u64, input.after.len() as u64);
        return Difference::Unmeasured { old, new };
    }
    // Myers, not the library's default histogram, which took tens of seconds on pairs inside
    // both bounds: only timing tells the two apart, so no test pins the choice.
    let mut diff = imara_diff::Diff::compute(Algorithm::Myers, &input);
    let indent = |token| IndentLevel::for_ascii_line(input.interner[token].iter().copied(), 8);
    diff.postprocess_with_heuristic(&input, IndentHeuristic::new(indent));
    // Changed lines shown whole: one the answer's bytes cut short is not.
    let mut whole = 0;
    let mut hunks = Vec::new();
    let mut changes = diff.hunks().peekable();
    while budget.has_lines()
        && let Some(first) = changes.next()
    {
        let mut lines = Vec::new();
        let mut append = |sign, tokens: &[imara_diff::Token]| {
            for &token in tokens {
                if budget.bytes == 0 || !budget.line() {
                    break;
                }
                let (line, end) = match input.interner[token] {
                    [line @ .., b'\r', b'\n'] => (line, LineEnd::Crlf),
                    [line @ .., b'\n'] => (line, LineEnd::Lf),
                    line => (line, LineEnd::Missing),
                };
                let room = LINE_BYTES.min(budget.bytes);
                let taken = line.len().min(room);
                let lossy = line[..taken].to_str_lossy();
                let text = cut(&lossy, room);
                budget.bytes -= text.len();
                if show {
                    let cut = taken < line.len() || text.len() < lossy.len();
                    whole += u64::from(sign != Sign::Unchanged && !(cut && room < LINE_BYTES));
                    lines.push(Line {
                        sign,
                        text: text.to_owned(),
                        end,
                        cut,
                    });
                }
            }
        };
        let lead = first.before.start.min(CONTEXT);
        let before = |from: u32, to: u32| &input.before[from as usize..to as usize];
        append(
            Sign::Unchanged,
            before(first.before.start - lead, first.before.start),
        );
        let mut last = first.clone();
        loop {
            append(Sign::Removed, before(last.before.start, last.before.end));
            append(
                Sign::Added,
                &input.after[last.after.start as usize..last.after.end as usize],
            );
            let Some(next) =
                changes.next_if(|next| next.before.start - last.before.end <= 2 * CONTEXT)
            else {
                break;
            };
            append(Sign::Unchanged, before(last.before.end, next.before.start));
            last = next;
        }
        let trail = (input.before.len() as u32 - last.before.end).min(CONTEXT);
        append(
            Sign::Unchanged,
            before(last.before.end, last.before.end + trail),
        );
        if lines.iter().any(|line| line.sign != Sign::Unchanged) {
            let span = |start: u32, end: u32| Span {
                start: start - lead,
                len: end + trail - (start - lead),
            };
            let old = span(first.before.start, last.before.end);
            let new = span(first.after.start, last.after.end);
            hunks.push(Hunk { old, new, lines });
        }
    }
    if !show {
        return Difference::Omitted;
    }
    let (added, removed) = (diff.count_additions() as u64, diff.count_removals() as u64);
    Difference::Lines {
        added,
        removed,
        hunks,
        more: whole < added + removed,
    }
}

/// `text` cut to at most `bytes`, at a character's end.
fn cut(text: &str, bytes: usize) -> &str {
    let end = (0..=bytes.min(text.len()))
        .rev()
        .find(|&end| text.is_char_boundary(end));
    &text[..end.unwrap_or(0)]
}

#[cfg(test)]
mod tests {
    use super::*;
    use skyhook_base::workspace::Mark;

    fn lines(before: &[u8], after: &[u8], budget: &mut Budget) -> Difference {
        super::lines(before, after, budget, true)
    }

    fn budget(lines: usize) -> Budget {
        Budget {
            lines,
            own: 0,
            bytes: ANSWER_BYTES,
        }
    }

    fn line(sign: Sign, text: &str) -> Line {
        Line {
            sign,
            text: text.to_owned(),
            end: LineEnd::Lf,
            cut: false,
        }
    }

    #[test]
    fn hunks_distinguish_line_endings_and_a_missing_final_newline() {
        let shown = lines(b"a\r\nb\nc", b"a\nb\nc\n", &mut budget(5));
        let span = Span { start: 0, len: 3 };
        let hunk = Hunk {
            old: span,
            new: span,
            lines: vec![
                Line {
                    end: LineEnd::Crlf,
                    ..line(Sign::Removed, "a")
                },
                line(Sign::Added, "a"),
                line(Sign::Unchanged, "b"),
                Line {
                    end: LineEnd::Missing,
                    ..line(Sign::Removed, "c")
                },
                line(Sign::Added, "c"),
            ],
        };
        assert_eq!(
            shown,
            Difference::Lines {
                added: 2,
                removed: 2,
                hunks: vec![hunk],
                more: false
            }
        );
    }

    /// The diff of two given texts is the hunks that change one into the other:
    /// each change's removed lines before its added, with up to
    /// [`CONTEXT`] unchanged lines either side, and two changes whose unchanged lines meet
    /// in one hunk. Every line it shows takes one of the lines left, an unchanged one too,
    /// the shared ones first and then the file's own; it is cut inside a hunk if need be,
    /// shows no hunk without a change, and says more were not shown.
    #[test]
    fn hunks_show_the_changes_and_the_lines_around_them_up_to_the_lines_left() {
        let numbered = |line: usize| match line {
            2 => "two".to_owned(),
            9 => "nine".to_owned(),
            18 => "eighteen".to_owned(),
            _ => line.to_string(),
        };
        let before: String = (1..=20).map(|line| format!("{line}\n")).collect();
        let after: String = (1..=20)
            .map(|line| format!("{}\n", numbered(line)))
            .collect();
        let (before, after) = (before.as_bytes(), after.as_bytes());
        let kept = |lines: std::ops::RangeInclusive<usize>| {
            lines.map(|at| line(Sign::Unchanged, &at.to_string()))
        };
        let mut near = vec![line(Sign::Unchanged, "1")];
        near.extend([line(Sign::Removed, "2"), line(Sign::Added, "two")]);
        near.extend(kept(3..=8));
        near.extend([line(Sign::Removed, "9"), line(Sign::Added, "nine")]);
        near.extend(kept(10..=12));
        let near = Hunk {
            old: Span { start: 0, len: 12 },
            new: Span { start: 0, len: 12 },
            lines: near,
        };
        let mut far: Vec<_> = kept(15..=17).collect();
        far.extend([line(Sign::Removed, "18"), line(Sign::Added, "eighteen")]);
        far.extend(kept(19..=20));
        let far = Hunk {
            old: Span { start: 14, len: 6 },
            new: Span { start: 14, len: 6 },
            lines: far,
        };
        let all = |hunks, more| Difference::Lines {
            added: 3,
            removed: 3,
            hunks,
            more,
        };
        let mut whole = budget(usize::MAX);
        let shown = lines(before, after, &mut whole);
        assert_eq!(shown, all(vec![near.clone(), far], false));
        assert_eq!(whole.lines, usize::MAX - 21);
        let mut omitted = budget(usize::MAX);
        super::lines(before, after, &mut omitted, false);
        assert_eq!((omitted.lines, omitted.bytes), (whole.lines, whole.bytes));
        let mut shared_then_own = Budget {
            own: 2,
            ..budget(1)
        };
        let cut = lines(before, after, &mut shared_then_own);
        let first = Hunk {
            lines: near.lines[..3].to_vec(),
            ..near
        };
        assert_eq!(cut, all(vec![first], true));
        assert_eq!((shared_then_own.lines, shared_then_own.own), (0, 0));
        assert_eq!(lines(before, after, &mut budget(1)), all(Vec::new(), true));
    }

    #[test]
    fn a_staged_blob_gives_the_hunks_but_not_an_editor_digest() {
        use gix_index::entry::{Flags, Mode, Stat};
        use gix_object::{Kind, Write as _};

        let top = tempfile::tempdir().unwrap();
        let repo = crate::tests::repository(top.path());
        let objects = gix_odb::at(top.path().join(".git/objects"), repo.worktree.hash).unwrap();
        let id = objects.write_buf(Kind::Blob, b"next\n").unwrap();
        std::fs::write(top.path().join("a"), "next\r\n").unwrap();
        let head = repo.head("".into()).unwrap();
        let mut index = gix_index::State::new(repo.worktree.hash);
        index.dangerously_push_entry(
            Stat::default(),
            id,
            Flags::ASSUME_VALID,
            Mode::FILE,
            "a".into(),
        );
        let found = changes::candidates(&repo, &index, &head, &["".into()], &|| false).unwrap();
        let mut inspect = |change: Change| {
            assert_eq!(change.mark, Mark::Added);
            let (diff, digest) = difference(&repo, change, &mut budget(1), &|| false, true, true);
            assert_eq!(diff, lines(b"", b"next\n", &mut budget(1)));
            assert_eq!(digest, None);
            ControlFlow::Break(())
        };
        let compared = found.compare(&repo, &|| false, &mut inspect).unwrap();
        assert!(compared.is_break());
    }

    /// The size alone settles an oversized addition, even if a stream of the file
    /// would be interrupted. It is the workspace file, not a Git object, that is too big.
    #[test]
    fn an_oversized_untracked_file_reports_its_limit_without_streaming() {
        use crate::git::LIMIT;
        use skyhook_base::failure::Fault;
        use skyhook_base::workspace::Unread;

        let top = tempfile::tempdir().unwrap();
        let repo = crate::tests::repository(top.path());
        let file = std::fs::File::create(top.path().join("large")).unwrap();
        file.set_len(LIMIT + 1).unwrap();
        drop(file);
        let change = Change {
            path: "large".into(),
            mark: Mark::Untracked,
            before: Side::Absent,
            after: Side::File,
        };
        let (diff, digest) = difference(&repo, change, &mut budget(1), &|| true, true, true);
        assert_eq!(digest, None);
        std::assert_matches!(
            diff,
            Difference::Unread(Unread::Workspace(Failure {
                fault: Fault::TooLarge { limit: LIMIT },
                ..
            }))
        );
    }

    /// One file's own lines show more of it, and leave what every other file shows as it
    /// was, wherever it is in path order.
    #[tokio::test]
    async fn a_file_s_own_lines_show_more_of_it_alone() {
        let (root, directory) = crate::tests::root();
        let top = directory.path();
        crate::tests::repository(top);
        let long: String = (0..2 * LINES).map(|line| format!("{line}\n")).collect();
        std::fs::write(top.join("a"), &long).unwrap();
        std::fs::write(top.join("b"), "one\ntwo\n").unwrap();
        std::fs::write(top.join("c"), &long).unwrap();
        let path = |name: &str| TargetPath::new(top.join(name).to_string_lossy());
        let shown = async |extra: &[(&str, u64)]| {
            let extra = (extra.iter())
                .map(|(name, lines)| (path(name), Bounded::try_from(*lines).unwrap()))
                .collect();
            let diff = Diff {
                base: Base::Head(Default::default()),
                extra,
            };
            let Ok(diffed) = crate::tests::bounded(root.run(diff).end()).await;
            let Ok(Diffed::Files { files, .. }) = diffed else {
                panic!("the workspace is in a repository");
            };
            let count = |file: &FileDiff| match &file.difference {
                Difference::Lines { hunks, .. } => {
                    hunks.iter().map(|hunk| hunk.lines.len() as u64).sum()
                }
                _ => panic!("text has lines"),
            };
            files.iter().map(count).collect::<Vec<u64>>()
        };
        assert_eq!(shown(&[]).await, [LINES, 0, 0]);
        assert_eq!(shown(&[("b", LINES)]).await, [LINES, 2, 0]);
        assert_eq!(shown(&[("c", 5)]).await, [LINES, 0, 5]);
        assert_eq!(shown(&[("a", 5), ("c", 7)]).await, [LINES + 5, 0, 7]);
    }

    /// An inventory has the same limits as the detailed answer. The last file can
    /// lose lines or disappear altogether to the *omitted* lines of an earlier file.
    #[tokio::test]
    async fn inventory_keeps_the_exact_byte_cutoff_and_the_open_files_lines() {
        let (root, directory) = crate::tests::root();
        let top = directory.path();
        crate::tests::repository(top);
        let path = |name: &str| TargetPath::new(top.join(name).to_string_lossy());
        let mut wide = vec![b'x'; LINE_BYTES - 3];
        wide.extend_from_slice(b"\xff\r\n");
        let wide = wide.repeat(ANSWER_BYTES / LINE_BYTES);
        std::fs::write(top.join("a"), wide).unwrap();
        std::fs::write(top.join("b"), "one\ntwo\n").unwrap();
        let read = async |base, lines| {
            let extra = [
                (path("a"), Bounded::try_from(lines).unwrap()),
                (path("b"), Bounded::new::<1>()),
            ]
            .into();
            let Ok(diffed) = crate::tests::bounded(root.run(Diff { base, extra }).end()).await;
            let Ok(Diffed::Files { files, more }) = diffed else {
                panic!("the workspace is in a repository");
            };
            (files, more)
        };
        for (lines, cutoff) in [(0, false), (MAX_LINES, true)] {
            let (mut files, more) = read(Base::Head(Default::default()), lines).await;
            assert_eq!(more, cutoff);
            assert_eq!(files.len(), if cutoff { 1 } else { 2 });
            if !cutoff {
                assert!(
                    matches!(&files[1].difference, Difference::Lines { hunks, more: true, .. } if hunks[0].lines.len() == 1)
                );
            }
            let open = |inventory| {
                Base::Head(Details {
                    open: [path("b")].into(),
                    inventory,
                })
            };
            if !cutoff {
                files[1].digest = Some(*Sha256::of("one\ntwo\n").as_bytes());
            }
            assert_eq!(read(open(false), lines).await, (files.clone(), more));
            files[0].difference = Difference::Omitted;
            assert_eq!(read(open(true), lines).await, (files.clone(), more));
            for file in &mut files {
                file.difference = Difference::Omitted;
                file.digest = None;
            }
            let inventory = Base::Head(Details {
                open: BTreeSet::new(),
                inventory: true,
            });
            assert_eq!(read(inventory, lines).await, (files, more));
        }
    }

    /// A line is shown up to [`LINE_BYTES`] and marked cut past them, at a character's
    /// end; the answer's bytes run out inside a line too, and then nothing more is shown.
    #[test]
    fn lines_are_cut_to_their_bytes_and_the_answers() {
        let long = "é".repeat(LINE_BYTES);
        let after = format!("{long}\nshort\n");
        let mut room = Budget {
            bytes: LINE_BYTES + 3,
            ..budget(usize::MAX)
        };
        let Difference::Lines { hunks, more, .. } = lines(b"", after.as_bytes(), &mut room) else {
            panic!("text has lines");
        };
        let shown: Vec<_> = hunks[0]
            .lines
            .iter()
            .map(|line| (line.text.len(), line.cut))
            .collect();
        assert_eq!(shown, [(LINE_BYTES, true), (3, true)]);
        assert!(more);
        assert_eq!(room.bytes, 0);
    }

    /// An answer lists files while their count stays under [`FILES`] and their paths fit
    /// its bytes, which each takes.
    #[test]
    fn an_answer_lists_files_up_to_its_count_and_bytes() {
        let mut room = Budget {
            bytes: 10,
            ..budget(0)
        };
        assert!(room.file(0, 4));
        assert!(!room.file(1, 7));
        assert!(room.file(FILES - 1, 6));
        assert_eq!(room.bytes, 0);
        assert!(!room.file(FILES, 0));
    }

    /// Sides whose differing lines repeat too much, or are too many, are not diffed, and
    /// say how many lines each holds; their common start and end do not count.
    #[test]
    fn a_costly_difference_is_unmeasured() {
        let repeated = |lines: &[u8], times| lines.repeat(times);
        let (ab, ba) = (repeated(b"a\nb\n", 5_000), repeated(b"b\na\n", 5_000));
        assert_eq!(
            lines(&ab, &ba, &mut budget(0)),
            Difference::Unmeasured {
                old: 10_000,
                new: 10_000,
            }
        );
        let distinct = |from: usize, to: usize| {
            let numbered = (from..to).map(|line| format!("{line}\n"));
            numbered.collect::<String>().into_bytes()
        };
        let common = distinct(0, 100_000);
        let mut edited = common.clone();
        edited.extend(distinct(0, 10));
        assert!(matches!(
            lines(&common, &edited, &mut budget(0)),
            Difference::Lines { added: 10, .. }
        ));
        let half = DIFF_LINES / 2 + 1;
        let (many, others) = (distinct(0, half), distinct(half, 2 * half));
        assert!(matches!(
            lines(&many, &others, &mut budget(0)),
            Difference::Unmeasured { .. }
        ));
    }
}
