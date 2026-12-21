//! A workspace's files as its tree shows them: each open directory's entries under it,
//! directories first; and a root's failures in a person's words.
use std::collections::{HashMap, HashSet};

use skyhook_base::failure::{Failure, Fault};
use skyhook_base::files::EntryKind;
use skyhook_base::host::Os;
use skyhook_base::path::TargetPath;
use skyhook_display::session::FileChange;
use skyhook_root::{Listing, Mark, Node};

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

/// Whether `path` is `entry` or lies beneath it. A sibling sharing only the prefix
/// stays put when the entry is moved or removed.
pub fn holds(entry: &str, path: &str) -> bool {
    path.strip_prefix(entry)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// The new spelling of `path` after renaming `from` to `to`.
pub fn moved(path: &str, from: &str, to: &str) -> String {
    if holds(from, path) {
        format!("{to}{}", &path[from.len()..])
    } else {
        path.to_owned()
    }
}

/// A file and every directory on the way to it, even if none has been opened yet.
pub fn ancestors(path: &str) -> impl Iterator<Item = &str> {
    std::iter::once(path).chain(path.rmatch_indices('/').map(|(end, _)| &path[..end]))
}

/// As in a listing, a directory takes the common mark of its children or M for a mix.
/// Keep this current from the live differences, not the last read of an open directory.
pub fn directory_marks<'a>(
    files: impl IntoIterator<Item = (&'a str, Mark)>,
) -> HashMap<String, Mark> {
    let mut marks = HashMap::new();
    for (path, mark) in files {
        for dir in ancestors(path).skip(1) {
            marks
                .entry(dir.to_owned())
                .and_modify(|held: &mut Mark| *held = held.combine(mark))
                .or_insert(mark);
        }
    }
    marks
}

/// A whole directory can be journaled as one path, on either side of a rename.
pub fn affected(changes: &[FileChange], path: &str) -> bool {
    changes
        .iter()
        .any(|change| holds(change.path.as_str(), path))
}

/// Refresh any listings within a changed subtree and the nearest listed parent
/// that can show the change, once each even when both names have the same parent.
pub fn changed_listings(
    listings: &HashMap<String, Result<Listing, String>>,
    changes: &[FileChange],
) -> HashSet<String> {
    let parents = changes.iter().filter_map(|change| {
        listed_parents(listings, change.path.as_str())
            .next()
            .map(|(dir, _)| dir.to_owned())
    });
    let within = listings.keys().filter(|dir| affected(changes, dir));
    parents.chain(within.cloned()).collect()
}

fn listed_parents<'a>(
    listings: &HashMap<String, Result<Listing, String>>,
    path: &'a str,
) -> impl Iterator<Item = (&'a str, &'a str)> {
    ancestors(path)
        .filter_map(|path| path.rsplit_once('/'))
        .filter(move |(dir, _)| listings.contains_key(*dir))
}

/// A listing can see changes the workspace diff cannot, e.g. in a nested repository
/// or beyond the diff's limit. Once a path comes or goes in the live diff, its old
/// listing mark must not reappear when the live mark clears. Invalidate just that
/// branch and re-list its nearest held parent, once per directory in the update.
pub fn relist(
    listings: &mut HashMap<String, Result<Listing, String>>,
    paths: &[String],
) -> HashSet<String> {
    let mut dirs = HashSet::new();
    let mut stale = HashMap::<&str, HashSet<&str>>::new();
    for path in paths {
        for (i, (dir, name)) in listed_parents(listings, path).enumerate() {
            if i == 0 {
                dirs.insert(dir.to_owned());
            }
            stale.entry(dir).or_default().insert(name);
        }
    }
    for (dir, names) in stale {
        if let Some(Ok(listing)) = listings.get_mut(dir) {
            for node in &mut listing.nodes {
                if let Node::Held { entry, mark, .. } = node
                    && names.contains(entry.name.as_str())
                {
                    *mark = None;
                }
            }
        }
    }
    dirs
}

/// One row of the tree.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Line {
    pub path: String,
    pub name: String,
    pub depth: u8,
    pub kind: Kind,
    pub mark: Option<Mark>,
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
            mark: None,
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
                mark: None,
                quiet: false,
            });
            return;
        }
        Some(Ok(listing)) => listing,
    };
    let mut nodes: Vec<_> = (listing.nodes.iter())
        .filter_map(|node| {
            let (name, kind, ignored, mark) = match node {
                Node::Held {
                    entry,
                    ignored,
                    mark,
                } => {
                    let open = shown.open.contains(&at(&entry.name));
                    let kind = match entry.kind {
                        EntryKind::Directory => Kind::Directory { open },
                        EntryKind::Symlink => Kind::Link { open },
                        _ => Kind::File,
                    };
                    (entry.name.clone(), kind, *ignored, *mark)
                }
                Node::Deleted { name, directory } => (
                    name.clone(),
                    Kind::Deleted {
                        directory: *directory,
                    },
                    false,
                    Some(Mark::Deleted),
                ),
            };
            (shown.hidden || !hidden(&name)).then_some((name, kind, ignored, mark))
        })
        .collect();
    nodes.sort_by(|(a, a_kind, ..), (b, b_kind, ..)| {
        let folder = |kind: &Kind| !matches!(kind, Kind::Directory { .. });
        (folder(a_kind), a.to_lowercase()).cmp(&(folder(b_kind), b.to_lowercase()))
    });
    for (name, kind, ignored, mark) in nodes {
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
            mark,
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
            mark: None,
            quiet: false,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use skyhook_base::files::Entry;

    #[test]
    fn directory_changes_reach_collapsed_parents() {
        let marks = directory_marks([
            ("/w/src/new/a", Mark::Untracked),
            ("/w/src/new/b", Mark::Untracked),
            ("/w/src/old", Mark::Deleted),
            ("/w/src2/file", Mark::Added),
        ]);
        assert_eq!(marks["/w/src/new"], Mark::Untracked);
        assert_eq!(marks["/w/src"], Mark::Modified);
        assert_eq!(marks["/w"], Mark::Modified);
        assert_eq!(marks["/w/src2"], Mark::Added);
    }

    #[test]
    fn another_viewers_folder_rename_refreshes_the_tree_without_moving_drafts() {
        use crate::opens::{Opens, Read, SaveMode};
        use skyhook_display::session::ChangeKind::{Removed, Written};

        let listings = ["/w", "/w/docs", "/w/docs/sub", "/w/docs-old", "/w/to"]
            .map(|dir| (dir.to_owned(), Err("unreadable".to_owned())))
            .into();
        let change = |path: &str, kind| FileChange {
            path: path.into(),
            kind,
        };
        let changes = [change("/w/docs", Removed), change("/w/to/notes", Written)];
        assert_eq!(
            changed_listings(&listings, &changes),
            HashSet::from(["/w", "/w/docs", "/w/docs/sub", "/w/to"].map(str::to_owned))
        );
        let created = [
            change("/w/to/new/file", Written),
            change("/w/to/empty", Written),
        ];
        assert_eq!(
            changed_listings(&listings, &created),
            HashSet::from(["/w/to".to_owned()])
        );

        let mut opens = Opens::<_, [u8; 32]>::default();
        let draft = "/w/docs/sub/edit";
        for path in [draft, "/w/docs/a", "/w/docs-old/a", "/w/to/notes/a"] {
            let read = opens.tab(path).unwrap();
            opens.read(read, Read::Text(String::new(), Some([1; 32])));
        }
        opens.typed(&draft, "mine".to_owned());
        let reads = opens.changed_where(|path| affected(&changes, path));
        assert!(
            reads
                .iter()
                .map(|(path, _)| *path)
                .eq(["/w/docs/a", "/w/to/notes/a"])
        );
        assert_eq!(opens.get(&draft).unwrap().text(), "mine");
        assert!(
            opens.typed(&draft, String::new()).is_some(),
            "undo releases the pending read"
        );
        opens.typed(&draft, "mine".to_owned());
        let sent = opens.save(&draft, false).unwrap();
        assert_eq!(sent.text, "mine");
        assert_eq!(sent.mode, SaveMode::Update([1; 32]));
    }

    #[test]
    fn renaming_a_folder_moves_open_and_closed_drafts_only_inside_it() {
        let mut opens = crate::opens::Opens::<String, [u8; 32]>::default();
        for path in ["/w/docs-old/a", "/w/docs/b", "/w/docs/c/d"] {
            let read = opens.tab(path.to_owned()).unwrap();
            opens.read(read, crate::opens::Read::Text(String::new(), Some([0; 32])));
            opens.typed(&path.to_owned(), path.to_owned());
        }
        opens.close(&"/w/docs/b".to_owned());
        opens.rename(|path| moved(path, "/w/docs", "/w/notes"));
        assert_eq!(opens.tabs(), ["/w/docs-old/a", "/w/notes/c/d"]);
        assert_eq!(opens.shown().unwrap().key, "/w/notes/c/d");
        assert_eq!(opens.shown().unwrap().text(), "/w/docs/c/d");
        assert_eq!(
            opens.get(&"/w/notes/b".to_owned()).unwrap().text(),
            "/w/docs/b"
        );
        opens.forget(|path| holds("/w/notes", path));
        assert_eq!(opens.shown().unwrap().key, "/w/docs-old/a");
    }

    /// The tree lists directories first, whatever their names, an open one's entries and
    /// an open link's beneath it; deleted files alongside existing ones; names that begin
    /// with a dot only where asked. A directory cut short or refused says so beneath it.
    /// A hidden name and what is beneath it are quiet. A directory outside the workspace
    /// follows it, by its path, once it is listed.
    /// A path is read from the workspace unless it starts at a root, a drive's among them.
    #[test]
    fn a_tree_lists_open_directories_first() {
        let held = |name: &str, kind| Node::Held {
            entry: Entry {
                name: name.to_owned(),
                kind,
            },
            mark: match name {
                "zeta" | "a.rs" => Some(Mark::Modified),
                "alpha.txt" => Some(Mark::Untracked),
                _ => None,
            },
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
        let mut listings = HashMap::from([
            (
                "/w".to_owned(),
                listing(
                    vec![
                        held("alpha.txt", file.clone()),
                        held("zeta", EntryKind::Directory),
                        held(".git", EntryKind::Directory),
                        held("link", EntryKind::Symlink),
                        Node::Deleted {
                            name: "old.txt".to_owned(),
                            directory: false,
                        },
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
        let rows = |hidden| {
            let shown = Shown {
                open: &open,
                hidden,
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
                ("/w/link".to_owned(), 0, Kind::Link { open: true }),
                (
                    "/w/link/".to_owned(),
                    1,
                    Kind::Refused("Permission denied.".to_owned())
                ),
                (
                    "/w/old.txt".to_owned(),
                    0,
                    Kind::Deleted { directory: false }
                ),
                ("/other".to_owned(), 0, Kind::Directory { open: true }),
                ("/other/b.txt".to_owned(), 1, Kind::File),
            ]
        );
        assert_eq!(rows(true)[0].0, "/w/.git");
        let shown = Shown {
            open: &open,
            hidden: true,
            tops: &[],
        };
        let quiet: Vec<_> = (lines("/w", &listings, &shown).into_iter())
            .filter(|line| line.quiet)
            .map(|line| line.path)
            .collect();
        assert_eq!(quiet, ["/w/.git", "/w/.git/config"]);
        // A live change disappearing must clear the older listing marks at every
        // level, but leave marks on paths known only to the listing.
        let marked = |listings: &_| {
            lines("/w", listings, &shown)
                .into_iter()
                .filter_map(|line| Some((line.name, line.mark?)))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            marked(&listings),
            [
                ("zeta".to_owned(), Mark::Modified),
                ("a.rs".to_owned(), Mark::Modified),
                ("alpha.txt".to_owned(), Mark::Untracked),
                ("old.txt".to_owned(), Mark::Deleted),
            ]
        );
        let dirs = relist(&mut listings, &["/w/zeta/a.rs".to_owned()]);
        assert_eq!(dirs, HashSet::from(["/w/zeta".to_owned()]));
        assert_eq!(
            marked(&listings),
            [
                ("alpha.txt".to_owned(), Mark::Untracked),
                ("old.txt".to_owned(), Mark::Deleted),
            ]
        );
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
