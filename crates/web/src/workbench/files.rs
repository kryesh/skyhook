//! A workspace's files as its tree shows them: each open directory's entries under it,
//! directories first; and a root's failures in a person's words.
use std::collections::{HashMap, HashSet};

use skyhook_base::failure::{Failure, Fault};
use skyhook_base::files::EntryKind;
use skyhook_base::host::Os;
use skyhook_base::path::TargetPath;
use skyhook_root::{Listing, Node};

/// `path` as its workspace, `root`, names it: under it, without it.
pub fn relative(root: &str, path: &str) -> String {
    (path.strip_prefix(root))
        .filter(|rest| rest.starts_with('/'))
        .map(|rest| rest.trim_start_matches('/').to_owned())
        .unwrap_or_else(|| path.to_owned())
}

/// The path the tree names `path` by, which is absolute or under its workspace, `root`: read
/// from a drive's root where it, or else the workspace, starts at one.
pub fn absolute(root: &str, path: &str) -> String {
    let drive =
        |path: &str| !path.starts_with('/') && TargetPath::new(path).is_absolute(Os::Windows);
    match (drive(path), drive(directory(root).as_str())) {
        (true, _) => crate::markdown::joined("", path),
        (false, true) if !path.starts_with('/') => crate::markdown::joined(root, path),
        _ => format!("/{}", crate::markdown::joined(root, path)),
    }
}

/// The directory the tree names `dir`, as its machine reads it: one named with no separator
/// is a root whose separator the workspace's spelling ended with, the filesystem's root
/// being empty.
pub fn directory(dir: &str) -> TargetPath {
    match dir.contains(['/', '\\']) {
        true => TargetPath::new(dir),
        false => TargetPath::new(format!("{dir}/")),
    }
}

/// Whether the name `name` is hidden: it begins with a dot.
pub fn hidden(name: &str) -> bool {
    name.starts_with('.')
}

/// Why the root refused a listing, a search or a diff, in a person's words.
pub fn refused(refusal: &skyhook_root::Refusal) -> String {
    match refusal {
        skyhook_root::Refusal::Path(failure) => failed(failure),
        skyhook_root::Refusal::Repository(unreadable) => unreadable.reason.clone(),
    }
}

/// Why something failed on the root, in a person's words.
pub fn failed(failure: &Failure) -> String {
    match &failure.fault {
        Fault::Os(error) => {
            let said = error.to_string();
            let mut letters = said.chars();
            let first = letters
                .next()
                .map(|first| first.to_uppercase().collect::<String>());
            format!("{}{}.", first.unwrap_or_default(), letters.as_str())
        }
        Fault::NotText { .. } => "Not text.".to_owned(),
        Fault::Changed => crate::opens::Refused::Changed.said(),
        Fault::NotRegular => "Not a regular file.".to_owned(),
        Fault::NotDirectory => "Not a directory.".to_owned(),
        Fault::UnsupportedEntry => "Neither a file, a directory nor a link.".to_owned(),
        Fault::Loop => "A loop of links.".to_owned(),
        Fault::TooLarge { limit } => format!("Larger than the {limit} bytes it may be."),
        Fault::NotEmpty(_) => "Not empty.".to_owned(),
        _ => "The machine refused it.".to_owned(),
    }
}

/// One row of the tree.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Line {
    pub path: String,
    pub name: String,
    pub depth: u8,
    pub kind: Kind,
    /// Drawn muted: Git ignores what it names, as its listing says, or it is hidden, its
    /// name or a directory's above it in the tree beginning with a dot.
    pub quiet: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    Directory {
        open: bool,
    },
    File,
    /// A link, opened as the directory it leads to where it leads to one, else as the file.
    Link {
        open: bool,
    },
    /// What `HEAD` holds there and the workspace no longer does.
    Deleted {
        directory: bool,
    },
    /// The directory above holds more than its listing names.
    Cut,
    /// Why the directory above could not be listed, in a person's words.
    Refused(String),
}

/// What the tree shows of the listings it holds.
pub struct Shown<'a> {
    /// The directories open beneath their rows.
    pub open: &'a HashSet<String>,
    /// Names that begin with a dot are shown.
    pub hidden: bool,
    /// Whether what `HEAD` holds at a path and the workspace no longer does is shown.
    pub deleted: &'a dyn Fn(&str) -> bool,
    /// Directories outside the workspace, each a row of its own after the workspace's.
    pub tops: &'a [String],
}

/// The rows of the tree under `root`: each directory's listing as `listings` holds it,
/// directories first, those open beneath their rows, as `shown` shows them; then each of
/// the tops listed, by its path.
pub fn lines(
    root: &str,
    listings: &HashMap<String, Result<Listing, String>>,
    shown: &Shown,
) -> Vec<Line> {
    let mut lines = Vec::new();
    walk(root, 0, false, listings, shown, &mut lines);
    for top in (shown.tops.iter()).filter(|top| listings.contains_key(*top)) {
        let open = shown.open.contains(top);
        lines.push(Line {
            path: top.clone(),
            name: top.clone(),
            depth: 0,
            kind: Kind::Directory { open },
            quiet: false,
        });
        if open {
            walk(top, 1, false, listings, shown, &mut lines);
        }
    }
    lines
}

/// The lines of `dir` and of what is open beneath it; `concealed` where `dir` or a directory
/// above it in the tree is hidden.
fn walk(
    dir: &str,
    depth: u8,
    concealed: bool,
    listings: &HashMap<String, Result<Listing, String>>,
    shown: &Shown,
    lines: &mut Vec<Line>,
) {
    let at = |name: &str| format!("{dir}/{name}");
    let listing = match listings.get(dir) {
        None => return,
        Some(Err(said)) => {
            let kind = Kind::Refused(said.clone());
            let path = at("");
            lines.push(Line {
                path,
                name: String::new(),
                depth,
                kind,
                quiet: false,
            });
            return;
        }
        Some(Ok(listing)) => listing,
    };
    let mut nodes: Vec<(String, Kind, bool)> = (listing.nodes.iter())
        .filter_map(|node| {
            let (name, kind, ignored) = match node {
                Node::Held { entry, ignored, .. } => {
                    let open = shown.open.contains(&at(&entry.name));
                    let kind = match entry.kind {
                        EntryKind::Directory => Kind::Directory { open },
                        EntryKind::Symlink => Kind::Link { open },
                        _ => Kind::File,
                    };
                    (entry.name.clone(), kind, *ignored)
                }
                Node::Deleted { name, directory } => {
                    let directory = *directory;
                    ((shown.deleted)(&at(name))).then_some(())?;
                    (name.clone(), Kind::Deleted { directory }, false)
                }
            };
            (shown.hidden || !hidden(&name)).then_some((name, kind, ignored))
        })
        .collect();
    nodes.sort_by(|(a, a_kind, _), (b, b_kind, _)| {
        let folder = |kind: &Kind| !matches!(kind, Kind::Directory { .. });
        (folder(a_kind), a.to_lowercase()).cmp(&(folder(b_kind), b.to_lowercase()))
    });
    for (name, kind, ignored) in nodes {
        let path = at(&name);
        let open = matches!(
            kind,
            Kind::Directory { open: true } | Kind::Link { open: true }
        );
        let concealed = concealed || hidden(&name);
        lines.push(Line {
            path: path.clone(),
            name,
            depth,
            kind,
            quiet: ignored || concealed,
        });
        if open {
            walk(
                &path,
                depth.saturating_add(1),
                concealed,
                listings,
                shown,
                lines,
            );
        }
    }
    if listing.more {
        lines.push(Line {
            path: at("\u{2026}"),
            name: String::new(),
            depth,
            kind: Kind::Cut,
            quiet: false,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use skyhook_base::files::Entry;

    /// The tree lists directories first, whatever their names, an open one's entries and
    /// an open link's beneath it; names that begin with a dot only where asked, and what
    /// `HEAD` holds and the workspace does not only where it is to be shown; a directory
    /// cut short or refused says so beneath it. A hidden name and what is beneath it are
    /// quiet. A directory outside the workspace follows it, by its path, once it is listed.
    /// A path is read from the workspace unless it starts at a root, a drive's among them.
    #[test]
    fn a_tree_lists_open_directories_first() {
        let held = |name: &str, kind| Node::Held {
            entry: Entry {
                name: name.to_owned(),
                kind,
            },
            mark: None,
            ignored: false,
        };
        let listing = |nodes, more| {
            Ok(Listing {
                nodes,
                more,
                changed: None,
            })
        };
        let file = EntryKind::File { bytes: 1 };
        let gone = |name: &str| Node::Deleted {
            name: name.to_owned(),
            directory: false,
        };
        let listings = HashMap::from([
            (
                "/w".to_owned(),
                listing(
                    vec![
                        held("alpha.txt", file.clone()),
                        held("zeta", EntryKind::Directory),
                        held(".git", EntryKind::Directory),
                        held("link", EntryKind::Symlink),
                        gone("old.txt"),
                        gone("kept.txt"),
                    ],
                    false,
                ),
            ),
            (
                "/w/.git".to_owned(),
                listing(vec![held("config", file.clone())], false),
            ),
            (
                "/w/zeta".to_owned(),
                listing(vec![held("a.rs", file.clone())], true),
            ),
            ("/w/link".to_owned(), Err("Permission denied.".to_owned())),
            (
                "/other".to_owned(),
                listing(vec![held("b.txt", file)], false),
            ),
        ]);
        let open = HashSet::from([
            "/w/zeta".to_owned(),
            "/w/link".to_owned(),
            "/w/.git".to_owned(),
            "/other".to_owned(),
        ]);
        let tops = ["/other".to_owned(), "/unlisted".to_owned()];
        let deleted = |path: &str| path == "/w/kept.txt";
        let rows = |hidden| {
            let shown = Shown {
                open: &open,
                hidden,
                deleted: &deleted,
                tops: &tops,
            };
            (lines("/w", &listings, &shown).into_iter())
                .map(|line| (line.path, line.depth, line.kind))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            rows(false),
            [
                ("/w/zeta".to_owned(), 0, Kind::Directory { open: true }),
                ("/w/zeta/a.rs".to_owned(), 1, Kind::File),
                ("/w/zeta/\u{2026}".to_owned(), 1, Kind::Cut),
                ("/w/alpha.txt".to_owned(), 0, Kind::File),
                (
                    "/w/kept.txt".to_owned(),
                    0,
                    Kind::Deleted { directory: false }
                ),
                ("/w/link".to_owned(), 0, Kind::Link { open: true }),
                (
                    "/w/link/".to_owned(),
                    1,
                    Kind::Refused("Permission denied.".to_owned())
                ),
                ("/other".to_owned(), 0, Kind::Directory { open: true }),
                ("/other/b.txt".to_owned(), 1, Kind::File),
            ]
        );
        assert_eq!(rows(true)[0].0, "/w/.git");
        let shown = Shown {
            open: &open,
            hidden: true,
            deleted: &deleted,
            tops: &[],
        };
        let quiet: Vec<_> = (lines("/w", &listings, &shown).into_iter())
            .filter(|line| line.quiet)
            .map(|line| line.path)
            .collect();
        assert_eq!(quiet, ["/w/.git", "/w/.git/config"]);
        assert_eq!(
            (relative("/w", "/w/src/a.rs"), relative("/w", "/web/a")),
            ("src/a.rs".to_owned(), "/web/a".to_owned())
        );
        assert_eq!(
            (absolute("/w", "src/"), absolute("/w", "/web/a")),
            ("/w/src".to_owned(), "/web/a".to_owned())
        );
        assert_eq!(
            (absolute("/w", "./a.md"), absolute("/w", "docs/../a.md")),
            ("/w/a.md".to_owned(), "/w/a.md".to_owned())
        );
        assert_eq!(
            (absolute("", "a.md"), absolute("/w", "D:/notes.md")),
            ("/a.md".to_owned(), "D:/notes.md".to_owned())
        );
        assert_eq!(
            (absolute("C:/w", "src/a.rs"), absolute("C:", "a.rs")),
            ("C:/w/src/a.rs".to_owned(), "C:/a.rs".to_owned())
        );
        assert_eq!(
            (directory(""), directory("C:"), directory("/w")),
            ("/".into(), "C:/".into(), "/w".into())
        );
    }
}
