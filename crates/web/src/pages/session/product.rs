//! A view a session's product draws, as its product supplies it and again each time it is
//! another, with what its reader has opened: its facts, its pipeline, its panels and its
//! sections, one strip of tabs over the open section's records, which its product pages and
//! sorts. Everything shown is the page's own: nothing here knows any product.

use std::sync::Arc;

use leptos::prelude::*;
use skyhook_display::Supplied;
use skyhook_display::product::page::{
    self as page, Cell as PageCell, Disclosed, FactValue, Panel, Section, SectionKey, Stage,
    StageState, Toggle, Weight,
};

use crate::components::{
    Cell, Column, DataTable, Detail, Frame, Glyph, KeyValue, Meter, More, Notice, NoticeTone, Pair,
    Readout, Row, SectionLabel, Sorted, Span, StateGlyph, Tab, TabAside, Tabs, Tone, Width, by_key,
};
use crate::workbench::product::{self, Part};

use super::Shown;

/// What a reader opened of each of the session's views, kept for the session's visit.
pub type Opened = RwSignal<std::collections::HashMap<usize, Disclosed>>;

#[component]
pub fn ProductPage(view: usize, opened: Opened) -> impl IntoView {
    let shown = expect_context::<Shown>();
    let live = shown.live;
    // A view first shown opens its page's first section, which the first page settles.
    let open = Memo::new(move |_| {
        opened.with(|opened| opened.get(&view).cloned().unwrap_or_else(Disclosed::first))
    });
    // The page still answers the previous subscription until the new one supplies it.
    let delivered = RwSignal::new(Disclosed::default());
    // Only a reader's toggle or a new viewer asks for a subscription. Reflecting the
    // section the subscription already opened must not ask for the page a second time.
    let toggled = Trigger::new();
    let toggle = move |toggle: Toggle| {
        if !product::ready(&delivered.read_untracked(), &open.read_untracked(), &toggle) {
            return;
        }
        opened.update(|opened| opened.entry(view).or_default().apply(&toggle));
        toggled.notify();
    };
    let page = RwSignal::new_local(None);
    let tasks = crate::page::Tasks::here();
    Effect::new(move |_| {
        tasks.end();
        toggled.track();
        let Some(viewer) = live.joined() else {
            return;
        };
        let disclosed = open.get_untracked();
        tasks.spawn(async move {
            let mut first = Some(disclosed.clone());
            let (mut supplied, mut subscription) =
                match viewer.subscribe_page(view, disclosed).await {
                    Ok(followed) => followed,
                    Err(refusal) => {
                        page.try_set(Some(Err(refusal.to_string())));
                        return;
                    }
                };
            loop {
                let answer = match supplied {
                    Supplied::Page(page) => {
                        if let Some(requested) = first.take() {
                            let initial = requested == Disclosed::first();
                            let settled = requested.settled(&page);
                            if initial {
                                opened.try_update(|opened| {
                                    opened.entry(view).or_insert_with(|| settled.clone());
                                });
                            }
                            delivered.try_set(settled);
                        }
                        Ok(page)
                    }
                    Supplied::Failed(refusal) => Err(refusal.to_string()),
                };
                page.try_set(Some(answer));
                let Ok(next) = subscription.recv().await else {
                    break;
                };
                supplied = next;
            }
        });
    });
    let now = shown.now;
    // Keep the section tables mounted as pages arrive. Other parts draw their own
    // contents whenever the product changes them.
    let shape = Memo::new(move |_| {
        page.with(|page| match page {
            Some(Ok(page)) => Some(Ok(product::parts(page)
                .iter()
                .map(|part| matches!(part, Part::Sections(_)))
                .collect::<Vec<_>>())),
            Some(Err(failed)) => Some(Err(failed.clone())),
            None => None,
        })
    });
    let part = move |at: usize| {
        Memo::new(move |_| {
            page.with(|page| match page {
                Some(Ok(page)) => product::parts(page).get(at).map(Owned::of),
                _ => None,
            })
        })
    };
    move || match shape.get() {
        Some(Ok(shape)) => view! {
            <div class="product-page">
                {shape.into_iter().enumerate().map(|(at, table)| {
                    let part = part(at);
                    if table {
                        let sections = Signal::derive(move || match part.get() {
                            Some(Owned::Sections(sections)) => sections,
                            _ => Vec::new(),
                        });
                        view! { <Sections sections open delivered toggle/> }.into_any()
                    } else {
                        (move || part.get().map(|part| part.view(now))).into_any()
                    }
                }).collect_view()}
            </div>
        }
        .into_any(),
        Some(Err(failed)) => view! {
            <div class="product-notice"><Notice tone=NoticeTone::Bad lines=vec![failed]/></div>
        }
        .into_any(),
        None => ().into_any(),
    }
}

/// A part of the page as the page last held it.
#[derive(Clone, Debug, PartialEq)]
enum Owned {
    Facts(Vec<Vec<page::Fact>>),
    Pipeline(Vec<Stage>),
    Panels(Vec<Panel>),
    Sections(Vec<Section>),
}

impl Owned {
    fn of(part: &Part<'_>) -> Self {
        match part {
            Part::Facts(lines) => Self::Facts(lines.iter().map(|line| line.to_vec()).collect()),
            Part::Pipeline(stages) => Self::Pipeline(stages.to_vec()),
            Part::Panels(panels) => Self::Panels(panels.to_vec()),
            Part::Sections(sections) => {
                Self::Sections(sections.iter().map(|section| (*section).clone()).collect())
            }
        }
    }

    /// The part drawn, its moments told at `now`; sections are drawn by [`Sections`].
    fn view(self, now: Signal<i64>) -> AnyView {
        match self {
            Self::Facts(lines) => view! {
                <div class="product-facts">
                    {lines.into_iter().map(|line| {
                        // Only a moment reads the clock: a line of none is drawn once.
                        let timed = line.iter().any(|fact| matches!(fact.value, FactValue::Since(_)));
                        let rows = Memo::new(move |_| {
                            let now = if timed { now.get() } else { 0 };
                            (line.iter())
                                .map(|fact| {
                                    let value = match &fact.value {
                                        FactValue::Cell(cell) => span(cell),
                                        FactValue::Since(moment) => Span::new(moment.told(now, &chrono::Local)),
                                    };
                                    Pair::new(fact.label.clone(), [value])
                                })
                                .collect::<Vec<_>>()
                        });
                        move || view! { <KeyValue rows=rows.get() inline=true/> }
                    }).collect_view()}
                </div>
            }
            .into_any(),
            Self::Pipeline(stages) => pipeline(&stages).into_any(),
            Self::Panels(panels) => {
                // Reserve the widest monospaced value beside every bar, even across panels.
                let chars = panels.iter()
                    .filter(|panel| panel.metered())
                    .flat_map(|panel| &panel.rows)
                    .flat_map(|row| &row.values)
                    .map(|value| value.text.chars().count())
                    .max()
                    .unwrap_or_default();
                view! {
                    <div class="product-panels" style:--meter-value-width=format!("{chars}ch")>
                        {panels.iter().map(panel).collect_view()}
                    </div>
                }
                .into_any()
            }
            Self::Sections(_) => ().into_any(),
        }
    }
}

/// A cell's words in its tone and weight.
fn span(cell: &PageCell) -> Span {
    toned(cell, &cell.text)
}

/// `text` in `cell`'s tone and weight.
fn toned(cell: &PageCell, text: &str) -> Span {
    let span = Span::new(text).tone(tone(cell.tone));
    match cell.weight {
        Weight::Strong => span.strong(),
        Weight::Regular => span,
    }
}

fn tone(tone: page::Tone) -> Tone {
    match tone {
        page::Tone::Normal => Tone::Normal,
        page::Tone::Muted => Tone::Muted,
        page::Tone::Accent => Tone::Accent,
        page::Tone::Success => Tone::Good,
        page::Tone::Warning => Tone::Warn,
        page::Tone::Caution => Tone::Caution,
        page::Tone::Error => Tone::Bad,
    }
}

fn pipeline(stages: &[Stage]) -> impl IntoView + use<> {
    let stages = stages.to_vec();
    view! {
        <ol class="product-pipeline">
            {stages.into_iter().map(|stage| {
                let (glyph, class) = match stage.state {
                    StageState::Done => (Glyph::Done, "product-stage product-stage-done"),
                    StageState::Active => (Glyph::Working, "product-stage product-stage-active"),
                    StageState::Waiting => (Glyph::Waiting, "product-stage product-stage-waiting"),
                    StageState::Pending => (Glyph::Pending, "product-stage product-stage-pending"),
                    StageState::Incomplete => (Glyph::Incomplete, "product-stage product-stage-incomplete"),
                };
                view! {
                    <li class=class>
                        <span class="product-stage-label"><StateGlyph glyph=glyph size=10/>{stage.label}</span>
                        <span class="product-stage-value">{stage.value}</span>
                    </li>
                }
            }).collect_view()}
        </ol>
    }
}

fn panel(panel: &Panel) -> impl IntoView + use<> {
    let id = format!("panel-{}", crate::components::slug(&panel.title));
    let metered = panel.metered();
    let values = panel.value_columns().max(1);
    let value_width = if panel.columns.is_empty() {
        "30px"
    } else {
        "76px"
    };
    let content = if metered {
        "minmax(0, min(44%, 152px)) minmax(32px, 1fr)"
    } else {
        "minmax(0, 1fr)"
    };
    let grid = format!("{content} repeat({values}, minmax({value_width}, max-content))");
    let total = panel
        .total
        .map(|total| view! { <span class="product-panel-total">{total}</span> });
    let head = match panel.columns.is_empty() {
        true => view! {
            <div class="product-panel-head">
                <SectionLabel text=panel.title.clone() id=id.clone()/>
                {total}
            </div>
        }
        .into_any(),
        false => {
            let span = if metered { 2 } else { 1 };
            view! {
                <div class="product-panel-heads">
                    <span class="product-panel-title" style:grid-column=format!("span {span}")>
                        <SectionLabel text=panel.title.clone() id=id.clone()/>
                        {total}
                    </span>
                    {panel.columns.iter().map(|column| view! {
                        <span class="product-panel-column"><SectionLabel text=column.clone() level=None/></span>
                    }).collect_view()}
                </div>
            }
            .into_any()
        }
    };
    let rows = (panel.rows.iter())
        .map(|row| {
            view! {
                <div class="product-panel-row">
                    <span class="product-panel-label" style:padding-left=format!("{}px", u32::from(row.depth) * 14)>{row.label.clone()}</span>
                    {metered.then(|| view! {
                        <span class="product-panel-meter">
                            {row.meter.map(|meter| view! {
                                <Meter value=meter.value as f64 total=meter.total as f64 from_end=true readout=Readout::None/>
                            })}
                        </span>
                    })}
                    {row.values.iter().map(|value| view! {
                        <span class="product-panel-value" class:product-panel-strong=value.weight == Weight::Strong style:color=tone(value.tone).ink()>{value.text.clone()}</span>
                    }).collect_view()}
                </div>
            }
        })
        .collect_view();
    view! {
        <section aria-labelledby=id class="product-panel" style:grid-template-columns=grid>
            {head}
            {rows}
        </section>
    }
}

/// Consecutive sections: one strip of tabs, each with its count and note, over the open
/// section's records.
#[component]
fn Sections(
    #[prop(into)] sections: Signal<Vec<Section>>,
    delivered: RwSignal<Disclosed>,
    open: Memo<Disclosed>,
    toggle: impl Fn(Toggle) + Copy + Send + Sync + 'static,
) -> impl IntoView {
    let active = Memo::new(move |_| {
        sections.with(|sections| {
            open.with(|open| {
                (sections.iter())
                    .map(|section| &section.key)
                    .find(|key| open.limit(key).is_some())
                    .cloned()
            })
        })
    });
    let tabs = Signal::derive(move || {
        sections.with(|sections| {
            (sections.iter())
                .map(|section| Tab {
                    count: Some(section.total),
                    note: (section.summary.as_ref()).map(|note| TabAside::Words(span(note))),
                    ..Tab::new(section.key.clone(), section.title.clone())
                })
                .collect::<Vec<_>>()
        })
    });
    let pick = move |key: SectionKey| {
        let current = active.get_untracked();
        if current.as_ref() == Some(&key) {
            return;
        }
        if let Some(current) = current {
            toggle(Toggle::Section(current));
        }
        toggle(Toggle::Section(key));
    };
    let current = Memo::new(move |_| {
        let key = active.get()?;
        sections.with(|sections| product::table(sections, &key, &delivered.read()).cloned())
    });
    // Only a change of section mounts a table, not new rows or detail in the same one.
    let table = Memo::new(move |_| current.read().as_ref().map(|section| section.key.clone()));
    view! {
        <section class="product-sections">
            <Tabs
                tabs=tabs
                active=active
                on_pick=pick
            />
            {move || table.get().map(|key| records(key, current, open, toggle))}
        </section>
    }
}

/// An open section's records: a table its product sorts and pages, each record opening
/// onto the detail its product supplies once it is open. The table stands while its
/// section is open, its rows read from the section as each page is pushed.
fn records(
    key: SectionKey,
    current: Memo<Option<Section>>,
    open: Memo<Disclosed>,
    toggle: impl Fn(Toggle) + Copy + Send + Sync + 'static,
) -> impl IntoView {
    let columns = current.with_untracked(|section| {
        let Some(section) = section else {
            return Vec::new();
        };
        let widths = product::widths(section);
        (section.columns.iter().zip(widths).enumerate())
            .map(|(at, (column, width))| Column {
                sort: column.sort.map(|_| at),
                right: product::right(column.align),
                priority: u32::from(column.priority),
                ..Column::new(
                    column.title.clone(),
                    match width {
                        product::Width::Px(px) => Width::Px(px),
                        product::Width::Rest => Width::Fr(1.0),
                    },
                )
            })
            .collect()
    });
    let rows = {
        let key = key.clone();
        by_key(
            move || {
                current
                    .read()
                    .as_ref()
                    .map_or_else(Vec::new, |section| section.records.clone())
            },
            |record| record.key.0.clone(),
            move |record| record_row(&key, record, toggle),
        )
    };
    let sort = {
        let key = key.clone();
        Signal::derive(move || {
            let (column, direction) = open.with(|open| open.sort(&key))?;
            Some(Sorted { column, direction })
        })
    };
    let on_sort = {
        let key = key.clone();
        move |sorted: Sorted<usize>| toggle(Toggle::Sort(key.clone(), sorted.column))
    };
    let table = key.0.to_string();
    let none = Memo::new(move |_| {
        current.with(|section| section.as_ref().is_some_and(|section| section.total == 0))
    });
    let on_more = Callback::new(move |()| toggle(Toggle::More(key.clone())));
    let more = Signal::derive(move || {
        current.read().as_ref().map(|section| More {
            shown: section.records.len() as u64,
            total: section.total,
            on_more,
        })
    });
    view! {
        <DataTable
            columns=columns
            rows=rows
            key=table
            frame=Frame::Flush
            dense=true
            sourced=true
            sort=sort
            on_sort=on_sort
            more=more
            footer=move || view! {
                {move || none.get().then(|| view! { <p class="product-none">"none"</p> })}
            }
        />
    }
}

/// A record's row, opening onto its detail once its product supplies it, which asks for
/// more of its entries as its end scrolls near.
fn record_row(
    section: &SectionKey,
    record: &page::Record,
    toggle: impl Fn(Toggle) + Copy + Send + Sync + 'static,
) -> Row {
    let cells = (record.cells.iter())
        .map(|cell| Cell::text([span(cell)]))
        .collect();
    let (section, key) = (section.clone(), record.key.clone());
    let mut detail = Vec::new();
    if let Some(shown) = &record.detail {
        detail.push(Detail::Facts {
            rows: shown.lines.iter().flat_map(detail_rows).collect(),
            inline: false,
            label_width: 96,
        });
        if shown.more {
            let (section, key) = (section.clone(), key.clone());
            detail.push(Detail::More(Arc::new(move || {
                toggle(Toggle::MoreDetail(section.clone(), key.clone()));
            })));
        }
    }
    Row {
        opens: true,
        open: record.detail.is_some(),
        detail,
        on_toggle: Some(Callback::new(move |_: bool| {
            toggle(Toggle::Record(section.clone(), key.clone()));
        })),
        ..Row::new(record.key.0.clone(), cells)
    }
}

/// A detail line's rows, the first under its label.
fn detail_rows(line: &page::Detail) -> Vec<Pair> {
    let mut label = line.label.clone().unwrap_or_default();
    (line.rows().into_iter())
        .map(|row| {
            let spans = row.into_iter().map(|(cell, text)| toned(cell, text));
            Pair::new(std::mem::take(&mut label), spans)
        })
        .collect()
}
