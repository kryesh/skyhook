//! The model requests of the agent watched: a table its source pages in the order its
//! reader sorts it by, each row kept as the session moves its request, a new one leading
//! where the table reads newest first; a row opens onto its runs of attempts and what it
//! was sent on.

use std::collections::HashSet;

use leptos::prelude::*;
use skyhook_display::identity::AgentId;
use skyhook_display::provider::protocol::UsageTotals;
use skyhook_display::remote::Viewer;
use skyhook_display::session::{
    ModelPurpose, RequestPhase, RequestRow, RequestSeq, SessionEvent, SortedPage, SortedStart,
};
use skyhook_display::words::Precision;
use skyhook_display::{Load, Refusal, RequestAt, RequestColumn, Want, words};

use crate::components::{
    Action, Cell, CodeLine, Column, Content, DataTable, Detail, Frame, Glyph, Pair, Row, Sorted,
    Span, Tone, Variant, Width, by_key,
};
use crate::conversation::Time;
use crate::table::{Direction, SortKey};
use crate::workbench::requests::{self, Standing};

use super::Shown;
use super::paged::{Batch, Paged, Source};

/// How the requests table is sorted, kept for the session's visit.
#[derive(Clone, Copy)]
pub struct Choice {
    sort: RwSignal<Sorted>,
}

impl Choice {
    pub fn new() -> Self {
        Self {
            sort: RwSignal::new(Sorted {
                column: RequestColumn::Number.to_string(),
                direction: Direction::Descending,
            }),
        }
    }
}

/// An agent's requests in an order.
#[derive(Clone, PartialEq)]
struct Requests {
    agent: AgentId,
    column: RequestColumn,
    direction: Direction,
}

impl Source for Requests {
    type Row = RequestRow;

    fn newest_first(&self) -> bool {
        self.column == RequestColumn::Number && self.direction == Direction::Descending
    }

    fn frontier(&self, live: &super::Live) -> Option<u64> {
        live.snapshot.with_untracked(|snapshot| {
            let ledger = &snapshot.as_ref()?.requests;
            Some(ledger.get(ledger.latest(&self.agent)?)?.number.0.get())
        })
    }

    fn read(
        &self,
        viewer: Viewer,
        after: Option<RequestAt>,
        count: usize,
    ) -> impl Future<Output = Result<Batch<RequestRow>, Refusal>> + 'static {
        let start = after.map_or(SortedStart::First(self.column), SortedStart::After);
        let load = Load {
            agent: self.agent.clone(),
            want: Want::Requests(SortedPage {
                start,
                direction: self.direction,
            }),
            page: 0,
            list: count,
        };
        async move {
            let loaded = viewer.call(load).await?;
            match loaded.read {
                skyhook_display::Read::Requests(_, rows, next) => Ok((rows, next)),
                _ => Ok((Vec::new(), None)),
            }
        }
    }
}

#[component]
pub fn RequestsView() -> impl IntoView {
    let shown = expect_context::<Shown>();
    let live = shown.live;
    let choice = shown.bench.requests;
    let (paged, list) = Paged::agent(shown, super::AgentTab::Requests, move |agent| {
        let sort = choice.sort.get();
        Some(Requests {
            agent,
            column: sort.column.parse().ok()?,
            direction: sort.direction,
        })
    });
    paged.follow(move |source, snapshot, record| {
        let ledger = &snapshot.requests;
        let Some(latest) = ledger.latest(&source.agent) else {
            return;
        };
        let Some(request) = ledger.get(latest) else {
            return;
        };
        if record.is_none_or(|record| {
            request.phased == record.sequence
                || matches!(record.event, SessionEvent::Usage { request, .. } if request == latest)
        }) {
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
    let sorted =
        |key: RequestColumn, title: &str, width| Column::new(key.as_str(), title, width).sorts();
    let right = |column: Column| Column {
        right: true,
        ..column
    };
    let columns = vec![
        sorted(RequestColumn::Number, "No.", Width::Px(44)),
        Column::new("for", "For", Width::Px(110)),
        Column::new("sent", "Sent", Width::Px(84)),
        sorted(RequestColumn::State, "State", Width::Fr(1.6)),
        right(sorted(RequestColumn::Attempts, "Attempts", Width::Px(76))),
        right(sorted(
            RequestColumn::Input,
            "Input (uncached)",
            Width::Px(150),
        )),
        right(sorted(RequestColumn::Output, "Output", Width::Px(70))),
        right(Column::new("context", "Context", Width::Px(80))),
        right(sorted(RequestColumn::Took, "Time", Width::Px(72))),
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
                sort=Signal::derive(move || Some(choice.sort.get()))
                on_sort=move |sorted: Sorted| choice.sort.set(sorted)
            />
            {paged.footer("session-list-more session-list-more-end", move |source| {
                live.snapshot.track();
                source.frontier(&live).unwrap_or_default()
            })}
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
    let (standing, said) = requests::standing(request);
    let glyph = match standing {
        Standing::Pending => Glyph::Pending,
        Standing::Receiving | Standing::Retrying => Glyph::Working,
        Standing::Failed => Glyph::Failed,
        Standing::Interrupted => Glyph::Paused,
        Standing::Completed => Glyph::Done,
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
    let attempts_tone = if requests::retried(request) {
        Tone::Warn
    } else {
        Tone::Current
    };
    let purpose = requests::purpose(request);
    let cells = vec![
        Cell::text([Span::new(number.to_string()).mono().tone(Tone::Muted)])
            .sorted(SortKey::Number(number as f64)),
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
        Cell::of(Content::State(glyph, Some(said))),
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
        let lines: Vec<CodeLine> = (requests::attempts(request).into_iter())
            .map(|line| {
                let mut spans = vec![
                    Span::new(format!("{:<12}", line.which)).tone(Tone::Muted),
                    Span::new(format!("   {}", line.came)),
                ];
                spans.extend(
                    line.waited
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
