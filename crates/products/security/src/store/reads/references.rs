//! A record's text as someone without the run reads it. Its agents name records to each other by
//! number and files by where they are on their machine; neither means anything outside the run.

use std::borrow::Cow;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::ops::{ControlFlow, Range};

use pulldown_cmark::{Event, Tag};
use skyhook::db::{Cells, Db};
use skyhook_base::{host::Os, path::TargetPath};

use super::*;

/// What a number in a text may stand for.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Named {
    /// A record with a title to call it by.
    Node(NodeKind),
    Evidence,
    Test,
    Environment,
    Task,
}

/// A run's records by what its texts name them with.
pub(super) struct References {
    titles: HashMap<i64, (NodeKind, String)>,
    /// The last number of each kind of record without a title.
    untitled: [(Named, i64); 4],
    workspace: TargetPath,
    target: String,
}

impl References {
    pub(super) fn of(db: &Db, workspace: String, target: String) -> Result<Self> {
        let mut titles = HashMap::new();
        db.scan(
            "SELECT id,kind,title FROM node",
            Vec::new(),
            |row| -> Result<_> {
                let (id, named) = Cells::of(row).read()?;
                titles.insert(id, named);
                Ok(ControlFlow::Continue(()))
            },
        )?;
        let last = |sql| stored(db, sql, Vec::new());
        let mut references = Self {
            titles,
            untitled: [
                (
                    Named::Evidence,
                    last("SELECT ifnull(max(id),0) FROM evidence")?,
                ),
                (Named::Test, last("SELECT ifnull(max(id),0) FROM test")?),
                (
                    Named::Environment,
                    last("SELECT ifnull(max(id),0) FROM environment")?,
                ),
                (Named::Task, last("SELECT ifnull(max(id),0) FROM task")?),
            ],
            workspace: workspace.into(),
            target,
        };
        // A title written into a text reads as the text does.
        let spelled = |(id, (kind, title)): (&i64, &(NodeKind, String))| {
            (*id, (*kind, references.spelled(title)))
        };
        references.titles = references.titles.iter().map(spelled).collect();
        Ok(references)
    }

    /// Write a location's file from the workspace.
    pub(super) fn place(&self, location: &mut Location) {
        let file = match location {
            Location::Code(site) => &mut site.file,
            Location::Binary(site) => &mut site.image,
            Location::Interface(_) => return,
        };
        // What is left of a file's path, or the target's name, is never blank.
        if let Ok(placed) = self.placed(file.as_str()).try_into() {
            *file = placed;
        }
    }

    /// `text` with each path in the workspace written from there. The workspace's own path can
    /// be part of another, `/src` of `lib/src/a.c` and `/src2`, which stays.
    fn placed(&self, text: &str) -> String {
        let windows = self.workspace.is_absolute(Os::Windows);
        let workspace = slashed(self.workspace.as_str(), windows);
        let workspace = workspace.trim_end_matches('/');
        if workspace.is_empty() {
            return text.to_owned();
        }
        let mut placed = String::with_capacity(text.len());
        let mut copied = 0;
        let search = slashed(text, windows);
        for (at, _) in search.match_indices(workspace) {
            let (before, after) = (&search[..at], &search[at + workspace.len()..]);
            let run = &before[before.trim_end_matches(in_path).len()..];
            // A compiler's `-I/src/include` names the path itself.
            let begins = !before.ends_with([')', '}'])
                && (run.is_empty() || run.len() == 2 && run.starts_with('-'));
            let ends =
                after.starts_with('/') || !after.trim_start_matches('.').starts_with(in_path);
            if !begins || !ends {
                continue;
            }
            placed.push_str(&text[copied..at]);
            copied = at + workspace.len();
            match after.strip_prefix('/') {
                Some(below) if below.starts_with(in_path) => copied += 1,
                _ => placed.push_str(&self.target),
            }
        }
        placed.push_str(&text[copied..]);
        placed
    }

    /// `text` with each record it numbers named by its title, or by its kind alone where it has
    /// none, and each path in the workspace written from there.
    pub(super) fn spelled(&self, text: &str) -> String {
        let text = self.placed(text);
        let mut spelled = String::with_capacity(text.len());
        let mut copied = 0;
        let mut numbered = false;
        for Numbered {
            at,
            id,
            named,
            alone,
        } in numbers(&text)
        {
            let title = self.titles.get(&id);
            match (named, title) {
                (Some(Named::Node(kind)), Some((of, title))) if kind == *of => {
                    spelled.push_str(text[copied..at.start].trim_end_matches('#'));
                    let _ = write!(spelled, "\u{201c}{title}\u{201d}");
                    numbered = true;
                }
                (Some(named), _)
                    if self
                        .untitled
                        .iter()
                        .any(|(of, last)| *of == named && id <= *last) =>
                {
                    // Whatever joins it to its kind, or to the number before it, goes with it.
                    let kept = text[copied..at.start]
                        .trim_end_matches(|c: char| c.is_whitespace() || ",/-–#".contains(c));
                    let kept = kept
                        .strip_suffix(" and")
                        .or(kept.strip_suffix(" or"))
                        .unwrap_or(kept);
                    spelled.push_str(kept);
                }
                // A premise a text already names by number, and here only by that.
                (None, Some((NodeKind::Premise, _))) if alone && numbered => {
                    spelled.push_str(text[copied..at.start - 1].trim_end());
                    copied = at.end + 1;
                    continue;
                }
                _ => continue,
            }
            copied = at.end;
        }
        spelled.push_str(&text[copied..]);
        spelled
    }
}

/// Match either Windows separator at the same byte offsets, but copy from the original text.
fn slashed(text: &str, windows: bool) -> Cow<'_, str> {
    if windows && text.contains('\\') {
        Cow::Owned(text.replace('\\', "/"))
    } else {
        Cow::Borrowed(text)
    }
}

/// Whether `c` is part of a path rather than of what stands around it.
fn in_path(c: char) -> bool {
    c.is_alphanumeric() || "/_-.~+".contains(c)
}

struct Numbered {
    at: Range<usize>,
    id: i64,
    /// What the words before it say it numbers.
    named: Option<Named>,
    /// Parentheses hold it and nothing else.
    alone: bool,
}

/// The numbers of `text` outside its code but those numbering a list's items. A word for a kind of
/// record holds for each number listed after it, whatever parentheses stand between them: both of
/// `premises 4 (open) and 7`.
fn numbers(text: &str) -> Vec<Numbered> {
    if !text.bytes().any(|byte| byte.is_ascii_digit()) {
        return Vec::new();
    }
    let (mut code, mut items) = (Vec::new(), Vec::new());
    for (event, range) in skyhook_markdown::events(text) {
        match event {
            Event::Code(_) | Event::Start(Tag::CodeBlock(_)) => code.push(range),
            Event::Start(Tag::Item) => items.push(range.start),
            _ => {}
        }
    }
    let mut found = Vec::new();
    let (mut named, mut around, mut listing) = (None, Vec::new(), false);
    let mut at = 0;
    while let Some(first) = text[at..].chars().next() {
        let rest = &text[at..];
        let length = match first.is_alphanumeric() {
            true => rest
                .find(|c: char| !c.is_alphanumeric() && c != '_')
                .unwrap_or(rest.len()),
            false => first.len_utf8(),
        };
        let (token, range) = (&rest[..length], at..at + length);
        at = range.end;
        let within = code.partition_point(|code| code.start <= range.start);
        let coded = within > 0 && code[within - 1].contains(&range.start);
        if coded || items.binary_search(&range.start).is_ok() {
            named = None;
            continue;
        }
        if let Ok(id) = token.parse::<i64>() {
            let alone = text[..range.start].ends_with('(') && text[range.end..].starts_with(')');
            found.push(Numbered {
                at: range,
                id,
                named,
                alone,
            });
            listing = true;
            continue;
        }
        // Most tokens are in lower case already, and compare as they are.
        let lower = |byte: u8| byte.is_ascii() && !byte.is_ascii_uppercase();
        let lowered = (!token.bytes().all(lower)).then(|| token.to_lowercase());
        match lowered.as_deref().unwrap_or(token) {
            "component" | "components" => named = Some(Named::Node(NodeKind::Component)),
            "path" | "paths" => named = Some(Named::Node(NodeKind::Path)),
            "state" | "states" => named = Some(Named::Node(NodeKind::State)),
            "premise" | "premises" => named = Some(Named::Node(NodeKind::Premise)),
            "flaw" | "flaws" | "defect" | "defects" => named = Some(Named::Node(NodeKind::Flaw)),
            "candidate" | "candidates" | "scenario" | "scenarios" => {
                named = Some(Named::Node(NodeKind::Candidate));
            }
            "finding" | "findings" => named = Some(Named::Node(NodeKind::Finding)),
            "evidence" => named = Some(Named::Evidence),
            "test" | "tests" => named = Some(Named::Test),
            "environment" | "environments" => named = Some(Named::Environment),
            "task" | "tasks" => named = Some(Named::Task),
            " " | "\n" | "#" => continue,
            "and" | "or" | "," | "/" | "-" | "–" if listing => continue,
            "(" => around.push((named, listing)),
            ")" => {
                (named, listing) = around.pop().unwrap_or_default();
                continue;
            }
            _ => named = None,
        }
        listing = false;
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::tests::location;

    #[test]
    fn a_text_reads_without_the_run() {
        let premise = |title: &str| (NodeKind::Premise, title.to_owned());
        let references = References {
            titles: [
                (46, premise("availability matters")),
                (246, premise("the format is built in")),
                (80, (NodeKind::Path, "Attach".to_owned())),
            ]
            .into(),
            untitled: [
                (Named::Evidence, 1800),
                (Named::Test, 3),
                (Named::Environment, 6),
                (Named::Task, 9),
            ],
            workspace: "/home/me/lib".into(),
            target: "lib".to_owned(),
        };
        for (text, spelled) in [
            (
                "Premises 46 (open) and #246, by path 80.",
                "Premises \u{201c}availability matters\u{201d} (open) and \u{201c}the format is \
                 built in\u{201d}, by path \u{201c}Attach\u{201d}.",
            ),
            // A number of something else, and one in code, stay.
            (
                "Path 46 fails (46) with 246 bytes; `premise 46`.",
                "Path 46 fails (46) with 246 bytes; `premise 46`.",
            ),
            (
                "Premise 46 matters, built in (246).",
                "Premise \u{201c}availability matters\u{201d} matters, built in.",
            ),
            (
                "Source evidence 1761-1763, 1770 and 1764 and test 2 agree. Evidence 1739.",
                "Source evidence and test agree. Evidence.",
            ),
            ("Copy /home/me/lib/a.c in /home/me/lib.", "Copy a.c in lib."),
            // A list keeps its numbers, whatever stands before it.
            (
                "## Control test\n\n1. Build it by path 80\n2. Run it",
                "## Control test\n\n1. Build it by path \u{201c}Attach\u{201d}\n2. Run it",
            ),
        ] {
            assert_eq!(references.spelled(text), spelled);
        }
        // The workspace's own path within another is not the workspace.
        let references = References {
            workspace: "/src".into(),
            target: "src".to_owned(),
            ..references
        };
        for (text, spelled) in [
            ("**/src/a.c** and lib/src/a.c", "**a.c** and lib/src/a.c"),
            (
                "http://host/src/a /src2/a /src.old",
                "http://host/src/a /src2/a /src.old",
            ),
            ("cc -I/src/include /src/", "cc -Iinclude src/"),
            (r"Copy \src\ui.txt.", r"Copy \src\ui.txt."),
        ] {
            assert_eq!(references.spelled(text), spelled);
        }
        let mut references = References {
            target: "repo".to_owned(),
            ..references
        };
        for workspace in [r"C:\work\repo", r"C:\work\repo\", "C:/work/repo/"] {
            references.workspace = workspace.into();
            let mut file = location(r"C:\work\repo\ui.txt", 3);
            references.place(&mut file);
            assert_eq!(file, location("ui.txt", 3));
            assert_eq!(
                references.spelled(r"Copy C:/work/repo/ui.txt to C:\work/repo\docs\ui.txt."),
                r"Copy ui.txt to docs\ui.txt."
            );
            assert_eq!(
                references.spelled(r"Open C:\work\repo\ and C:\work\repo.old\ui.txt."),
                r"Open repo\ and C:\work\repo.old\ui.txt."
            );
        }
    }
}
