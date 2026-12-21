//! The session's workspace for the visit: its live diff against `HEAD`, what the tree
//! has opened and read, and the files its reader opened in the editor.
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
use skyhook_display::{
    Base, Diff, Differences, FileRead, FilesPush, Find, READ_BYTES, ReadFile, Refusal, Rest, Save,
    SavePiece, Saved, Tree, WorkspaceEdit,
};
use skyhook_root::{FileDiff, Listing, MAX_LINES};

use super::Live;
use crate::opens::{Read, Reading, Refused, SaveMode, Sent};
use crate::page::Tasks;
use crate::workbench::files::{
    affected, changed_listings, directory, failed, hidden, holds, moved, refused, relative, relist,
};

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
    /// The tree and find show names that begin with a dot.
    pub hidden: RwSignal<bool>,
    pub find: RwSignal<String>,
    files_changed: Trigger,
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
            extra: RwSignal::new(BTreeMap::new()),
            differences: RwSignal::new_local(None),
            unanswered: RwSignal::new(None),
            open: RwSignal::new(HashSet::new()),
            tops: RwSignal::new(Vec::new()),
            listings: RwSignal::new_local(HashMap::new()),
            hidden: RwSignal::new(false),
            find: RwSignal::new(String::new()),
            files_changed: Trigger::new(),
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

    /// Follow how the workspace differs from `HEAD` for the life of the calling owner.
    /// Keep the last answer while the root is unreadable. Once it can be read again,
    /// subscribe again and refresh open files and directory listings.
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
                base: Base::Head,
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
        live.on_record(move |record, _| {
            if let Some(changes) = record.event.root_changes() {
                self.refresh(|path| affected(changes, path));
                let dirs = self
                    .listings
                    .with_untracked(|held| changed_listings(held, changes));
                self.relist(dirs);
                self.files_changed.notify();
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
        let mut moved = Vec::new();
        let mut changed = HashSet::new();
        self.differences.update(|held| {
            let Some(held) = held else { return };
            held.pushed(push, |path, came_or_went| {
                let path = path.as_str();
                changed.insert(path.to_owned());
                if came_or_went {
                    moved.push(path.to_owned());
                }
            });
        });
        self.refresh(|path| changed.contains(path));
        if !moved.is_empty() {
            let dirs = self.listings.try_update(|held| relist(held, &moved));
            self.relist(dirs.unwrap_or_default());
        }
    }

    /// Read changed files again once nothing typed in them or a save would be read over.
    fn refresh(self, changed: impl Fn(&str) -> bool) {
        let again = self
            .opens
            .try_update_untracked(|opens| opens.changed_where(|path| changed(path)));
        for (path, reading) in again.unwrap_or_default() {
            self.read_file(path, reading);
        }
    }

    /// Every open file and every directory shown read again, as the root can be read again.
    fn again_all(self) {
        self.refresh(|_| true);
        let dirs: Vec<String> = self
            .listings
            .with_untracked(|held| held.keys().cloned().collect());
        self.relist(dirs);
    }

    fn relist(self, dirs: impl IntoIterator<Item = String>) {
        for dir in dirs {
            self.list(dir, Asked::Row);
        }
    }

    /// List the directory `dir`, as the tree shows it, in place of what was held of it once
    /// it answers; refused, as what `asked` says.
    pub fn list(self, dir: String, asked: Asked) {
        let Some(viewer) = self.live.viewer() else {
            return;
        };
        self.tasks.spawn(async move {
            let tree = Tree {
                dir: directory(&dir),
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
                        Fault::NotDirectory => self.read_file(dir, reading),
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

    /// Edits belong to the visit, like saves. Even if the explorer closes before the
    /// answer, a successful rename must move its open files and their drafts.
    pub fn edit(
        self,
        root: String,
        edit: WorkspaceEdit,
        answered: impl FnOnce(Result<(), String>) + 'static,
    ) {
        let Some(viewer) = self.live.viewer() else {
            return answered(Err("Not connected.".to_owned()));
        };
        self.tasks.spawn(async move {
            match viewer.call(edit.clone()).await {
                Ok(Ok(())) => self.edited(&root, edit),
                Ok(Err(failure)) => return answered(Err(failed(&failure))),
                Err(refusal) => return answered(Err(refusal.to_string())),
            }
            answered(Ok(()));
        });
    }

    /// Refresh the containing directory even outside Git, for ignored entries, and for
    /// empty folders. A name entered under a collapsed folder reveals what was made.
    fn edited(self, root: &str, edit: WorkspaceEdit) {
        let created = matches!(
            edit,
            WorkspaceEdit::CreateFile { .. } | WorkspaceEdit::CreateFolder { .. }
        );
        let path = match edit {
            WorkspaceEdit::CreateFile { path } => {
                self.open_file(None, path.as_str().to_owned());
                path
            }
            WorkspaceEdit::CreateFolder { path } => path,
            WorkspaceEdit::Rename { path, to } => {
                self.relocate(path.as_str(), Some(to.as_str()));
                to
            }
            WorkspaceEdit::Delete { path } => {
                self.relocate(path.as_str(), None);
                path
            }
        };
        if let Some((dir, name)) = path.as_str().rsplit_once('/') {
            if hidden(name) {
                self.hidden.set(true);
            }
            if created && dir != root {
                self.open.update(|open| {
                    open.insert(dir.to_owned());
                });
            }
            self.list(dir.to_owned(), Asked::Row);
        }
    }

    /// A rename changes every path below it. A deletion forgets the same subtree.
    fn relocate(self, from: &str, to: Option<&str>) {
        let kept = |path: &str| !holds(from, path);
        self.opens.update(|opens| match to {
            Some(to) => opens.rename(|path| moved(path, from, to)),
            None => opens.forget(|path| !kept(path)),
        });
        let relocate = |path: String| match to {
            Some(to) if !kept(&path) => Some(moved(&path, from, to)),
            None if !kept(&path) => None,
            _ => Some(path),
        };
        self.saved.update(|saved| {
            *saved = saved
                .drain()
                .filter_map(|(path, time)| Some((relocate(path)?, time)))
                .collect();
        });
        self.at.update(|at| {
            *at = at
                .take()
                .and_then(|(path, line)| Some((relocate(path)?, line)));
        });
        self.tops.update(|tops| {
            *tops = tops.drain(..).filter_map(relocate).collect();
        });
        self.listings.update(|held| held.retain(|dir, _| kept(dir)));
        let mut renamed = Vec::new();
        self.open.update(|open| {
            for dir in open.extract_if(|dir| !kept(dir)) {
                if let Some(dir) = relocate(dir) {
                    renamed.push(dir);
                }
            }
        });
        if let Some(to) = to {
            self.expand(renamed, Asked::Row);
            // Retire any reads still in flight against the old name.
            self.refresh(|path| holds(to, path));
        }
    }

    /// Search below `root` for files whose names hold what was typed, as it now is.
    pub fn search(self, root: String) {
        let query = self.find.get_untracked();
        self.found.set(None);
        let (false, Some(viewer)) = (query.trim().is_empty(), self.live.viewer()) else {
            return;
        };
        // Only an active search follows file changes. Its effect drops the previous
        // read before asking again, even when the query hasn't changed.
        self.files_changed.track();
        Tasks::here().spawn(async move {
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
            self.read_file(path, reading);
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

    pub fn read_file(self, path: String, reading: Reading) {
        self.read_from(path, reading, ReadFrom::Start);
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

    /// Save under the visit, so leaving the files view loses no answer.
    pub fn save(self, sent: Sent<String, [u8; 32]>) {
        let Some(viewer) = self.live.viewer() else {
            return;
        };
        self.tasks.spawn(async move {
            let answer = match save_pieces(&viewer, &sent).await {
                Ok(Ok(())) => {
                    self.saved.try_update(|saved| {
                        saved.insert(sent.key.clone(), js_sys::Date::now() as i64);
                    });
                    Ok(*Sha256::of(sent.text.as_bytes()).as_bytes())
                }
                Ok(Err(failure)) if failure.fault == Fault::Changed => Err(Refused::Changed),
                Ok(Err(failure)) => Err(Refused::Said(failed(&failure))),
                Err(refusal) => Err(Refused::Said(refusal.to_string())),
            };
            if let Some(Some((path, reading))) =
                self.opens.try_update(|opens| opens.settle(sent, answer))
            {
                self.read_file(path, reading);
            }
        });
    }
}

/// Send at most a page per piece; the file is replaced as the last arrives.
async fn save_pieces(
    viewer: &Viewer,
    sent: &Sent<String, [u8; 32]>,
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
        expected: match sent.mode {
            SaveMode::Create => Some(Expected::Absent),
            SaveMode::Update(digest) => Some(Expected::Digest(digest)),
            SaveMode::Overwrite => None,
        },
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
