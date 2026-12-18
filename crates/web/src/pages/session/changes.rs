//! What the session changed of its workspace: the base its reader compares with, the edits
//! its journal records newest first, read a page at a time and extended by each record of
//! one as the session makes it, and the files that differ beside their diffs, a hunk at a
//! time and more of each file as its reader asks, with the way to each file in the editor.

use std::collections::{BTreeMap, HashSet};

use leptos::prelude::*;
use skyhook_base::bounded::Bounded;
use skyhook_base::path::TargetPath;
use skyhook_display::code::Language;
use skyhook_display::remote::Viewer;
use skyhook_display::session::{ChangeAuthor, EventRecord, Page, RecordSeq, SessionEvent};
use skyhook_display::words::Precision;
use skyhook_display::{Base, Edit, Edits, Refusal};
use skyhook_root::{Diffed, Difference, FileDiff, Hunk, LINES, LineEnd, MAX_LINES, Sign};

use crate::components::{
    Button, ChangeMark, CodeBlock, CodeLine, Disclosure, LineMark, ListBeside, Mark, Notice,
    NoticeTone, SectionLabel, Segment, Segmented, Size, Span, Tone, Variant, coloured,
};
use crate::workbench::changes::{Numbered, header, numbered, sides};
use crate::workbench::counted;
use crate::workbench::files::{refused, relative};

use super::Shown;
use super::files::shown_mark;
use super::paged::{Batch, Paged, Source};
use super::workspace::{Workspace, root};

#[component]
pub fn ChangesView(workspace: Workspace, on_open: Callback<String>) -> impl IntoView {
    let keys = Memo::new(move |_| {
        let keys = workspace.diffed(|files| {
            (files.iter())
                .map(|file| file.path.as_str().to_owned())
                .collect::<Vec<_>>()
        });
        keys.unwrap_or_default()
    });
    view! {
        <ListBeside list=move || view! { <ChangeList workspace=workspace keys=keys/> } width=340 handle=true>
            <DiffView workspace=workspace keys=keys on_open=on_open/>
        </ListBeside>
    }
}

/// The session's edits, newest first.
#[derive(Clone, PartialEq)]
struct Edited;

impl Source for Edited {
    type Row = Edit;

    fn newest_first(&self) -> bool {
        true
    }

    fn frontier(&self, live: &super::Live) -> Option<RecordSeq> {
        live.snapshot
            .with_untracked(|snapshot| snapshot.as_ref().map(|snapshot| snapshot.applied))
    }

    fn read(
        &self,
        viewer: Viewer,
        after: Option<RecordSeq>,
        count: usize,
    ) -> impl Future<Output = Result<Batch<Edit>, Refusal>> + 'static {
        let page = after.map_or(Page::Last, Page::Before);
        async move {
            let mut edits = viewer
                .call(Edits {
                    page,
                    limit: count + 1,
                })
                .await?;
            edits.reverse();
            let next = (edits.len() > count).then(|| edits[count - 1].at);
            edits.truncate(count);
            Ok((edits, next))
        }
    }
}

/// The edit `record` journals, where it journals one.
fn edit_of(record: &EventRecord) -> Option<Edit> {
    let SessionEvent::FilesChanged {
        by,
        target,
        changes,
    } = &record.event
    else {
        return None;
    };
    Some(Edit {
        at: record.sequence,
        timestamp_millis: record.timestamp_millis,
        agent: record.agent.clone(),
        by: *by,
        target: target.clone(),
        changes: changes.clone(),
    })
}

#[component]
fn ChangeList(workspace: Workspace, keys: Memo<Vec<String>>) -> impl IntoView {
    let shown = expect_context::<Shown>();
    let live = shown.live;
    let edits = Paged::new(live, || Some(Edited));
    live.on_record(move |record| {
        if let Some(edit) = edit_of(record) {
            edits.moved(edit);
        }
    });
    let bases = vec![
        Segment::new("session", "This session"),
        Segment::new("uncommitted", "All uncommitted"),
    ];
    let totals = Memo::new(move |_| {
        workspace.diffed(|files| {
            (files.iter()).fold((0, 0), |(added, removed), file| match file.difference {
                Difference::Lines {
                    added: more,
                    removed: fewer,
                    ..
                } => (added + more, removed + fewer),
                _ => (added, removed),
            })
        })
    });
    let root = Memo::new(move |_| root(shown).unwrap_or_default());
    let rows = Memo::new(move |_| {
        let root = root.get();
        edits.held.with(|held| {
            held.iter()
                .flat_map(|held| held.rows())
                .flat_map(|edit| {
                    let by = match edit.by {
                        ChangeAuthor::Viewer => "you".to_owned(),
                        ChangeAuthor::Job(_) | ChangeAuthor::Host => live.name(&edit.agent),
                    };
                    let at = crate::page::local_time(edit.timestamp_millis, Precision::Minutes);
                    let root = root.clone();
                    (edit.changes.iter()).map(move |change| {
                        let path = change.path.as_str();
                        let name = relative(&root, path);
                        (edit.at, path.to_owned(), name, at.clone(), by.clone())
                    })
                })
                .collect::<Vec<_>>()
        })
    });
    // How many edits the session made is not known before they are read, so the rest are
    // offered uncounted.
    let more = move || {
        edits
            .held
            .with(|held| held.as_ref().is_some_and(|held| held.next.is_some()))
    };
    view! {
        <nav class="change-list">
            <div class="change-list-base" class:change-list-still=move || !workspace.readable()>
                <Segmented
                    options=bases
                    value=Signal::derive(move || match workspace.base.get() {
                        Base::Session => "session".to_owned(),
                        Base::Head => "uncommitted".to_owned(),
                    })
                    size=Size::Row
                    fill=true
                    on_change=move |value: String| {
                        workspace.extra.set(BTreeMap::new());
                        workspace.base.set(if value == "uncommitted" { Base::Head } else { Base::Session });
                    }
                />
            </div>
            {move || totals.get().map(|(added, removed)| view! {
                <div class="change-list-all" aria-current="true">
                    <span class="change-list-all-name">"All changes"</span>
                    <span class="change-list-added">{format!("+{added}")}</span>
                    <span class="change-list-removed">{format!("−{removed}")}</span>
                </div>
            })}
            {move || (!rows.with(Vec::is_empty)).then(|| view! {
                <div class="change-list-group">
                    <div class="change-list-label"><SectionLabel text="Edits"/></div>
                    <For each=move || rows.get() key=|(at, path, ..)| (*at, path.clone()) let:row>
                        {
                            let (_, path, name, at, by) = row;
                            let yours = by == "you";
                            let meta = format!("{at} · {by}");
                            move || {
                                let words = view! {
                                    <span class="change-list-path">{name.clone()}</span>
                                    <span class="change-list-meta" class:change-list-yours=yours>{meta.clone()}</span>
                                };
                                if keys.with(|keys| keys.binary_search(&path).is_ok()) {
                                    let path = path.clone();
                                    view! {
                                        <button type="button" data-sk-hover="true" class="change-list-edit" on:click=move |_| workspace.reveal.set(Some(path.clone()))>{words}</button>
                                    }.into_any()
                                } else {
                                    view! { <div class="change-list-edit">{words}</div> }.into_any()
                                }
                            }
                        }
                    </For>
                    {move || more().then(|| view! {
                        <div class="change-list-more">
                            <Button label="Show earlier" variant=Variant::Neutral size=Size::Toolbar on_press=move |()| edits.more()/>
                        </div>
                    })}
                </div>
            })}
            {move || edits.refused.get().map(|refused| view! { <span class="change-list-refused">{refused}</span> })}
            {move || (!keys.with(Vec::is_empty)).then(|| view! {
                <div class="change-list-group">
                    <div class="change-list-label"><SectionLabel text="Files"/></div>
                    <For each=move || keys.get() key=Clone::clone let:path>
                        {
                            let name = path.clone();
                            let marked = path.clone();
                            let mark = Memo::new(move |_| workspace.file(&marked, |file| shown_mark(file.mark, workspace.base.get())));
                            view! {
                                <button type="button" data-sk-hover="true" class="change-list-file" on:click=move |_| workspace.reveal.set(Some(path.clone()))>
                                    {move || mark.get().map(|mark| view! { <ChangeMark mark=mark/> })}
                                    <span class="change-list-path">{move || relative(&root.get(), &name)}</span>
                                </button>
                            }
                        }
                    </For>
                </div>
            })}
        </nav>
    }
}

/// The id of the diff of the file at `path`.
fn diff_id(path: &str) -> String {
    format!("diff-{}", crate::components::slug(path))
}

/// The diffs of the files that differ, each opened and closed by its reader.
#[component]
fn DiffView(
    workspace: Workspace,
    keys: Memo<Vec<String>>,
    on_open: Callback<String>,
) -> impl IntoView {
    let shown = expect_context::<Shown>();
    let closed = RwSignal::new(HashSet::<String>::new());
    let root = Memo::new(move |_| root(shown).unwrap_or_default());
    // Keep the list mounted as individual files change, not a copy of every hunk.
    let answer = Memo::new(move |_| {
        workspace.differences.with(|held| {
            Some(match held.as_ref()?.answer() {
                Ok(diff) => Ok(matches!(diff, Diffed::Files { .. })),
                Err(refusal) => Err(refused(refusal)),
            })
        })
    });
    let cut = Memo::new(move |_| {
        workspace
            .differences
            .with(|held| held.as_ref().is_some_and(|diff| diff.more()))
    });
    // A file asked for is opened and brought into view once its diff is drawn.
    Effect::new(move |_| {
        let Some(path) = workspace.reveal.get() else {
            return;
        };
        if keys.with(|keys| keys.binary_search(&path).is_err()) {
            return;
        }
        workspace.reveal.set(None);
        closed.update(|closed| {
            closed.remove(&path);
        });
        request_animation_frame(move || {
            let element = document().get_element_by_id(&diff_id(&path));
            if let Some(element) = element {
                element.scroll_into_view();
            }
        });
    });
    let collapse = move |()| closed.set(keys.get_untracked().into_iter().collect());
    let layouts = vec![
        Segment::new("unified", "Unified"),
        Segment::new("sides", "Side by side"),
    ];
    view! {
        <section class="diff-view">
            {move || match answer.get() {
                Some(Err(refused)) => notice(refused).into_any(),
                Some(Ok(false)) => view! {
                    <div class="diff-view-notice">
                        <Notice boxed=false lines=vec!["Not in a repository.".to_owned()]/>
                    </div>
                }
                .into_any(),
                Some(Ok(true)) => view! {
                    <div class="diff-view-head">
                        <span class="diff-view-headline">{move || counted(keys.with(Vec::len) as u64, "file changed", "files changed")}</span>
                        <Segmented
                            options=layouts.clone()
                            value=Signal::derive(move || if workspace.sides.get() { "sides" } else { "unified" }.to_owned())
                            size=Size::Row
                            on_change=move |value: String| workspace.sides.set(value == "sides")
                        />
                        <Button label="Collapse all" variant=Variant::Neutral size=Size::Row on_press=collapse/>
                    </div>
                    {move || cut.get().then(|| view! {
                        <div class="diff-view-cut">"More changed files not shown."</div>
                    })}
                    <For each=move || keys.get() key=Clone::clone let:path>
                        <FileDiffView path=path root=root closed=closed workspace=workspace on_open=on_open/>
                    </For>
                }
                .into_any(),
                None => ().into_any(),
            }}
        </section>
    }
}

fn notice(words: String) -> impl IntoView {
    view! { <div class="diff-view-notice"><Notice tone=NoticeTone::Bad lines=vec![words]/></div> }
}

#[component]
fn FileDiffView(
    path: String,
    root: Memo<String>,
    closed: RwSignal<HashSet<String>>,
    workspace: Workspace,
    on_open: Callback<String>,
) -> impl IntoView {
    let file = {
        let path = path.clone();
        Memo::new_owning(move |previous: Option<Option<FileDiff>>| {
            workspace.differences.with(|held| {
                let file = held.as_ref().and_then(|held| held.file(&path));
                match previous {
                    Some(previous) if previous.as_ref() == file => (previous, false),
                    _ => (file.cloned(), true),
                }
            })
        })
    };
    let id = diff_id(&path);
    let body_id = format!("{id}-body");
    let open = {
        let path = path.clone();
        Signal::derive(move || closed.with(|closed| !closed.contains(&path)))
    };
    let summary = {
        let path = path.clone();
        Signal::derive(move || vec![Span::new(relative(&root.get(), &path)).strong()])
    };
    let meta = Signal::derive(move || {
        file.with(|file| match file.as_ref().map(|file| &file.difference) {
            Some(Difference::Lines { added, removed, .. }) => {
                let mut meta = vec![Span::new(format!("+{added}")).tone(Tone::Good)];
                if *removed > 0 {
                    meta.push(Span::new(format!(" −{removed}")).tone(Tone::Bad));
                }
                meta
            }
            _ => Vec::new(),
        })
    });
    let toggle = {
        let path = path.clone();
        Callback::new(move |to: bool| {
            closed.update(|closed| {
                if to {
                    closed.remove(&path);
                } else {
                    closed.insert(path.clone());
                }
            })
        })
    };
    let mark = Memo::new(move |_| {
        let base = workspace.base.get();
        file.with(|file| file.as_ref().map(|file| shown_mark(file.mark, base)))
    });
    let language = StoredValue::new(Language::file(&path));
    let target = StoredValue::new(TargetPath::new(path.clone()));
    let extra = Memo::new(move |_| {
        let lines =
            target.with_value(|target| workspace.extra.with(|extra| extra.get(target).copied()));
        lines.map_or(0, u64::from)
    });
    let body = move || {
        let sides = workspace.sides.get();
        file.with(|file| {
            let file = file.as_ref()?;
            Some(match &file.difference {
                Difference::Lines {
                    hunks,
                    more,
                    added,
                    removed,
                } => {
                    let shown = (hunks.iter().flat_map(|hunk| &hunk.lines))
                        .filter(|line| line.sign != Sign::Unchanged)
                        .count() as u64;
                    let left = (added + removed).saturating_sub(shown);
                    view! {
                        {hunks.iter().map(|hunk| view! {
                            <div class="diff-view-hunk">{header(hunk)}</div>
                            {language.with_value(|language| lines(hunk, sides, language.as_ref()))}
                        }).collect_view()}
                        {(*more && left > 0 && extra.get() < MAX_LINES).then(|| view! {
                            <div class="diff-view-file-more">
                                <Button
                                    label=format!("Show {}", counted(left, "more line", "more lines"))
                                    variant=Variant::Ghost
                                    size=Size::Toolbar
                                    wide=true
                                    on_press=move |()| {
                                        let more = Bounded::try_from((extra.get_untracked() + LINES).min(MAX_LINES));
                                        let more = more.unwrap_or(Bounded::new::<MAX_LINES>());
                                        workspace.extra.update(|extra| {
                                            extra.insert(target.get_value(), more);
                                        });
                                    }
                                />
                            </div>
                        })}
                    }
                    .into_any()
                }
                other => view! { <div class="diff-view-unshown">{unshown(other)}</div> }.into_any(),
            })
        })
    };
    let opened = path.clone();
    view! {
        <article class="diff-view-file" id=id.clone()>
            <header class="diff-view-file-head">
                {move || mark.get().map(|mark| view! { <ChangeMark mark=mark/> })}
                <h2 class="diff-view-file-name">
                    <Disclosure open=open summary=summary meta=meta controls=body_id.clone() chevron_end=true mono=true panel=true on_toggle=toggle/>
                </h2>
                {move || (mark.get() != Some(Mark::Deleted)).then(|| {
                    let opened = opened.clone();
                    view! { <Button label="Open" variant=Variant::Text size=Size::Row on_press=move |()| on_open.run(opened.clone())/> }
                })}
            </header>
            {move || open.get().then(|| view! { <div id=body_id.clone() class="diff-view-file-body">{body}</div> })}
        </article>
    }
}

/// A hunk as the diff draws it: in one column each changed line numbered on its side, signed
/// and on its side's ground, and each unchanged line numbered on both, unsigned and on none;
/// side by side each removed line beside what was added in its place, and each unchanged line
/// on both sides. Each side's lines are coloured as one text in the file's language, so a
/// line reads in what the lines before it open. Tracked: drawn again as a grammar loads.
fn lines(hunk: &Hunk, paired: bool, language: Option<&Language>) -> AnyView {
    let mixed = hunk.lines.windows(2).any(|pair| pair[0].end != pair[1].end);
    let side = |left_out| {
        let lines = (hunk.lines.iter()).filter(|line| line.sign != left_out);
        let text = lines
            .clone()
            .map(|line| line.text.as_str())
            .collect::<Vec<_>>();
        let mut code = coloured(&text.join("\n"), language);
        for (line, spans) in lines.zip(&mut code) {
            let label = match line.end {
                LineEnd::Missing => " [no newline]",
                LineEnd::Crlf if mixed => " [CRLF]",
                LineEnd::Lf if mixed => " [LF]",
                _ => continue,
            };
            spans.push(Span::new(label).tone(Tone::Muted));
        }
        code
    };
    let mut old = side(Sign::Added).into_iter();
    let mut new = side(Sign::Removed).into_iter();
    let number = |n: Option<u32>| format!("{:>5}", n.map(|n| n.to_string()).unwrap_or_default());
    let draw = |line: Numbered, label: String, code: Vec<Span>| {
        let (sign, mark, tone) = match line.sign {
            Sign::Added => ("+ ", Some(LineMark::Added), Tone::Good),
            Sign::Removed => ("- ", Some(LineMark::Removed), Tone::Bad),
            Sign::Unchanged => ("  ", None, Tone::Muted),
        };
        let mut spans = vec![
            Span::new(format!("{label} ")).tone(Tone::Muted),
            Span::new(sign).tone(tone),
        ];
        spans.extend(code);
        CodeLine { spans, mark }
    };
    let lines = numbered(hunk);
    if !paired {
        let rows = lines
            .into_iter()
            .map(|line| {
                let before = line.old.and_then(|_| old.next());
                let after = line.new.and_then(|_| new.next());
                let label = format!("{}{}", number(line.old), number(line.new));
                draw(line, label, after.or(before).unwrap_or_default())
            })
            .collect::<Vec<_>>();
        return view! { <CodeBlock code=rows plain=true/> }.into_any();
    }
    let blank = || CodeLine {
        spans: Vec::new(),
        mark: None,
    };
    let (left, right): (Vec<_>, Vec<_>) = sides(&lines)
        .into_iter()
        .map(|(left, right)| {
            let left = left.map_or_else(blank, |line| {
                draw(line, number(line.old), old.next().unwrap_or_default())
            });
            let right = right.map_or_else(blank, |line| {
                draw(line, number(line.new), new.next().unwrap_or_default())
            });
            (left, right)
        })
        .unzip();
    view! {
        <div class="diff-view-pair">
            <CodeBlock code=left plain=true/>
            <CodeBlock code=right plain=true/>
        </div>
    }
    .into_any()
}

/// What a file's diff says where its lines are not shown.
fn unshown(difference: &Difference) -> String {
    match difference {
        Difference::Lines { .. } => String::new(),
        Difference::Unmeasured { old, new } => {
            format!("Too different to compare: {old} lines before, {new} after.")
        }
        Difference::Binary => "Not text.".to_owned(),
        Difference::Submodule => "A repository of its own.".to_owned(),
        Difference::Unread(skyhook_root::Unread::Workspace(failure)) => {
            crate::workbench::files::failed(failure)
        }
        Difference::Unread(skyhook_root::Unread::Repository(unreadable)) => {
            unreadable.reason.clone()
        }
    }
}
