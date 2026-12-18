use std::collections::BTreeMap;
use std::ops::ControlFlow;

use gix_object::bstr::{BStr, BString, ByteSlice as _};
use serde::{Deserialize, Serialize};
use skyhook_base::{
    failure::{Failure, Fault, Operation as Step, Subject},
    files::{Entry, EntryKind},
    path::TargetPath,
};
use skyhook_worker::{
    local::Local,
    op::{Events, Never, Operation},
    target::list,
};

use crate::{
    Root,
    answer::{Listing, Mark, NODES, Node, Refusal},
    changes,
    git::Repository,
    workspace,
};

/// List one directory, `dir`, each entry marked with how it differs from the `HEAD` of the
/// directory's repository, as [`Listing`] names it, and whether Git ignores it: only those
/// that differ when `changed_only`. `dir` resolves in the workspace when it is not absolute.
#[derive(Debug, Deserialize, Serialize)]
pub struct Tree {
    pub dir: TargetPath,
    pub changed_only: bool,
}

impl Operation for Tree {
    type On = Root;
    type Event = Never;
    type End = Listing;
    type Error = Refusal;

    async fn perform(self, root: &Root, events: Events<Never>) -> Result<Listing, Refusal> {
        let local: &Local = root.as_ref();
        let dir = workspace::existing(local, self.dir)
            .await
            .map_err(Refusal::Path)?;
        if !dir.directory {
            let subject = Subject::path(&dir.path);
            let failure = Failure::at(Step::ReadDirectory, subject, Fault::NotDirectory);
            return Err(Refusal::Path(failure));
        }
        let Ok(entries) = list(local, &dir.path).await;
        let entries = entries.map_err(Refusal::Path)?;
        let (root, changed_only) = (root.clone(), self.changed_only);
        skyhook_base::blocking(move || {
            let (dir, stopped) = (dir.path.native(), || events.is_closed());
            let Some(reading) = Reading::of(&root, dir)? else {
                return Ok(Below::default().listing(entries, changed_only, |_| false));
            };
            let below = reading.below(dir, &stopped)?;
            Ok(below.listing(entries, changed_only, |entry| reading.ignored(dir, entry)))
        })
        .await
    }
}

/// The repository a listed directory is in, as one listing reads it: its index, and the
/// directory as the repository names it.
struct Reading {
    repo: Repository,
    index: gix_index::State,
    scope: BString,
}

impl Reading {
    /// None where the root reads no repository for `dir`, or `dir` is outside that
    /// repository's worktree, so nothing below it differs and nothing in it is ignored.
    fn of(root: &Root, dir: &std::path::Path) -> Result<Option<Self>, Refusal> {
        let Some(repo) = root.repository(dir)? else {
            return Ok(None);
        };
        let Some(scope) = repo.worktree.relative(dir) else {
            return Ok(None);
        };
        let index = repo.index()?;
        Ok(Some(Self { repo, index, scope }))
    }

    /// Whether Git ignores `entry` of the directory `dir`: its ignore rules exclude it, and
    /// the index tracks nothing at or below it.
    fn ignored(&self, dir: &std::path::Path, entry: &Entry) -> bool {
        let directory = matches!(entry.kind, EntryKind::Directory);
        if !(self.repo.ignores()).ignored(&dir.join(&entry.name), directory) {
            return false;
        }
        let mut named = self.scope.clone();
        if !named.is_empty() {
            named.push(b'/');
        }
        named.extend_from_slice(entry.name.as_bytes());
        !match directory {
            true => {
                named.push(b'/');
                (self.index.prefixed_entries(named.as_ref())).is_some_and(|held| !held.is_empty())
            }
            false => self.index.entry_by_path(named.as_ref()).is_some(),
        }
    }

    /// What changed below the directory `dir`.
    fn below(&self, dir: &std::path::Path, stopped: &dyn Fn() -> bool) -> Result<Below, Refusal> {
        let (repo, index, scope) = (&self.repo, &self.index, &self.scope);
        let mut below = Below::default();
        let head = repo.head(scope.as_ref())?;
        let scopes = std::slice::from_ref(scope);
        let mut each = |change: changes::Change| {
            let path: &BStr = change.path.as_ref();
            let rest = match scope.is_empty() {
                true => Some(path),
                false => (path.strip_prefix(scope.as_slice()))
                    .and_then(|rest| rest.strip_prefix(b"/"))
                    .map(<[u8]>::as_bstr),
            };
            if let Some(rest) = rest {
                below.add(rest, change.mark);
            }
            ControlFlow::Continue(())
        };
        // Every change is taken, so the comparison runs to its end.
        let compared = changes::compare(repo, index, &head, scopes, stopped, &mut each);
        let _: ControlFlow<()> = compared.map_err(|changes::Stopped| {
            let subject = Subject::path(dir.to_string_lossy().as_ref());
            let stopped = std::io::Error::from(std::io::ErrorKind::BrokenPipe);
            Refusal::Path(Failure::at(Step::ReadDirectory, subject, stopped))
        })?;
        below.changed = Some(below.changed.unwrap_or(0));
        Ok(below)
    }
}

/// The changes below a directory, by the child of it each is at or below, and how many,
/// once a repository was compared.
#[derive(Default)]
struct Below {
    children: BTreeMap<String, Child>,
    changed: Option<u64>,
}

/// The changes at one child of a directory: at the child itself, and below it.
#[derive(Default)]
struct Child {
    own: Option<Mark>,
    below: Option<Mark>,
}

impl Below {
    /// A change at `path`, below the directory, marked `mark`.
    fn add(&mut self, path: &BStr, mark: Mark) {
        *self.changed.get_or_insert(0) += 1;
        let (child, deeper) = match path.split_once_str("/") {
            Some((child, _)) => (child, true),
            None => (path.as_bytes(), false),
        };
        let child = self
            .children
            .entry(child.to_str_lossy().into_owned())
            .or_default();
        let held = match deeper {
            true => &mut child.below,
            false => &mut child.own,
        };
        *held = Some(match *held {
            Some(was) if was != mark => Mark::Modified,
            _ => mark,
        });
    }

    /// The directory's `entries` marked, each answered marked as `ignored` tells: only those
    /// marked when `changed_only`, and after them what `HEAD` holds there that is gone, up
    /// to [`NODES`].
    fn listing(
        self,
        entries: Vec<Entry>,
        changed_only: bool,
        mut ignored: impl FnMut(&Entry) -> bool,
    ) -> Listing {
        let Self {
            mut children,
            changed,
        } = self;
        let mut nodes = Vec::new();
        let mut more = false;
        // Whether another node is answered: where it is not, the listing says there are more.
        let mut room = |nodes: &Vec<Node>| {
            more |= nodes.len() >= NODES;
            nodes.len() < NODES
        };
        for entry in entries {
            let child = children.remove(&entry.name).unwrap_or_default();
            let directory = matches!(entry.kind, EntryKind::Directory);
            // A directory's own change is a file it replaced, or a repository nested there.
            let replaced = directory && child.own == Some(Mark::Deleted);
            let mark = child.own.filter(|_| !replaced).or(child.below);
            let name = entry.name.clone();
            if (!changed_only || mark.is_some()) && room(&nodes) {
                let ignored = ignored(&entry);
                nodes.push(Node::Held {
                    entry,
                    mark,
                    ignored,
                });
            }
            if replaced && room(&nodes) {
                let directory = false;
                nodes.push(Node::Deleted { name, directory });
            }
        }
        // A child marked otherwise and not listed was made after the directory was listed.
        for (name, child) in children {
            if child.own == Some(Mark::Deleted) && room(&nodes) {
                let (name, directory) = (name.clone(), false);
                nodes.push(Node::Deleted { name, directory });
            }
            if child.below == Some(Mark::Deleted) && room(&nodes) {
                nodes.push(Node::Deleted {
                    name,
                    directory: true,
                });
            }
        }
        Listing {
            nodes,
            more,
            changed,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{bounded, index, repository, root};

    /// A directory outside the workspace is listed as one inside it is, whether spelled
    /// absolute or reached through a link from the workspace.
    #[tokio::test]
    async fn a_directory_outside_the_workspace_is_listed() {
        let (root, directory) = root();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("there"), "").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(outside.path(), directory.path().join("link")).unwrap();
        let mut asked = vec![outside.path().to_string_lossy().into_owned()];
        if cfg!(unix) {
            asked.push("link".to_owned());
        }
        for dir in asked {
            let tree = Tree {
                dir: TargetPath::new(&dir),
                changed_only: false,
            };
            let Ok(listing) = bounded(root.run(tree).end()).await;
            let names: Vec<_> = (listing.unwrap().nodes.into_iter())
                .map(|node| match node {
                    Node::Held { entry, .. } => entry.name,
                    Node::Deleted { name, .. } => name,
                })
                .collect();
            assert_eq!(names, ["there"], "{dir}");
        }
    }

    /// A listing marks what Git ignores: a file and a directory its rules name, and what
    /// lies in an ignored directory, but nothing the index tracks; outside a repository it
    /// marks nothing.
    #[tokio::test]
    async fn a_listing_marks_what_git_ignores() {
        let (root, directory) = root();
        let top = directory.path();
        std::fs::write(top.join(".gitignore"), "*.log\nbuild/\nvendor/\n").unwrap();
        for name in ["a.log", "kept", "build/out", "vendor/tracked", "vendor/new"] {
            let path = top.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "").unwrap();
        }
        let ignored = async |dir: &str| {
            let tree = Tree {
                dir: TargetPath::new(dir),
                changed_only: false,
            };
            let Ok(listing) = bounded(root.run(tree).end()).await;
            let mut ignored: Vec<_> = (listing.unwrap().nodes.into_iter())
                .filter_map(|node| match node {
                    Node::Held {
                        entry,
                        ignored: true,
                        ..
                    } => Some(entry.name),
                    _ => None,
                })
                .collect();
            ignored.sort();
            ignored
        };
        assert_eq!(ignored(".").await, Vec::<String>::new());
        repository(top);
        std::fs::write(
            top.join(".git/index"),
            index(["vendor/tracked".to_owned()], &[]),
        )
        .unwrap();
        assert_eq!(ignored(".").await, ["a.log", "build"]);
        assert_eq!(ignored("build").await, ["out"]);
        assert_eq!(ignored("vendor").await, ["new"]);
    }

    /// What lies in a repository nested in the workspace is marked by that repository, its
    /// index and its ignore rules, and what lies outside it by the workspace's, which marks
    /// the nested directory itself untracked; below a `.git` that is no repository's, the
    /// workspace's marks it too.
    #[tokio::test]
    async fn a_nested_repository_marks_what_lies_in_it() {
        let (root, directory) = root();
        let top = directory.path();
        repository(top);
        repository(&top.join("inner"));
        std::fs::write(top.join(".gitignore"), "*.log\n").unwrap();
        std::fs::create_dir_all(top.join("broken/sub")).unwrap();
        std::fs::write(top.join("broken/.git"), "no gitdir here\n").unwrap();
        let files = ["kept", "a.log", "inner/new", "inner/a.log", "inner/staged"];
        for name in files
            .into_iter()
            .chain(["broken/a.log", "broken/sub/deeper"])
        {
            std::fs::write(top.join(name), "").unwrap();
        }
        let staged = index(["staged".to_owned()], &[]);
        std::fs::write(top.join("inner/.git/index"), staged).unwrap();
        let marked = async |dir: &str| {
            let tree = Tree {
                dir: TargetPath::new(dir),
                changed_only: false,
            };
            let Ok(listing) = bounded(root.run(tree).end()).await;
            let listing = listing.unwrap();
            let mut marked: Vec<_> = (listing.nodes.into_iter())
                .filter_map(|node| match node {
                    Node::Held {
                        entry,
                        mark,
                        ignored,
                    } => Some((entry.name, mark, ignored)),
                    Node::Deleted { .. } => None,
                })
                .filter(|(name, ..)| name != ".git")
                .collect();
            marked.sort_by(|a, b| a.0.cmp(&b.0));
            (marked, listing.changed)
        };
        let entry = |name: &str, mark, ignored| (name.to_owned(), mark, ignored);
        let untracked = Some(Mark::Untracked);
        let outer = vec![
            entry(".gitignore", untracked, false),
            entry("a.log", None, true),
            entry("broken", untracked, false),
            entry("inner", untracked, false),
            entry("kept", untracked, false),
        ];
        assert_eq!(marked(".").await, (outer, Some(4)));
        let broken = vec![entry("a.log", None, true), entry("sub", None, false)];
        assert_eq!(marked("broken").await, (broken, Some(0)));
        let below = vec![entry("deeper", untracked, false)];
        assert_eq!(marked("broken/sub").await, (below, Some(1)));
        let inner = vec![
            entry("a.log", untracked, false),
            entry("new", untracked, false),
            entry("staged", Some(Mark::Added), false),
        ];
        assert_eq!(marked("inner").await, (inner, Some(3)));
    }

    /// A listing marks each entry by the changes at or below it, and lists what is gone:
    /// a deleted file or directory, and a file a directory replaced beside that
    /// directory. Only marked nodes are listed when only changes are asked, and no more
    /// than [`NODES`].
    #[test]
    fn a_listing_marks_its_entries_and_lists_what_is_gone() {
        let entry = |name: &str, kind| Entry {
            name: name.to_owned(),
            kind,
        };
        let file = EntryKind::File { bytes: 1 };
        let entries = || {
            vec![
                entry("same", file.clone()),
                entry("edited", file.clone()),
                entry("swapped", EntryKind::Directory),
                entry("mixed", EntryKind::Directory),
            ]
        };
        let below = || {
            let mut below = Below::default();
            for (path, mark) in [
                ("edited", Mark::Modified),
                ("swapped", Mark::Deleted),
                ("swapped/inner", Mark::Untracked),
                ("mixed/a", Mark::Added),
                ("mixed/b", Mark::Untracked),
                ("gone", Mark::Deleted),
                ("emptied/a", Mark::Deleted),
            ] {
                below.add(path.into(), mark);
            }
            below
        };
        let held = |name: &str, kind, mark| Node::Held {
            entry: entry(name, kind),
            mark,
            ignored: false,
        };
        let deleted = |name: &str, directory| Node::Deleted {
            name: name.to_owned(),
            directory,
        };
        let changed = [
            held("edited", file.clone(), Some(Mark::Modified)),
            held("swapped", EntryKind::Directory, Some(Mark::Untracked)),
            deleted("swapped", false),
            held("mixed", EntryKind::Directory, Some(Mark::Modified)),
            deleted("emptied", true),
            deleted("gone", false),
        ];
        let listing = below().listing(entries(), true, |_| false);
        assert_eq!(
            (listing.nodes, listing.more, listing.changed),
            (changed.into(), false, Some(7))
        );
        let all = below().listing(entries(), false, |_| false);
        assert_eq!(all.nodes[0], held("same", file.clone(), None));
        let many = (0..=NODES)
            .map(|at| entry(&at.to_string(), file.clone()))
            .collect();
        let capped = Below::default().listing(many, false, |_| false);
        assert_eq!(
            (capped.nodes.len(), capped.more, capped.changed),
            (NODES, true, None)
        );
    }
}
