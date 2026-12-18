//! The contents beside a page of the docs: the search above the tree of parts, pages and
//! headings, which typing replaces with the sections found, by page. Each row is drawn once
//! for as long as it is shown, reading its state as it changes, so a row's disclosure keeps
//! its focus as it opens.

use std::collections::HashMap;

use leptos::{html, prelude::*};

use crate::{
    components::{Field, LoadMore, MoreKind, MoreVariant, SectionLabel, Size, TreeRow},
    docs::{
        Contents, Place,
        search::{Piece, Results},
        tree::{self, Current, Row, Toggle},
    },
};

#[component]
pub fn DocsContents(
    place: Place,
    contents: &'static Contents,
    route: Memo<String>,
    active: RwSignal<Option<String>>,
    toggled: RwSignal<HashMap<String, Toggle>>,
    query: RwSignal<String>,
    /// What the query finds.
    results: Memo<Results>,
    /// Told to show the next page of what the query finds.
    on_more: Callback<()>,
) -> impl IntoView {
    let parts = Memo::new(move |_| {
        toggled.with(|toggled| tree::rows(contents, &route.get(), active.get().as_deref(), toggled))
    });
    let mark = Memo::new(move |_| tree::mark(contents, &route.get(), active.get().as_deref()));
    let by_key = Memo::new(move |_| {
        parts.with(|parts| {
            (parts.iter().flat_map(|(_, rows)| rows))
                .map(|row| (row.key.clone(), row.clone()))
                .collect::<HashMap<_, _>>()
        })
    });
    let searching = Memo::new(move |_| query.with(|query| !query.trim().is_empty()));
    let titles = StoredValue::new(
        (contents.pages().into_iter())
            .map(|page| (page.route.clone(), page.title.clone()))
            .collect::<HashMap<_, _>>(),
    );

    let pane = NodeRef::<html::Div>::new();
    // As the mark moves, its row is scrolled into the contents' view.
    Effect::new(move |_| {
        query.track();
        if !searching.get() {
            mark.track();
        }
        request_animation_frame(move || {
            let Some(pane) = pane.get_untracked() else {
                return;
            };
            if searching.get_untracked() {
                pane.set_scroll_top(0);
                return;
            }
            let Ok(Some(row)) = pane.query_selector("[data-marked=\"true\"]") else {
                return;
            };
            let (row, room) = (
                row.get_bounding_client_rect(),
                pane.get_bounding_client_rect(),
            );
            if row.top() < room.top() {
                pane.set_scroll_top(pane.scroll_top() - (room.top() - row.top() + 8.0) as i32);
            } else if row.bottom() > room.bottom() {
                pane.set_scroll_top(
                    pane.scroll_top() + (row.bottom() - room.bottom() + 8.0) as i32,
                );
            }
        });
    });

    let toggle = Callback::new(move |(key, open, on_path): (String, bool, bool)| {
        let mark = mark.get_untracked();
        toggled.update(|toggled| {
            toggled.insert(
                key,
                Toggle {
                    open,
                    mark,
                    on_path,
                },
            );
        });
    });
    let tree = move || {
        view! {
            <For each=move || 0..parts.with(Vec::len) key=|at| *at let:at>
                {
                    let title = parts.with_untracked(|parts| parts.get(at).and_then(|(title, _)| title.clone()));
                    let keys = move || {
                        parts.with(|parts| {
                            (parts.get(at).into_iter().flat_map(|(_, rows)| rows))
                                .map(|row| row.key.clone())
                                .collect::<Vec<_>>()
                        })
                    };
                    view! {
                        <div role="group" class="docs-part">
                            {title.map(|title| view! {
                                <div class="docs-part-title"><SectionLabel text=title level=Some(3)/></div>
                            })}
                            <For each=keys key=Clone::clone let:key>
                                {tree_row(key, by_key, place, toggle)}
                            </For>
                        </div>
                    }
                }
            </For>
        }
    };
    let found = move || {
        (results.get().pages.into_iter())
            .map(|found| {
                let page = titles.with_value(|titles| titles.get(&found.route).cloned().unwrap_or_default());
                let hits = (found.hits.into_iter())
                    .map(|hit| {
                        view! {
                            <a href=place.href(&found.route, hit.anchor.as_deref()) data-sk-hover="true" class="docs-result">
                                <span class="docs-result-heading">{pieces(hit.heading)}</span>
                                <span class="docs-result-excerpt">{pieces(hit.excerpt)}</span>
                            </a>
                        }
                    })
                    .collect_view();
                view! {
                    <div role="group" data-docs-result=found.route class="docs-result-group">
                        <div class="docs-result-page">{page}</div>
                        {hits}
                    </div>
                }
            })
            .collect_view()
    };
    view! {
        <nav data-docs-contents="true" class="docs-contents-pane" aria-label="Documentation">
            <div class="docs-search">
                <Field
                    input_type="search"
                    placeholder="Search docs"
                    value=query
                    size=Size::Toolbar
                    on_change=move |next| query.set(next)
                />
            </div>
            <div node_ref=pane class="docs-contents">
                {move || match searching.get() {
                    false => tree().into_any(),
                    true => view! {
                        {found}
                        {move || results.with(|results| {
                            let (shown, total) = (results.shown() as u64, results.total as u64);
                            match total {
                                0 => view! { <span class="docs-empty">"No results"</span> }.into_any(),
                                _ => view! {
                                    <span class="docs-more">
                                        <LoadMore shown total kind=MoreKind::More variant=MoreVariant::Link on_more/>
                                    </span>
                                }
                                .into_any(),
                            }
                        })}
                    }
                    .into_any(),
                }}
            </div>
        </nav>
    }
}

fn pieces(pieces: Vec<Piece>) -> impl IntoView {
    (pieces.into_iter())
        .map(|piece| match piece.marked {
            true => view! { <mark class="docs-mark">{piece.text}</mark> }.into_any(),
            false => view! { <span>{piece.text}</span> }.into_any(),
        })
        .collect_view()
}

/// The row of `key`, read from the rows as they now stand.
fn tree_row(
    key: String,
    by_key: Memo<HashMap<String, Row>>,
    place: Place,
    toggle: Callback<(String, bool, bool)>,
) -> impl IntoView {
    let row = {
        let key = key.clone();
        Memo::new(move |_| by_key.with(|rows| rows.get(&key).cloned()))
    };
    let Some(first) = row.get_untracked() else {
        return ().into_any();
    };
    let open = Memo::new(move |_| row.with(|row| row.as_ref().is_some_and(|row| row.open)));
    let marked = Memo::new(move |_| row.with(|row| row.as_ref().is_some_and(|row| row.marked)));
    let current = Signal::derive(move || {
        row.with(
            |row| match row.as_ref().map_or(Current::No, |row| row.current) {
                Current::Page => Some("page"),
                Current::Location => Some("location"),
                Current::No => None,
            },
        )
    });
    let toggled = Callback::new(move |next: bool| {
        let on_path = row.with_untracked(|row| row.as_ref().is_some_and(|row| row.on_path));
        toggle.run((key.clone(), next, on_path));
    });
    view! {
        <TreeRow
            title=first.title.clone()
            depth=first.depth
            branch=first.branch
            open=open
            marked=marked
            quiet=first.anchor.is_some()
            href=Some(place.href(&first.route, first.anchor.as_deref()))
            current=current
            on_toggle=Some(toggled)
        />
    }
    .into_any()
}
