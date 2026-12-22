//! The workspace tree and editor, each marking changes against `HEAD`. The tree reads a
//! directory at a time, can include hidden names and finds files by name. The editor
//! marks changed lines in the gutter.

use std::collections::{HashMap, HashSet};

use leptos::prelude::*;
use skyhook_base::path::TargetPath;
use skyhook_base::workspace::{self, Difference};
use skyhook_display::WorkspaceEdit;
use skyhook_display::code::Language;

use crate::components::{
    Bar, Button, Check, CheckKind, CodeEditor, Drawn, Field, FileView, Kept, ListBeside,
    ListLayout, Mark, Naming, Size, Tab, Tabs, TreeEditState, TreeEdits, TreeRow, Variant,
};
use crate::workbench::changes::{LineMark, marks};
use crate::workbench::files::{
    Kind, Line, Shown as TreeShown, absolute, ancestors, directory_marks, hidden, holds, lines,
    relative,
};

use super::Shown;
use super::workspace::{Asked, Workspace, root};

#[component]
pub fn FilesView(workspace: Workspace, on_changes: Callback<String>) -> impl IntoView {
    let shown = expect_context::<Shown>();
    let root = Memo::new(move |_| root(shown));
    let open = Callback::new(move |path: String| {
        workspace.open_file(root.get_untracked().as_deref(), path)
    });
    view! {
        <ListBeside list=move || view! { <FileTree workspace=workspace root=root on_open=open/> } layout=ListLayout::Stack(260)>
            <FileEditor workspace=workspace root=root on_changes=on_changes/>
        </ListBeside>
    }
}

#[component]
fn FileTree(
    workspace: Workspace,
    root: Memo<Option<String>>,
    on_open: Callback<String>,
) -> impl IntoView {
    // What the tree has not read of what it shows is read as the root can be read; what it
    // read stands, read again by the workspace as the root can be read again.
    Effect::new(move |_| {
        let Some(root) = root.get() else {
            return;
        };
        if !workspace.readable() {
            return;
        }
        let open = workspace.open.get_untracked();
        let unread: Vec<String> = workspace.listings.with_untracked(|held| {
            (std::iter::once(root).chain(open))
                .filter(|dir| !held.contains_key(dir))
                .collect()
        });
        unread
            .into_iter()
            .for_each(|dir| workspace.list(dir, Asked::Row));
    });
    Effect::new(move |_| {
        workspace.find.track();
        if let Some(root) = root.get()
            && workspace.readable()
        {
            workspace.search(root);
        }
    });
    let editable = Memo::new(move |_| workspace.readable() && root.with(Option::is_some));
    let edits = workspace_edits(workspace, root);
    let rows = Memo::new(move |_| {
        let Some(root) = root.get() else {
            return Vec::new();
        };
        let show_hidden = workspace.hidden.get();
        if let Some(found) = workspace.found.read().as_ref() {
            return found
                .paths
                .iter()
                .filter_map(|path| {
                    let quiet = path.split('/').any(hidden);
                    (show_hidden || !quiet).then(|| Line {
                        path: absolute(&root, path),
                        name: path.clone(),
                        depth: 0,
                        kind: Kind::File,
                        mark: None,
                        quiet,
                    })
                })
                .collect();
        }
        let open = workspace.open.read();
        let tops = workspace.tops.read();
        let shown = TreeShown {
            open: &open,
            hidden: show_hidden,
            tops: &tops,
        };
        workspace
            .listings
            .with(|listings| lines(&root, listings, &shown))
    });
    let more = move || {
        workspace
            .found
            .with(|found| found.as_ref().is_some_and(|found| found.more))
    };
    let selected = Memo::new(move |_| {
        workspace
            .opens
            .with(|opens| opens.shown().map(|open| open.key.clone()))
    });
    let drafts = Memo::new(move |_| workspace.opens.with(|opens| opens.kept()));
    let unsaved = Memo::new(move |_| {
        drafts.with(|paths| {
            paths
                .iter()
                .flat_map(|path| ancestors(path).map(str::to_owned))
                .collect::<HashSet<_>>()
        })
    });
    let folders = Memo::new(move |_| {
        workspace
            .diffed(|files| {
                directory_marks(files.iter().map(|file| (file.path.as_str(), file.mark)))
            })
            .unwrap_or_default()
    });
    let controls = move || {
        if !editable.get() {
            return None;
        }
        let root = root.get()?;
        Some(view! {
            <span class="file-tree-add">
                {edits.additions(root).into_iter().map(|action| action.button(Size::Row)).collect_view()}
            </span>
        })
    };
    let tree = move || {
        let edits = editable.get().then_some(edits);
        let adding = edits
            .zip(root.get())
            .map(|(edits, root)| edits.adding(root, 0));
        let parts = RowParts {
            workspace,
            selected,
            unsaved,
            folders,
            edits,
            on_open,
        };
        view! {
            {adding}
            <For each=move || rows.get() key=Clone::clone let:line>
                {tree_row(parts, line)}
            </For>
            {move || more().then(|| view! { <div class="file-tree-cut">"More matches not shown."</div> })}
        }
    };
    view! {
        <nav class="file-tree">
            <div class="file-tree-head">
                <Field input_type="search" placeholder="Find a file" value=workspace.find size=Size::Row disabled=Signal::derive(move || !workspace.readable()) on_change=move |text: String| workspace.find.set(text)/>
                <div class="file-tree-options">
                    <Check kind=CheckKind::Box checked=workspace.hidden label="Hidden files" on_toggle=move |to: bool| workspace.hidden.set(to)/>
                    {controls}
                </div>
            </div>
            <div class="file-tree-rows">{tree}</div>
        </nav>
    }
}

fn workspace_edits(workspace: Workspace, root: Memo<Option<String>>) -> TreeEdits<String> {
    let state = TreeEditState::<String>::new();
    let TreeEditState {
        naming,
        misnamed,
        deleting,
        removal,
    } = state;
    let pending = StoredValue::new(false);
    let named = Callback::new(move |(given, name): (Naming<String>, String)| {
        let Some(root) = root.get_untracked() else {
            return;
        };
        if pending.get_value() {
            return;
        }
        if matches!(name.as_str(), "." | "..") || name.contains(['/', '\\']) {
            return misnamed.set(Some("Enter a file or folder name.".to_owned()));
        }
        let within = |dir: &str| TargetPath::new(format!("{dir}/{name}"));
        let edit = match &given {
            Naming::Row(from) => {
                let Some((dir, _)) = from.rsplit_once('/') else {
                    return;
                };
                let to = within(dir);
                if workspace.opens.with_untracked(|opens| {
                    opens
                        .files()
                        .iter()
                        .any(|file| holds(to.as_str(), &file.key))
                }) {
                    return misnamed.set(Some(format!("{name} is already open.")));
                }
                WorkspaceEdit::Rename {
                    path: TargetPath::new(from),
                    to,
                }
            }
            Naming::File(dir) => WorkspaceEdit::CreateFile { path: within(dir) },
            Naming::Folder(dir) => WorkspaceEdit::CreateFolder { path: within(dir) },
            Naming::Root(never) => match *never {},
        };
        pending.set_value(true);
        workspace.edit(root, edit, move |result| {
            pending.try_set_value(false);
            if naming.try_get_untracked().flatten() == Some(given) {
                match result {
                    Ok(()) => naming.set(None),
                    Err(said) => misnamed.set(Some(said)),
                }
            }
        });
    });
    let remove = Callback::new(move |path: String| {
        let Some(root) = root.get_untracked() else {
            return;
        };
        if pending.get_value() {
            return;
        }
        pending.set_value(true);
        removal.set(None);
        let edit = WorkspaceEdit::Delete {
            path: TargetPath::new(&path),
        };
        workspace.edit(root, edit, move |result| {
            pending.try_set_value(false);
            if deleting.try_get_untracked().flatten() == Some(path) {
                match result {
                    Ok(()) => deleting.set(None),
                    Err(said) => removal.set(Some(said)),
                }
            }
        });
    });
    TreeEdits {
        state,
        named,
        remove,
    }
}

#[derive(Clone, Copy)]
struct RowParts {
    workspace: Workspace,
    selected: Memo<Option<String>>,
    unsaved: Memo<HashSet<String>>,
    folders: Memo<HashMap<String, workspace::Mark>>,
    edits: Option<TreeEdits<String>>,
    on_open: Callback<String>,
}

fn tree_row(parts: RowParts, line: Line) -> AnyView {
    let RowParts {
        workspace,
        selected,
        unsaved,
        folders,
        edits,
        on_open,
    } = parts;
    let path = line.path;
    let depth = usize::from(line.depth);
    let (folder, deleted) = match &line.kind {
        Kind::Cut => {
            return view! { <div class="file-tree-cut" style:--file-tree-depth=depth.to_string()>"More files not shown."</div> }.into_any();
        }
        Kind::Refused(said) => {
            return view! { <div class="file-tree-refused" style:--file-tree-depth=depth.to_string()>{said.clone()}</div> }.into_any();
        }
        Kind::Directory { .. } | Kind::Link { .. } => (true, false),
        Kind::File => (false, false),
        Kind::Deleted { directory } => (*directory, true),
    };
    let link = matches!(line.kind, Kind::Link { .. });
    let at = StoredValue::new(path.clone());
    let listed = Signal::derive(move || {
        at.with_value(|path| {
            workspace
                .listings
                .with(|held| matches!(held.get(path), Some(Ok(_))))
        })
    });
    let open = Signal::derive(move || {
        at.with_value(|path| workspace.open.with(|open| open.contains(path)))
    });
    let toggle = Callback::new(move |to: bool| match to {
        true => workspace.expand(vec![at.get_value()], Asked::Row),
        false => workspace.open.update(|open| {
            at.with_value(|path| open.remove(path));
        }),
    });
    // What `HEAD` holds and the workspace does not is shown, and opens nothing.
    let pick = (!deleted).then(|| {
        Callback::new(move |()| match folder {
            true => toggle.run(!open.get_untracked()),
            false => on_open.run(at.get_value()),
        })
    });
    let current = Memo::new(move |_| {
        at.with_value(|path| selected.with(|shown| shown.as_ref() == Some(path)))
    });
    let dirty =
        Signal::derive(move || at.with_value(|path| unsaved.with(|paths| paths.contains(path))));
    let change = Memo::new(move |_| {
        at.with_value(|path| {
            if deleted {
                return Some(Mark::Deleted);
            }
            workspace
                .file(path, |file| file.mark)
                .filter(|mark| !folder || *mark != workspace::Mark::Deleted)
                .or_else(|| folders.with(|marks| marks.get(path).copied()))
                .or(line.mark)
                .map(Mark::from)
        })
    });
    let directory = Signal::derive(move || folder && (!link || listed.get()));
    let branch = Signal::derive(move || directory.get() && !deleted);
    let edits = edits.filter(|_| !deleted).map(|edits| {
        let title = if folder && !link {
            format!("Delete {} and all its contents?", line.name)
        } else {
            format!("Delete {}?", line.name)
        };
        edits.row(path.clone(), depth, branch, Signal::stored(title))
    });
    view! {
        <div data-path=path class="file-tree-row">
            <TreeRow
                title=line.name
                depth=depth
                branch=branch
                open=open
                directory=directory
                mono=true
                quiet=deleted || line.quiet
                marked=current
                current=Signal::derive(move || current.get().then_some("page"))
                change=change
                unsaved=dirty
                edits=edits
                on_open=pick
                on_toggle=Some(toggle)
            />
        </div>
    }
    .into_any()
}

/// The tabs of the files open, over the one shown. Each file's editor is kept, hidden, while
/// another is shown, so its selection and history are there again as it is shown; it goes as
/// its tab is closed.
#[component]
fn FileEditor(
    workspace: Workspace,
    root: Memo<Option<String>>,
    on_changes: Callback<String>,
) -> impl IntoView {
    let opens = workspace.opens;
    let shown_path =
        Memo::new(move |_| opens.with(|opens| opens.shown().map(|open| open.key.clone())));
    let held = Memo::new(move |_| opens.with(|opens| opens.tabs()));
    let tabs = Signal::derive(move || {
        held.get()
            .into_iter()
            .map(|path| {
                let name = path.rsplit('/').next().unwrap_or_default().to_owned();
                let close = path.clone();
                Tab {
                    mark: workspace.file(&path, |file| file.mark.into()),
                    on_close: Some(Callback::new(move |()| {
                        opens.update(|opens| opens.close(&close));
                    })),
                    ..Tab::new(path, name)
                }
            })
            .collect::<Vec<_>>()
    });
    view! {
        <section class="file-editor">
            {move || (held.with(Vec::len) > 1).then(|| view! {
                <Tabs
                    tabs=tabs
                    active=shown_path
                    on_pick=move |path: String| workspace.open_file(root.get_untracked().as_deref(), path)
                />
            })}
            <For each=move || held.get() key=Clone::clone let(path)>
                <Kept shown=Signal::derive({
                    let path = path.clone();
                    move || shown_path.with(|shown| shown.as_ref() == Some(&path))
                }) class="file-editor-file">
                    <OpenFile path=path root=root workspace=workspace on_changes=on_changes/>
                </Kept>
            </For>
        </section>
    }
}

/// The file at `path` in the editor: its text as read and typed, or why it is not shown as
/// text, with how its last save went.
#[component]
fn OpenFile(
    path: String,
    root: Memo<Option<String>>,
    workspace: Workspace,
    on_changes: Callback<String>,
) -> impl IntoView {
    let opens = workspace.opens;
    let file = StoredValue::new(path.clone());
    let named = match root.get_untracked() {
        Some(root) => relative(&root, &path),
        None => path.clone(),
    };
    let named = named.replace('/', " / ");
    let readable = Memo::new(move |_| workspace.readable());
    let saved_at = Signal::derive(move || {
        file.with_value(|path| workspace.saved.with(|saved| saved.get(path).copied()))
    });
    let editor = FileView::new(
        file,
        opens,
        readable,
        saved_at,
        move |path, reading| workspace.read_file(path, reading),
        move |sent| workspace.save(sent),
    );
    let partial = editor.partial;
    let differs = Memo::new(move |_| file.with_value(|path| workspace.differs(path)));
    let bars = Memo::new(move |_| {
        file.with_value(|path| {
            workspace.file(path, |file| {
                let Difference::Lines { hunks, .. } = &file.difference else {
                    return Vec::new();
                };
                marks(hunks)
                    .into_iter()
                    .map(|(line, mark)| Bar {
                        line,
                        mark: match mark {
                            LineMark::Added => Mark::Added,
                            LineMark::Modified => Mark::Modified,
                        },
                    })
                    .collect()
            })
        })
        .unwrap_or_default()
    });
    let more = {
        let path = path.clone();
        Callback::new(move |whole: bool| workspace.more(path.clone(), whole))
    };
    let head = {
        let path = path.clone();
        move || {
            let path = path.clone();
            view! {
                {move || (partial.get() && readable.get()).then(|| view! {
                    <Button label="Load all" variant=Variant::Text size=Size::Row on_press=move |()| more.run(true)/>
                })}
                {move || {
                    let path = path.clone();
                    differs.get().then(|| view! {
                        <Button label="Show changes" variant=Variant::Text size=Size::Row on_press=move |()| on_changes.run(path.clone())/>
                    })
                }}
            }
        }
    };
    let language = Language::file(&path);
    let line = {
        let path = path.clone();
        let at = workspace.at;
        Signal::derive(move || {
            at.with(|at| {
                at.as_ref()
                    .filter(|(at, _)| *at == path)
                    .map(|(_, line)| *line)
            })
        })
    };
    // A line beyond the pages read is gone to as they are read, the next asked for until it
    // is held or the file is read to its end.
    let went = Callback::new(move |went: bool| match went || !partial.get_untracked() {
        true => workspace.at.set(None),
        false => more.run(false),
    });
    view! {
        {move || match editor.drawn.get() {
            Drawn::Editor => view! {
                <CodeEditor
                    path=Some(named.clone())
                    language=language.clone()
                    file=editor.controls
                    readonly=partial
                    text=editor.text
                    marks=bars
                    head=ChildrenFn::to_children(head.clone())
                    on_end=Callback::new(move |()| more.run(false))
                    on_change=editor.typed
                    line=line
                    on_line=went
                />
            }
            .into_any(),
            Drawn::Bytes(bytes) => view! {
                <div class="file-editor-unshown">
                    <span class="file-editor-path">{named.clone()}</span>
                    <span>{format!("{bytes} B")}</span>
                    <span>"Not text."</span>
                </div>
            }
            .into_any(),
            Drawn::Failed(said) => view! { <div class="file-editor-unshown">{said}</div> }.into_any(),
            Drawn::Loading => ().into_any(),
        }}
    }
}
