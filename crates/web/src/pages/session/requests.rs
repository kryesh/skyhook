//! Model requests in the selected order. Open a row to see its attempts and
//! what the request was sent on.

use std::collections::HashSet;

use leptos::prelude::*;
use skyhook_display::provider::protocol::UsageTotals;
use skyhook_display::session::{ModelPurpose, RequestPhase, RequestRow, RequestSeq, RequestStatus};
use skyhook_display::words::Precision;
use skyhook_display::{Direction, RequestColumn, words};

use crate::components::{
    Action, Cell, CodeLine, Column, Content, DataTable, Detail, Frame, Glyph, Pair, Row, Sorted,
    Span, Tone, Variant, Width, by_key,
};
use crate::conversation::Time;
use crate::workbench::requests;

use super::Shown;
use super::paged::Paged;

/// How the requests table is sorted, kept for the session's visit.
#[derive(Clone, Copy)]
pub struct Choice {
    sort: RwSignal<Sorted<RequestColumn>>,
}

impl Choice {
    pub fn new() -> Self {
        Self {
            sort: RwSignal::new(Sorted {
                column: RequestColumn::Number,
                direction: Direction::Descending,
            }),
        }
    }
}

#[component]
pub fn RequestsView() -> impl IntoView {
    let shown = expect_context::<Shown>();
    let live = shown.live;
    let choice = shown.bench.requests;
    let (paged, list) = Paged::<RequestRow>::agent(shown, super::AgentTab::Requests, move || {
        Some(choice.sort.get())
    });
    paged.follow(move |agent, snapshot, record| {
        if let Some((_, applied)) = record {
            for (seq, request) in snapshot.changed_requests(applied) {
                if &request.agent == agent {
                    paged.moved((seq, request.clone()));
                }
            }
        } else if let Some(latest) = snapshot.requests.latest(agent)
            && let Some(request) = snapshot.requests.get(latest)
        {
            paged.moved((latest, request.clone()));
        }
    });
    // The displayed number restarts per agent; the request sequence doesn't.
    let open = RwSignal::new(HashSet::<RequestSeq>::new());
    let rows = by_key(
        move || {
            let open = open.read();
            paged.held.with(|held| {
                (held.iter().flat_map(|held| held.rows()))
                    .map(|row| (row.clone(), open.contains(&row.0)))
                    .collect::<Vec<_>>()
            })
        },
        |(row, _)| row.1.number.to_string(),
        move |(row, opened)| request_row(row, *opened, open, live),
    );
    let right = |column: Column<RequestColumn>| Column {
        right: true,
        ..column
    };
    let columns = vec![
        Column::new("No.", Width::Px(44)).sorts(RequestColumn::Number),
        Column::new("For", Width::Px(110)),
        Column::new("Sent", Width::Px(84)),
        Column::new("State", Width::Fr(1.6)).sorts(RequestColumn::State),
        right(Column::new("Attempts", Width::Px(76)).sorts(RequestColumn::Attempts)),
        right(Column::new("Input (uncached)", Width::Px(150)).sorts(RequestColumn::Input)),
        right(Column::new("Output", Width::Px(70)).sorts(RequestColumn::Output)),
        right(Column::new("Context", Width::Px(80))),
        right(Column::new("Time", Width::Px(72)).sorts(RequestColumn::Took)),
    ];
    view! {
        <div class="session-list" node_ref=list.node on:scroll=move |_| list.scrolled()>
            <DataTable
                columns=columns
                rows=rows
                key="requests"
                on:scroll=move |_| list.scrolled()
                frame=Frame::Flush
                dense=true
                sourced=true
                footer=move || paged.footer()
                sort=choice.sort
                on_sort=move |sorted| choice.sort.set(sorted)
            />
        </div>
    }
}

/// A request's row, opened or not.
fn request_row(
    row: &RequestRow,
    opened: bool,
    open: RwSignal<HashSet<RequestSeq>>,
    live: super::Live,
) -> Row {
    let (seq, request) = row;
    let seq = *seq;
    let number = request.number.0.get();
    let status = request.phase.status();
    let glyph = match status {
        RequestStatus::Pending => Glyph::Pending,
        RequestStatus::Receiving | RequestStatus::Retrying { .. } => Glyph::Working,
        RequestStatus::Failed => Glyph::Failed,
        RequestStatus::Interrupted => Glyph::Paused,
        RequestStatus::Completed => Glyph::Done,
    };
    let none = || Cell::text([Span::new("—").mono().tone(Tone::Muted)]);
    let mut usage = UsageTotals::default();
    usage.add(request.usage);
    let read = usage.all_input();
    let input = match read {
        0 => none(),
        _ => Cell::text([Span::new(words::input(&usage)).mono()]),
    };
    let output = match usage.output_tokens {
        0 => none(),
        out => Cell::text([Span::new(words::count(out)).mono()]),
    };
    let context = match requests::context(request) {
        Some(share) => {
            let tone = if requests::crowded(share) {
                Tone::Warn
            } else {
                Tone::Current
            };
            Cell::text([Span::new(format!("{share}%")).mono().tone(tone)])
        }
        None => none(),
    };
    let took = match request.took_millis() {
        Some(ms) => Cell::text([Span::new(words::duration(ms)).mono()]),
        None => Cell::text([Span::time(Time::Since(request.requested_millis))
            .mono()
            .tone(Tone::Accent)]),
    };
    let attempts_tone = if request.attempts > 1 {
        Tone::Warn
    } else {
        Tone::Current
    };
    let purpose = request.purpose.word();
    let cells = vec![
        Cell::text([Span::new(number.to_string()).mono().tone(Tone::Muted)]),
        Cell::text([Span::new(purpose).tone(match request.purpose {
            ModelPurpose::Compaction => Tone::Info,
            ModelPurpose::Agent => Tone::Current,
        })]),
        Cell::text([Span::new(crate::page::local_time(
            request.requested_millis,
            Precision::Seconds,
        ))
        .mono()
        .tone(Tone::Muted)]),
        Cell::of(Content::State(glyph, Some(status.label()))),
        Cell::text([Span::new(request.attempts.to_string())
            .mono()
            .tone(attempts_tone)]),
        input,
        output,
        context,
        took,
    ];
    let mut detail = Vec::new();
    if opened {
        let lines: Vec<CodeLine> = request
            .failures()
            .map(|line| {
                let label = line.label();
                let mut spans = Vec::new();
                if !label.is_empty() {
                    spans.push(Span::new(format!("{label:<12}   ")).tone(Tone::Muted));
                }
                spans.push(Span::new(line.error()));
                spans.extend(
                    line.waited()
                        .map(|waited| Span::new(format!("   {waited}")).tone(Tone::Muted)),
                );
                CodeLine { spans, mark: None }
            })
            .collect();
        if !lines.is_empty() {
            detail.push(Detail::Code { lines, plain: true });
        }
        let model = request.profile.name.to_string();
        let sent = match &request.mode {
            Some(mode) => format!("{model} in {mode}"),
            None => model,
        };
        detail.push(Detail::Facts {
            rows: vec![Pair::new("Model", vec![Span::new(sent)])],
            inline: true,
            label_width: 96,
        });
        if let RequestPhase::Completed {
            reply: Some(reply), ..
        } = request.phase
        {
            detail.push(Detail::Actions(vec![Action {
                on_press: Some(Callback::new(move |()| live.reveal(reply.into(), seq))),
                ..Action::new("Show reply", Variant::Text)
            }]));
        }
    }
    Row {
        open: opened,
        detail,
        opens: true,
        on_toggle: Some(Callback::new(move |to: bool| {
            open.update(|open| {
                if to {
                    open.insert(seq);
                } else {
                    open.remove(&seq);
                }
            })
        })),
        ..Row::new(number.to_string(), cells)
    }
}
