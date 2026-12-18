//! The account's sessions as a table: each one's title and state, its product, where it
//! runs and when it was last active, picked by its check. A page of its source, which
//! sorts it and is asked for more.

use std::collections::BTreeSet;

use leptos::prelude::*;
use skyhook_display::{SortKey, identity::SessionId};

use crate::listing::{Collection, Line, Shown, Standing};

use super::{
    Cell, Choose, Column, Content, DataTable, Frame, More, Row, Sorted, Span, Tone, Width, by_key,
    session_row::glyph,
};

/// The ink of a standing's words.
pub(super) fn tone(standing: Standing) -> Tone {
    match standing {
        Standing::NeedsYou => Tone::Warn,
        Standing::Working => Tone::Accent,
        Standing::Failed => Tone::Bad,
        Standing::Stopped => Tone::Muted,
        Standing::Idle => Tone::Muted,
        Standing::Waiting => Tone::Second,
    }
}

/// `line`'s row, checked or not; what it says of the time is told as `now` passes.
fn row(
    collection: &Collection,
    line: &Line,
    now: Signal<i64>,
    checked: bool,
    on_pick: Callback<(SessionId, bool)>,
) -> Row {
    let shown = &line.shown;
    let told = |tell: fn(&Shown, i64) -> String, tone: Tone| {
        let shown = shown.clone();
        let words = Memo::new(move |_| tell(&shown, now.get()));
        Cell::of(Content::Live(Signal::derive(move || {
            vec![Span::new(words.get()).tone(tone)]
        })))
    };
    let cells = collection.columns().map(|(_, key)| match key {
        SortKey::Title => Cell::of(Content::Text {
            spans: vec![Span::new(line.title.clone()).strong()],
            sub: None,
            glyph: Some(glyph(shown.standing)),
            badge: None,
            tags: Vec::new(),
        }),
        SortKey::Product => Cell::of(Content::Text {
            spans: vec![Span::new(line.product.clone()).tone(Tone::Muted)],
            sub: None,
            glyph: None,
            badge: line.badge.clone(),
            tags: Vec::new(),
        }),
        SortKey::Place => Cell::text(match &shown.place.path {
            Some(path) => vec![
                Span::new(format!("{} ", shown.place.name)),
                Span::new(path.clone()).mono().tone(Tone::Muted),
            ],
            None => vec![Span::new(shown.place.name.clone()).tone(Tone::Muted)],
        }),
        SortKey::State => told(Shown::words, tone(shown.standing)),
        SortKey::LastActive => told(Shown::when, Tone::Muted),
    });
    let session = line.detail.id;
    Row {
        href: Some(line.detail.to_string()),
        checked,
        on_check: Some(Callback::new(move |next| on_pick.run((session, next)))),
        ..Row::new(session.to_string(), cells.collect())
    }
}

#[component]
pub fn SessionTable(
    collection: &'static Collection,
    #[prop(into)] lines: Signal<Vec<Line>>,
    /// The time what the rows say of the time is said at.
    #[prop(into)]
    now: Signal<i64>,
    #[prop(into)] picked: Signal<BTreeSet<SessionId>>,
    #[prop(into)] on_pick: Callback<(SessionId, bool)>,
    #[prop(into)] on_pick_all: Callback<bool>,
    #[prop(into)] sort: Signal<Option<Sorted>>,
    #[prop(into)] on_sort: Callback<Sorted>,
    #[prop(into)] more: Signal<Option<More>>,
) -> impl IntoView {
    let columns = collection
        .columns()
        .map(|(id, key)| match key {
            SortKey::Title => Column::new(id, collection.item, Width::Fr(2.6)),
            SortKey::Product => Column {
                priority: 3,
                ..Column::new(id, "Product", Width::Px(130))
            },
            SortKey::Place => Column {
                priority: 2,
                ..Column::new(id, "Root", Width::Fr(2.0))
            },
            SortKey::State => Column::new(id, "State", Width::Px(150)),
            SortKey::LastActive => Column {
                right: true,
                priority: 1,
                ..Column::new(id, "Last active", Width::Px(96))
            },
        })
        .map(Column::sorts)
        .collect();
    // Each row made once for each change of its line or its check.
    let rows = by_key(
        move || {
            picked.with(|picked| {
                lines.with(|lines| {
                    (lines.iter())
                        .map(|line| (line.clone(), picked.contains(&line.detail.id)))
                        .collect()
                })
            })
        },
        |(line, _)| line.detail.id.to_string(),
        move |(line, checked)| row(collection, line, now, *checked, on_pick),
    );
    view! {
        <div class="session-table">
            <DataTable
                key=collection.path
                sourced=true
                frame=Frame::Flush
                choose=Choose::Check
                columns=columns
                rows=rows
                sort=sort
                on_sort=on_sort
                more=more
                on_check_all=on_pick_all
            />
        </div>
    }
}
