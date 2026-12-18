//! The session's workspace on its root: its tree, a directory at a time as its reader opens
//! them, each file marked as it differs under the base its reader chose, only what differs
//! where its reader asks, names that begin with a dot where its reader asks, and files found
//! by name; beside it the files its reader opened, the one shown in the editor with its lines
//! barred as they differ.

use leptos::prelude::*;
use skyhook_display::Base;
use skyhook_display::code::Language;
use skyhook_display::words::Precision;
use skyhook_root::Difference;

use crate::components::{
    Bar, Button, Check, CheckKind, CodeEditor, Field, Kept, ListBeside, Mark, Notice, NoticeTone,
    Segment, Segmented, Size, StaleNotice, Tab, Tabs, Tone, TreeRow, Variant,
};
use crate::opens::{Read as FileRead, Refused};
use crate::workbench::changes::{LineMark, marks};
use crate::workbench::files::{Kind, Shown as TreeShown, absolute, hidden, lines, relative};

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
        <ListBeside list=move || view! { <FileTree workspace=workspace root=root on_open=open/> } width=260 handle=true>
            <FileEditor workspace=workspace root=root on_changes=on_changes/>
        </ListBeside>
    }
}

/// How a file differs from `HEAD`, as the tree marks it under `base`: a file the session
/// wrote that `HEAD` does not hold is one it added.
pub fn shown_mark(mark: skyhook_root::Mark, base: Base) -> Mark {
    match (base, mark) {
        (Base::Session, skyhook_root::Mark::Untracked) => Mark::Added,
        (_, mark) => mark.into(),
    }
}

/// What a change's mark stands for under `base`.
fn mark_title(mark: Mark, base: Base) -> Option<String> {
    let words = match (base, mark) {
        (Base::Head, _) => return None,
        (Base::Session, Mark::Modified) => "Modified by this session",
        (Base::Session, Mark::Added) => "Added by this session",
        (Base::Session, Mark::Deleted) => "Deleted by this session",
        (Base::Session, Mark::Untracked) => "Not tracked",
    };
    Some(words.to_owned())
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
    // Only what differs asked for, or all again: each directory shown is listed again,
    // shown as it was until its answer comes; one not shown is let go.
    Effect::new(move |before: Option<bool>| {
        let changed = workspace.changed.get();
        if before.is_some_and(|before| before != changed)
            && let Some(root) = root.get_untracked()
        {
            let mut dirs = workspace.open.get_untracked();
            dirs.insert(root);
            workspace.tops.with_untracked(|tops| {
                workspace.listings.update(|listings| {
                    dirs.extend(
                        tops.iter()
                            .filter(|dir| listings.contains_key(*dir))
                            .cloned(),
                    );
                    listings.retain(|dir, _| dirs.contains(dir));
                });
            });
            for dir in dirs {
                workspace.list(dir, Asked::Row);
            }
        }
        changed
    });
    Effect::new(move |_| {
        workspace.find.track();
        if let Some(root) = root.get_untracked() {
            workspace.search(root);
        }
    });
    let changes = Memo::new(move |_| workspace.diffed(<[_]>::len).unwrap_or(0) as u64);
    let unsaved = Memo::new(move |_| workspace.opens.with(|opens| opens.kept()));
    let rows = Memo::new(move |_| {
        let Some(root) = root.get() else {
            return Vec::new();
        };
        let base = workspace.base.get();
        let deleted = |path: &str| {
            base == Base::Head
                || workspace.differs(path)
                || unsaved.with(|paths| paths.iter().any(|key| key == path))
        };
        let open = workspace.open.read();
        let tops = workspace.tops.read();
        let shown = TreeShown {
            open: &open,
            hidden: workspace.hidden.get(),
            deleted: &deleted,
            tops: &tops,
        };
        workspace
            .listings
            .with(|listings| lines(&root, listings, &shown))
    });
    let found = Memo::new(move |_| {
        let hidden_shown = workspace.hidden.get();
        workspace.found.get().map(|mut found| {
            found
                .paths
                .retain(|path| hidden_shown || !path.split('/').any(hidden));
            found
        })
    });
    let shown_path = Memo::new(move |_| {
        workspace
            .opens
            .with(|opens| opens.shown().map(|open| open.key.clone()))
    });
    let row = move |path: String| {
        let current = {
            let path = path.clone();
            Memo::new(move |_| shown_path.with(|shown| shown.as_deref() == Some(path.as_str())))
        };
        let marked = Memo::new(move |_| {
            if unsaved.with(|paths| paths.contains(&path)) {
                return Some((Mark::Modified, Some("Unsaved".to_owned())));
            }
            let base = workspace.base.get();
            workspace.file(&path, |file| {
                let mark = shown_mark(file.mark, base);
                (mark, mark_title(mark, base))
            })
        });
        let change = Signal::derive(move || marked.get().map(|(mark, _)| mark));
        let title = Signal::derive(move || marked.get().and_then(|(_, title)| title));
        (current, change, title)
    };
    let filters = Signal::derive(move || {
        vec![
            Segment::new("all", "All"),
            Segment {
                count: Some(changes.get()),
                ..Segment::new("changed", "Changed")
            },
        ]
    });
    let unreadable = Signal::derive(move || !workspace.readable());
    view! {
        <nav class="file-tree">
            <div class="file-tree-head">
                <Field input_type="search" placeholder="Find a file" value=workspace.find size=Size::Row disabled=unreadable on_change=move |text: String| workspace.find.set(text)/>
                {move || ((changes.get() > 0 || workspace.changed.get()) && workspace.readable()).then(|| view! {
                    <Segmented
                        options=filters
                        value=Signal::derive(move || if workspace.changed.get() { "changed" } else { "all" }.to_owned())
                        size=Size::Row
                        fill=true
                        on_change=move |value: String| workspace.changed.set(value == "changed")
                    />
                })}
                <Check kind=CheckKind::Box checked=workspace.hidden label="Hidden files" on_toggle=move |to: bool| workspace.hidden.set(to)/>
            </div>
            <div class="file-tree-rows">
                {move || match found.get() {
                    Some(found) => view! {
                        {found.paths.into_iter().map(|path| {
                            let full = absolute(&root.get_untracked().unwrap_or_default(), &path);
                            let (current, change, title) = row(full.clone());
                            view! {
                                <div data-path=full.clone() class="file-tree-row">
                                    <TreeRow
                                        title=path
                                        mono=true
                                        marked=current
                                        current=Signal::derive(move || current.get().then_some("page"))
                                        change=change
                                        change_title=title
                                        on_open=Some(Callback::new({
                                            let full = full.clone();
                                            move |()| on_open.run(full.clone())
                                        }))
                                    />
                                </div>
                            }
                        }).collect_view()}
                        {found.more.then(|| view! { <div class="file-tree-cut">"More matches not shown."</div> })}
                    }
                    .into_any(),
                    None => view! {
                        <For each=move || rows.get() key=Clone::clone let:line>
                            {tree_row(workspace, line, row, on_open)}
                        </For>
                    }
                    .into_any(),
                }}
            </div>
        </nav>
    }
}

/// The row of the tree `line` is.
fn tree_row(
    workspace: Workspace,
    line: crate::workbench::files::Line,
    row: impl Fn(String) -> (Memo<bool>, Signal<Option<Mark>>, Signal<Option<String>>),
    on_open: Callback<String>,
) -> AnyView {
    let path = line.path.clone();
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
    let listed = {
        let path = path.clone();
        Signal::derive(move || {
            workspace
                .listings
                .with(|held| matches!(held.get(&path), Some(Ok(_))))
        })
    };
    let open = {
        let path = path.clone();
        Signal::derive(move || workspace.open.with(|open| open.contains(&path)))
    };
    let toggle = {
        let path = path.clone();
        Callback::new(move |to: bool| match to {
            true => workspace.expand(vec![path.clone()], Asked::Row),
            false => workspace.open.update(|open| {
                open.remove(&path);
            }),
        })
    };
    // What `HEAD` holds and the workspace does not is shown, and opens nothing.
    let pick = (!deleted).then(|| {
        let path = path.clone();
        Callback::new(move |()| match folder {
            true => toggle.run(!open.get_untracked()),
            false => on_open.run(path.clone()),
        })
    });
    let (current, change, title) = row(path.clone());
    let directory = Signal::derive(move || folder && (!link || listed.get()));
    let branch = Signal::derive(move || directory.get() && !deleted);
    view! {
        <div data-path=path.clone() class="file-tree-row">
            <TreeRow
                title=line.name.clone()
                depth=depth
                branch=branch
                open=open
                directory=directory
                mono=true
                quiet=deleted || line.quiet
                marked=current
                current=Signal::derive(move || current.get().then_some("page"))
                change=change
                change_title=title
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
        let base = workspace.base.get();
        held.get()
            .into_iter()
            .map(|path| {
                let name = path.rsplit('/').next().unwrap_or_default().to_owned();
                let close = path.clone();
                Tab {
                    mark: workspace.file(&path, |file| shown_mark(file.mark, base)),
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
                    active=Signal::derive(move || shown_path.get().unwrap_or_default())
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

/// How the file shown is drawn: in the editor, as far as it is read, or why not.
#[derive(Clone, Debug, PartialEq)]
enum Drawn {
    Loading,
    Editor,
    Bytes(u64),
    Failed(String),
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
    let drawn = Memo::new(move |_| {
        file.with_value(|path| {
            opens.with(|opens| match opens.get(path).map(|open| &open.read) {
                Some(FileRead::Text(..) | FileRead::Partial { .. }) => Drawn::Editor,
                Some(FileRead::Bytes(bytes)) => Drawn::Bytes(*bytes),
                Some(FileRead::Failed(said)) => Drawn::Failed(said.clone()),
                Some(FileRead::Loading) | None => Drawn::Loading,
            })
        })
    });
    let held = move |read: fn(&crate::opens::Open<String, [u8; 32]>) -> bool| {
        file.with_value(|path| opens.with(|opens| opens.get(path).is_some_and(read)))
    };
    let partial = Memo::new(move |_| held(|open| matches!(open.read, FileRead::Partial { .. })));
    // Held as it last was, and told on only as it moves: typing in another file costs this
    // one a comparison of its text, and nothing reaches its editor.
    let text = Memo::new_owning(move |held: Option<String>| {
        file.with_value(|path| {
            opens.with(|opens| {
                let now = opens.get(path).map(|open| open.text()).unwrap_or_default();
                match held {
                    Some(held) if *held == *now => (held, false),
                    _ => (now.into_owned(), true),
                }
            })
        })
    });
    let edited = Memo::new(move |_| held(|open| open.dirty()));
    let saving = Memo::new(move |_| held(|open| open.saving()));
    let refusal = Memo::new(move |_| {
        file.with_value(|path| opens.with(|opens| opens.get(path)?.refused.clone()))
    });
    let saved_at = {
        let path = path.clone();
        Memo::new(move |_| workspace.saved.with(|saved| saved.get(&path).copied()))
    };
    let readable = Memo::new(move |_| workspace.readable());
    let differs = Memo::new(move |_| file.with_value(|path| workspace.differs(path)));
    let bars = Memo::new(move |_| {
        file.with_value(|path| {
            workspace.file(path, |file| {
                let Difference::Lines { hunks, .. } = &file.difference else {
                    return Vec::new();
                };
                marks(hunks)
                    .into_iter()
                    .map(|(line, mark)| {
                        let (tone, title) = match mark {
                            LineMark::Added => (Tone::Good, "Added"),
                            LineMark::Modified => (Tone::Accent, "Modified"),
                        };
                        Bar {
                            line,
                            tone,
                            title: title.to_owned(),
                        }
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
    let foot = move || {
        let said = match (edited.get(), saved_at.get()) {
            (true, _) => "Unsaved".to_owned(),
            (false, Some(at)) => format!(
                "Saved at {}",
                crate::page::local_time(at, Precision::Minutes)
            ),
            (false, None) => String::new(),
        };
        let edited = edited.get();
        let offered = readable.get() && !partial.get();
        view! {
            <span class="file-editor-saved">{said}</span>
            {(edited && offered).then(|| view! { <Button label="Revert" variant=Variant::Neutral size=Size::Row on_press=move |()| workspace.revert()/> })}
            {offered.then(|| view! {
                <Button
                    label="Save"
                    variant=if edited { Variant::Primary } else { Variant::Neutral }
                    size=Size::Row
                    disabled=saving
                    on_press=move |()| workspace.save(false)
                />
            })}
        }
    };
    let notice = move || {
        refusal.get().map(|refusal| match refusal {
            Refused::Changed => view! {
                <StaleNotice
                    said=Refused::Changed.said()
                    offered=readable.get()
                    on_overwrite=move |()| workspace.save(true)
                    on_reload=move |()| workspace.revert()
                />
            }
            .into_any(),
            Refused::Said(said) => {
                view! { <Notice tone=NoticeTone::Bad lines=vec![said]/> }.into_any()
            }
        })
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
    let typed = move |next: String| file.with_value(|path| workspace.typed(path, next));
    // A line beyond the pages read is gone to as they are read, the next asked for until it
    // is held or the file is read to its end.
    let went = Callback::new(move |went: bool| match went || !partial.get_untracked() {
        true => workspace.at.set(None),
        false => more.run(false),
    });
    view! {
        {notice}
        {move || match drawn.get() {
            Drawn::Editor => view! {
                <CodeEditor
                    path=Some(named.clone())
                    language=language.clone()
                    cursor=true
                    readonly=partial
                    text=text
                    marks=bars
                    head=ChildrenFn::to_children(head.clone())
                    foot=ChildrenFn::to_children(foot)
                    on_end=Callback::new(move |()| more.run(false))
                    on_change=typed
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
