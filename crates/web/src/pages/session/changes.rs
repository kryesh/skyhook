//! The workspace's uncommitted changes: the files that differ from `HEAD` beside their
//! diffs, with a way to each file in the editor.

use std::collections::HashSet;

use leptos::prelude::*;
use skyhook_base::bounded::Bounded;
use skyhook_base::path::TargetPath;
use skyhook_base::workspace::{
    Diffed, Difference, FileDiff, Hunk, LINES, LineEnd, MAX_LINES, Sign, Unread,
};
use skyhook_display::code::Language;

use crate::components::{
    Button, ChangeMark, CodeBlock, CodeLine, Disclosure, DisclosureStyle, LineMark, ListBeside,
    ListLayout, Mark, Notice, NoticeTone, Segment, Segmented, Size, Span, Tone, Variant, coloured,
};
use crate::workbench::changes::{Numbered, header, numbered, sides};
use crate::workbench::counted;
use crate::workbench::files::{refused, relative};

use super::Shown;
use super::workspace::{Workspace, root};

#[component]
pub fn ChangesView(workspace: Workspace, on_open: Callback<String>) -> impl IntoView {
    // Keep the list mounted as individual files change, not a copy of every hunk.
    let answer = Memo::new(move |_| {
        workspace.details(|held| {
            Some(match held?.answer() {
                Ok(diff) => Ok(matches!(diff, Diffed::Files { .. })),
                Err(refusal) => Err(refused(refusal)),
            })
        })
    });
    move || match answer.get() {
        Some(Err(refused)) => view! {
            <div class="diff-view-notice"><Notice tone=NoticeTone::Bad lines=vec![refused]/></div>
        }
        .into_any(),
        Some(Ok(false)) => view! {
            <div class="diff-view-notice">
                <Notice boxed=false lines=vec!["Not in a repository.".to_owned()]/>
            </div>
        }
        .into_any(),
        Some(Ok(true)) => view! { <DiffView workspace=workspace on_open=on_open/> }.into_any(),
        None => ().into_any(),
    }
}

#[component]
fn ChangeList(workspace: Workspace, keys: Memo<Vec<String>>, root: Memo<String>) -> impl IntoView {
    let totals = Memo::new(move |_| {
        workspace.details(|held| {
            held?.files().map(|files| {
                (files.iter()).fold((0, 0), |(added, removed), file| match file.difference {
                    Difference::Lines {
                        added: more,
                        removed: fewer,
                        ..
                    } => (added + more, removed + fewer),
                    _ => (added, removed),
                })
            })
        })
    });
    view! {
        <nav class="change-list">
            {move || totals.get().map(|(added, removed)| view! {
                <div class="change-list-head">
                    <span class="change-list-title">"Uncommitted"</span>
                    <span class="change-list-added">{format!("+{added}")}</span>
                    <span class="change-list-removed">{format!("−{removed}")}</span>
                </div>
            })}
            <For each=move || keys.get() key=Clone::clone let:path>
                {
                    let name = path.clone();
                    let marked = path.clone();
                    let mark = Memo::new(move |_| workspace.details(|held| Some(Mark::from(held?.file(&marked)?.mark))));
                    view! {
                        <button type="button" data-sk-hover="true" class="change-list-file" on:click=move |_| workspace.reveal.set(Some(path.clone()))>
                            {move || mark.get().map(|mark| view! { <ChangeMark mark=mark/> })}
                            <span class="change-list-path">{move || relative(&root.get(), &name)}</span>
                        </button>
                    }
                }
            </For>
        </nav>
    }
}

/// The id of the diff of the file at `path`.
fn diff_id(path: &str) -> String {
    format!("diff-{}", crate::components::slug(path))
}

/// The diffs of the files that differ, each opened and closed by its reader.
#[component]
fn DiffView(workspace: Workspace, on_open: Callback<String>) -> impl IntoView {
    let shown = expect_context::<Shown>();
    let closed = RwSignal::new(HashSet::<String>::new());
    let root = Memo::new(move |_| root(shown).unwrap_or_default());
    let keys = Memo::new(move |_| {
        let keys = workspace.details(|held| {
            held?.files().map(|files| {
                (files.iter())
                    .map(|file| file.path.as_str().to_owned())
                    .collect::<Vec<_>>()
            })
        });
        keys.unwrap_or_default()
    });
    let cut = Memo::new(move |_| workspace.details(|held| held.is_some_and(|diff| diff.more())));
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
        Segment::new(false, "Unified"),
        Segment::new(true, "Side by side"),
    ];
    view! {
        <ListBeside list=move || view! { <ChangeList workspace=workspace keys=keys root=root/> } layout=ListLayout::Stack(260)>
            <section class="diff-view">
                <div class="diff-view-head">
                    <span class="diff-view-headline">{move || counted(keys.with(Vec::len) as u64, "file changed", "files changed")}</span>
                    <Segmented
                        options=layouts
                        value=workspace.sides
                        size=Size::Row
                        on_change=move |value| workspace.sides.set(value)
                    />
                    <Button label="Collapse all" variant=Variant::Neutral size=Size::Row on_press=collapse/>
                </div>
                {move || cut.get().then(|| view! {
                    <div class="diff-view-cut">"More changed files not shown."</div>
                })}
                <For each=move || keys.get() key=Clone::clone let:path>
                    <FileDiffView path=path root=root closed=closed workspace=workspace on_open=on_open/>
                </For>
            </section>
        </ListBeside>
    }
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
            workspace.details(|held| {
                let file = held.and_then(|held| held.file(&path));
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
    let mark =
        Memo::new(move |_| file.with(|file| file.as_ref().map(|file| Mark::from(file.mark))));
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
                    <Disclosure open=open summary=summary meta=meta controls=body_id.clone() style=DisclosureStyle::Panel on_toggle=toggle/>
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
        Difference::Lines { .. } | Difference::Omitted => String::new(),
        Difference::Unmeasured { old, new } => {
            format!("Too different to compare: {old} lines before, {new} after.")
        }
        Difference::Binary => "Not text.".to_owned(),
        Difference::Submodule => "A repository of its own.".to_owned(),
        Difference::Unread(Unread::Workspace(failure)) => crate::workbench::files::failed(failure),
        Difference::Unread(Unread::Repository(unreadable)) => unreadable.reason.clone(),
    }
}
