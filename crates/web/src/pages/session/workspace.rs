//! The session's workspace as its views hold it for the visit: how it differs from `HEAD`
//! under the base its reader chose, followed by subscription from the first time the
//! session's views are shown; what the tree has opened and read; and the files its reader
//! opened in the editor.
//! Its reads and saves run under the visit, not under a view, so leaving a view while one
//! is under way loses nothing. What is read of the root is read again each time the root can
//! be read again, and what was shown stands while it cannot.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::num::NonZeroU32;

use leptos::prelude::*;
use skyhook_base::bounded::Bounded;
use skyhook_base::failure::{Failure, Fault};
use skyhook_base::files::{Expected, ReadFrom};
use skyhook_base::hex::Sha256;
use skyhook_base::path::TargetPath;
use skyhook_display::remote::Viewer;
use skyhook_display::session::SessionEvent;
use skyhook_display::{
    Base, Diff, Differences, FileRead, FilesPush, Find, READ_BYTES, ReadFile, Refusal, Rest, Save,
    SavePiece, Saved, Tree,
};
use skyhook_root::{FileDiff, Listing, MAX_LINES};

use super::Live;
use crate::opens::{Read, Reading, Refused, Sent};
use crate::page::Tasks;
use crate::workbench::files::{directory, failed, refused, relative};

/// Read the file at `path` on the session's root from `from` on, a page at a time, each
/// page given to `each`, which answers where the next begins: until it answers none, or a
/// page cannot be read, which answers why in the server's words.
pub async fn read_pages(
    viewer: &Viewer,
    path: &str,
    mut from: ReadFrom,
    mut each: impl FnMut(FileRead) -> Option<ReadFrom>,
) -> Result<(), String> {
    loop {
        let asked = ReadFile {
            path: TargetPath::new(path),
            from,
            limit: Bounded::new::<{ READ_BYTES }>(),
        };
        let read = match viewer.call(asked).await {
            Ok(Ok(read)) => read,
            Ok(Err(failure)) => return Err(failed(&failure)),
            Err(refusal) => return Err(refusal.to_string()),
        };
        match each(read) {
            Some(next) => from = next,
            None => return Ok(()),
        }
    }
}

/// The files open in the editor, by their paths, each saved expecting the digest of what
/// was read.
pub type Opens = crate::opens::Opens<String, [u8; 32]>;

/// What a search found: the paths, and whether more matched than are listed.
#[derive(Clone, Debug, PartialEq)]
pub struct Found {
    pub paths: Vec<String>,
    pub more: bool,
}

#[derive(Clone, Copy)]
pub struct Workspace {
    live: Live,
    tasks: Tasks,
    pub base: RwSignal<Base>,
    /// The lines of hunks each file's diff was asked to show beyond what the diff shows of
    /// it at first.
    pub extra: RwSignal<BTreeMap<TargetPath, Bounded<0, MAX_LINES>>>,
    /// How the workspace differs as of the last answer.
    pub differences: RwSignal<Option<Differences>, LocalStorage>,
    /// Why what is held is not followed now, in the server's words: the root could not be
    /// read for the latest change, or the differences could not be asked for again.
    pub unanswered: RwSignal<Option<String>>,
    /// The tree's open directories.
    pub open: RwSignal<HashSet<String>>,
    /// The directories outside the workspace a link in a text named, each of which the tree
    /// shows after the workspace's own rows.
    pub tops: RwSignal<Vec<String>>,
    /// Each directory's listing as it was last read, or why it could not be.
    pub listings: RwSignal<HashMap<String, Result<Listing, String>>, LocalStorage>,
    /// The tree shows only what differs.
    pub changed: RwSignal<bool>,
    /// The tree and find show names that begin with a dot.
    pub hidden: RwSignal<bool>,
    pub find: RwSignal<String>,
    /// What the name typed found, as its search answered.
    pub found: RwSignal<Option<Found>>,
    pub opens: RwSignal<Opens, LocalStorage>,
    /// When each file was last saved here (epoch milliseconds).
    pub saved: RwSignal<HashMap<String, i64>>,
    /// The diffs show each file's lines side by side.
    pub sides: RwSignal<bool>,
    /// The file whose diff is to be brought into view, once it is drawn.
    pub reveal: RwSignal<Option<String>>,
    /// The file a link named a line of, and the line, which the editor goes to as it shows
    /// that file.
    pub at: RwSignal<Option<(String, NonZeroU32)>>,
}

/// What asked for a directory's listing, which decides where a refusal of it shows.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Asked {
    /// A row of the tree: a refusal shows beneath it.
    Row,
    /// A path pressed in a text, which no row of the tree need name: a refusal shows in the
    /// path's tab in the editor, as a file's failed read does.
    Text,
}

impl Workspace {
    /// The workspace of a visit: made where the visit's state is, so what it asks of the
    /// root runs as long as the visit does.
    pub fn new(live: Live, opens: RwSignal<Opens, LocalStorage>) -> Self {
        on_cleanup(move || {
            opens.try_update_untracked(Opens::retain_drafts);
        });
        Self {
            live,
            tasks: Tasks::here(),
            base: RwSignal::new(Base::Session),
            extra: RwSignal::new(BTreeMap::new()),
            differences: RwSignal::new_local(None),
            unanswered: RwSignal::new(None),
            open: RwSignal::new(HashSet::new()),
            tops: RwSignal::new(Vec::new()),
            listings: RwSignal::new_local(HashMap::new()),
            changed: RwSignal::new(false),
            hidden: RwSignal::new(false),
            find: RwSignal::new(String::new()),
            found: RwSignal::new(None),
            opens,
            saved: RwSignal::new(HashMap::new()),
            sides: RwSignal::new(false),
            reveal: RwSignal::new(None),
            at: RwSignal::new(None),
        }
    }

    /// What `read` reads of the files that differ, none where the workspace is in no
    /// repository or could not be read.
    pub fn diffed<T>(&self, read: impl FnOnce(&[FileDiff]) -> T) -> Option<T> {
        self.differences
            .with(|held| held.as_ref()?.files().map(read))
    }

    pub fn file<T>(&self, path: &str, read: impl FnOnce(&FileDiff) -> T) -> Option<T> {
        self.differences
            .with(|held| held.as_ref()?.file(path).map(read))
    }

    pub fn differs(&self, path: &str) -> bool {
        self.file(path, |_| ()).is_some()
    }

    /// Whether the root can be read now: what cannot work while it cannot is not offered.
    pub fn readable(&self) -> bool {
        self.live.readable.get().is_some()
    }

    /// Follow how the workspace differs, under its reader's base, for the life of the
    /// calling owner: followed again each time the root can be read again, what was held
    /// standing meanwhile; each open file followed as its difference moves, and each
    /// directory shown listed again.
    pub fn follow(self) {
        let live = self.live;
        let tasks = Tasks::here();
        let refreshed = StoredValue::new(None::<u64>);
        Effect::new(move |_| {
            tasks.end();
            let (Some(count), Some(viewer)) = (live.readable.get(), live.viewer()) else {
                return;
            };
            let diff = Diff {
                base: self.base.get(),
                extra: self.extra.get(),
            };
            tasks.spawn(async move {
                // Subscribe before refreshing: a change during a listing then comes as
                // a push. A superseded subscription hasn't refreshed this generation.
                let subscribed = viewer.subscribe_files(diff).await;
                let again = refreshed.get_value() != Some(count);
                refreshed.set_value(Some(count));
                if again {
                    self.again_all();
                }
                let (first, mut subscription) = match subscribed {
                    Ok(followed) => followed,
                    Err(refusal) => return self.take(FilesPush::Unanswered(refusal)),
                };
                if again || self.differences.with_untracked(Option::is_none) {
                    self.unanswered.try_set(None);
                    self.differences.try_set(Some(Differences::of(first)));
                } else {
                    self.take(FilesPush::Afresh(first));
                }
                while let Ok(push) = subscription.recv().await {
                    self.take(push);
                }
            });
        });
        live.on_record(move |record| {
            if let SessionEvent::FilesChanged { changes, .. } = &record.event {
                let paths: HashSet<_> = changes.iter().map(|change| change.path.as_str()).collect();
                self.refresh(|path| paths.contains(path));
            }
        });
    }

    /// Read a changed open file again, and the nearest listed ancestor of a file that
    /// came or went. A directory is listed only once for the whole push.
    fn take(self, push: FilesPush) {
        if let FilesPush::Unanswered(refusal) = push {
            self.unanswered.try_set(Some(refusal.to_string()));
            return;
        }
        self.unanswered.try_set(None);
        let listings = self.listings.read_untracked();
        let mut dirs = HashSet::new();
        let mut changed = HashSet::new();
        self.differences.update(|held| {
            let Some(held) = held else { return };
            held.pushed(push, |path, came_or_went| {
                let path = path.as_str();
                changed.insert(path.to_owned());
                if came_or_went {
                    let mut parents = path.rmatch_indices('/').map(|(at, _)| &path[..at]);
                    if let Some(dir) = parents.find(|dir| listings.contains_key(*dir)) {
                        dirs.insert(dir.to_owned());
                    }
                }
            });
        });
        self.refresh(|path| changed.contains(path));
        for dir in dirs {
            self.list(dir, Asked::Row);
        }
    }

    /// Read changed files again once nothing typed in them or a save would be read over.
    fn refresh(self, changed: impl Fn(&str) -> bool) {
        let again = self
            .opens
            .try_update_untracked(|opens| opens.changed_where(|path| changed(path)));
        for (path, reading) in again.unwrap_or_default() {
            self.read_from(path, reading, ReadFrom::Start);
        }
    }

    /// Every open file and every directory shown read again, as the root can be read again.
    fn again_all(self) {
        self.refresh(|_| true);
        let dirs: Vec<String> = self
            .listings
            .with_untracked(|held| held.keys().cloned().collect());
        dirs.into_iter().for_each(|dir| self.list(dir, Asked::Row));
    }

    /// List the directory `dir`, as the tree shows it, in place of what was held of it once
    /// it answers; refused, as what `asked` says.
    pub fn list(self, dir: String, asked: Asked) {
        let Some(viewer) = self.live.viewer() else {
            return;
        };
        let changed_only = self.changed.get_untracked();
        self.tasks.spawn(async move {
            let tree = Tree {
                dir: directory(&dir),
                changed_only,
            };
            let listed = match viewer.call(tree).await {
                Ok(Ok(listing)) => Ok(listing),
                Ok(Err(skyhook_root::Refusal::Path(failure)))
                    if failure.fault == Fault::NotDirectory || asked == Asked::Text =>
                {
                    self.open.try_update(|open| {
                        open.remove(&dir);
                    });
                    let reading = self.opens.try_update(|opens| opens.tab(dir.clone()));
                    let Some(Some(reading)) = reading else {
                        return;
                    };
                    match failure.fault {
                        // A link to a file, opened as a directory, is opened as the file it
                        // leads to.
                        Fault::NotDirectory => self.read_from(dir, reading, ReadFrom::Start),
                        _ => {
                            let failed = Read::Failed(failed(&failure));
                            self.opens.try_update(|opens| opens.read(reading, failed));
                        }
                    }
                    return;
                }
                Ok(Err(refusal)) => Err(refused(&refusal)),
                Err(refusal) => Err(refusal.to_string()),
            };
            self.listings
                .try_update(|listings| drop(listings.insert(dir, listed)));
        });
    }

    /// Search below `root` for files whose names hold what was typed, as it now is.
    pub fn search(self, root: String) {
        let query = self.find.get_untracked();
        self.found.set(None);
        let (false, Some(viewer)) = (query.trim().is_empty(), self.live.viewer()) else {
            return;
        };
        self.tasks.spawn(async move {
            let asked = Find {
                dir: directory(&root),
                pattern: format!("*{}*", query.trim()),
            };
            if let Ok(Ok(hits)) = viewer.call(asked).await
                && self.find.get_untracked() == query
            {
                let mut paths = hits.paths;
                paths.sort();
                self.found.set(Some(Found {
                    paths,
                    more: hits.more,
                }));
            }
        });
    }

    /// Show the file at `path` in the editor, as a tab, reading it where it is not open
    /// already, its directories in the workspace `root` opened in the tree.
    pub fn open_file(self, root: Option<&str>, path: String) {
        self.open_above(root, &path);
        let reading = self.opens.try_update(|opens| opens.tab(path.clone()));
        if let Some(Some(reading)) = reading {
            self.read_from(path, reading, ReadFrom::Start);
        }
    }

    /// Show `path`, a file's or a directory's, as the tree opens a link's row: listed as a
    /// directory and opened beneath its row, or, where the machine answers it is none, in
    /// the editor as the file, at `line` where one is named; its directories opened in the
    /// tree; a directory outside the workspace `root` shown in the tree after its own rows.
    pub fn open_path(self, root: Option<&str>, path: String, line: Option<NonZeroU32>) {
        self.at.set(line.map(|line| (path.clone(), line)));
        let outside = root.is_some_and(|root| path != root && relative(root, &path) == path);
        if outside && self.tops.with_untracked(|tops| !tops.contains(&path)) {
            self.tops.update(|tops| tops.push(path.clone()));
        }
        self.open_above(root, &path);
        self.expand(vec![path], Asked::Text);
    }

    /// Open the directories of the workspace `root` on the way to `path` in the tree.
    fn open_above(self, root: Option<&str>, path: &str) {
        let Some(root) = root else {
            return;
        };
        let mut dir = path;
        let mut opened = Vec::new();
        while let Some((parent, _)) = dir.rsplit_once('/') {
            if !(parent.strip_prefix(root)).is_some_and(|rest| rest.starts_with('/')) {
                break;
            }
            opened.push(parent.to_owned());
            dir = parent;
        }
        self.expand(opened, Asked::Row);
    }

    /// Open the directories `dirs` beneath their rows in the tree, listing those not held,
    /// as `asked` asks.
    pub fn expand(self, dirs: Vec<String>, asked: Asked) {
        let unlisted: Vec<String> = self.listings.with_untracked(|held| {
            (dirs.iter())
                .filter(|dir| !held.contains_key(*dir))
                .cloned()
                .collect()
        });
        self.open.update(|open| open.extend(dirs));
        unlisted.into_iter().for_each(|dir| self.list(dir, asked));
    }

    /// Read the page of the file at `path` from `from` on, for the read `reading` asked;
    /// and each after it, where its reader chose to read it whole.
    fn read_from(self, path: String, reading: Reading, from: ReadFrom) {
        let Some(viewer) = self.live.viewer() else {
            return;
        };
        self.tasks.spawn(async move {
            let held = |read| {
                self.opens
                    .try_update(|opens| opens.page(reading, read))
                    .flatten()
            };
            if let Err(said) = read_pages(&viewer, &path, from, held).await {
                self.opens
                    .try_update(|opens| opens.read(reading, Read::Failed(said)));
            }
        });
    }

    /// Read the page after those held of the file at `path`: as its reader scrolls near its
    /// end, or, `whole`, every page to its end.
    pub fn more(self, path: String, whole: bool) {
        let next = self.opens.try_update(|opens| match whole {
            true => opens.whole(&path),
            false => opens.more(&path),
        });
        if let Some(Some((reading, from))) = next {
            self.read_from(path, reading, from);
        }
    }

    /// Save the file shown as it is typed: expecting it to hold what was read, or, `over`
    /// it, whatever it holds.
    pub fn save(self, over: bool) {
        let sent = self.opens.try_update(|opens| opens.save()).flatten();
        let (Some(sent), Some(viewer)) = (sent, self.live.viewer()) else {
            return;
        };
        self.tasks.spawn(async move {
            let refusal = match save_pieces(&viewer, &sent, over).await {
                Ok(Ok(())) => None,
                Ok(Err(failure)) if failure.fault == Fault::Changed => Some(Refused::Changed),
                Ok(Err(failure)) => Some(Refused::Said(failed(&failure))),
                Err(refusal) => Some(Refused::Said(refusal.to_string())),
            };
            if refusal.is_none() {
                let (path, at) = (sent.key.clone(), js_sys::Date::now() as i64);
                self.saved.try_update(|saved| {
                    saved.insert(path, at);
                });
            }
            let again = self.opens.try_update(|opens| {
                match refusal {
                    None => {
                        let digest = *Sha256::of(sent.text.as_bytes()).as_bytes();
                        opens.saved(sent, digest);
                    }
                    Some(refusal) => opens.refused(&sent, refusal),
                }
                opens.again()
            });
            for (path, reading) in again.unwrap_or_default() {
                self.read_from(path, reading, ReadFrom::Start);
            }
        });
    }

    /// `text` typed in the file at `path`: a change made elsewhere is read where the text is
    /// as read again.
    pub fn typed(self, path: &str, text: String) {
        let path = path.to_owned();
        let reading = self.opens.try_update(|opens| opens.typed(&path, text));
        if let Some(Some(reading)) = reading {
            self.read_from(path, reading, ReadFrom::Start);
        }
    }

    /// The file shown as it is saved: what was typed and refused goes, and it is read again.
    pub fn revert(self) {
        let reverted = self.opens.try_update(|opens| {
            let path = opens.shown()?.key.clone();
            Some((path, opens.revert()?))
        });
        if let Some(Some((path, reading))) = reverted {
            self.read_from(path, reading, ReadFrom::Start);
        }
    }
}

/// Save what `sent` writes, expecting what it was read as or, `over`, anything, in pieces
/// of at most a page where it is longer: the file is replaced as the last arrives.
async fn save_pieces(
    viewer: &Viewer,
    sent: &Sent<String, [u8; 32]>,
    over: bool,
) -> Result<Result<(), Failure>, Refusal> {
    let page = usize::try_from(READ_BYTES).unwrap_or(usize::MAX);
    let mut pieces = sent.text.as_bytes().chunks(page).peekable();
    let rest = |pieces: &mut std::iter::Peekable<std::slice::Chunks<u8>>| match pieces.peek() {
        Some(_) => Rest::More,
        None => Rest::Last,
    };
    let first = pieces.next().unwrap_or_default();
    let asked = Save {
        path: TargetPath::new(sent.key.clone()),
        content: serde_bytes::ByteBuf::from(first.to_vec()),
        expected: (!over).then_some(Expected::Digest(sent.over)),
        rest: rest(&mut pieces),
    };
    let mut saved = viewer.call(asked).await?;
    while let Ok(Saved::Taken(save)) = saved {
        let Some(piece) = pieces.next() else {
            break;
        };
        let asked = SavePiece {
            save,
            content: serde_bytes::ByteBuf::from(piece.to_vec()),
            rest: rest(&mut pieces),
        };
        saved = viewer.call(asked).await?;
    }
    Ok(saved.map(|_| ()))
}

/// The session's workspace on its root, which the tree and the diffs name paths under,
/// without the separator it may end with, so the filesystem's root is empty; none until the
/// root's outline is known.
pub fn root(shown: super::Shown) -> Option<String> {
    let root = shown.root.get();
    shown.live.outlines.with(|outlines| {
        let outline = outlines.get(&root?)?;
        let workspace = outline.location.workspace.as_str();
        Some(workspace.trim_end_matches('/').to_owned())
    })
}

/// Why the root cannot be read now, once, in the server's words, where it cannot: what the
/// views hold stands beneath it.
#[component]
pub fn Unreadable(workspace: Workspace) -> impl IntoView {
    let live = workspace.live;
    let said = move || {
        let why = live.unreadable.get().or_else(|| workspace.unanswered.get());
        why.filter(|why| !why.is_empty())
    };
    view! {
        {move || said().map(|said| view! {
            <div class="workspace-unreadable">
                <crate::components::Notice tone=crate::components::NoticeTone::Warn lines=vec![said]/>
            </div>
        })}
    }
}
