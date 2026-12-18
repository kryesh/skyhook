//! Hosts as a table: each one's name, state and load and how many sessions it holds, to
//! browse, each a link to its own view, or to pick one of, those a session cannot start on
//! now shown in their state and not offered. Every host is held, so it sorts here: in the
//! order it is given until a column is chosen, then in the order that column put them in
//! when it was, so a host's load moving does not move its row; a host that comes after
//! goes last.

use leptos::prelude::*;
use skyhook_display::{HostId, Shelter, Site};

use crate::listing::host::{Host, HostState};
use crate::table::{SortKey, order};

use super::{
    Cell, Choose, Column, Content, DataTable, Frame, Glyph, Row, Sorted, Span, Tone, Width,
};

/// What a host's row shows: the host, where its row leads, and where its daemon is got
/// while it is out of date.
#[derive(Clone, Debug, PartialEq)]
pub struct HostLine {
    pub host: Host,
    pub href: Option<String>,
    pub fix: Option<Span>,
}

impl HostLine {
    /// The key its row is drawn and picked by.
    pub fn key(&self) -> String {
        Self::key_of(self.host.id)
    }

    /// The key `host`'s row is drawn and picked by, and its view is addressed by.
    pub fn key_of(host: HostId) -> String {
        match host {
            HostId::Machine(id) => format!("m{}", id.0),
            HostId::Client(id) => format!("c{}", id.0),
        }
    }
}

/// The server's own place, which runs sessions and is no host.
const SERVER: &str = "server";

/// What a host table is for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HostView {
    /// Each row leads to its host.
    #[default]
    Browse,
    /// One row is picked, of those a session can start on.
    Pick,
}

pub fn glyph(state: HostState) -> Glyph {
    match state {
        HostState::Online => Glyph::Online,
        HostState::Offline => Glyph::Offline,
        HostState::Outdated => Glyph::Outdated,
    }
}

fn rank(state: Option<HostState>) -> u32 {
    match state {
        Some(HostState::Online) => 0,
        Some(HostState::Outdated) => 1,
        Some(HostState::Offline) => 2,
        None => 3,
    }
}

/// A row's cells: `name` and `state`, none for the server's place; its load or, where it
/// has none, why; and its sessions.
fn cells(line: Option<&HostLine>, name: &str, sessions: u32, view: HostView) -> Vec<Cell> {
    let state = line.map(|line| line.host.state);
    let attached = line.and_then(|line| line.host.attached());
    let named = Cell::of(Content::Text {
        spans: vec![Span::new(name.to_owned()).strong()],
        sub: attached,
        glyph: None,
        badge: None,
        tags: Vec::new(),
    });
    let mut cells = vec![named.sorted(SortKey::Text(name.to_owned()))];
    if view == HostView::Browse {
        let rank = SortKey::Rank(rank(state));
        cells.push(match state {
            Some(state) => Cell::of(Content::State(glyph(state), None)).sorted(rank),
            None => Cell::text([]).sorted(rank),
        });
    }
    match line.and_then(|line| line.host.load.as_ref()) {
        Some(load) => {
            let cpu = f64::from(load.cpu.percent());
            cells.push(
                Cell::of(Content::Meter {
                    value: cpu,
                    total: 100.0,
                })
                .sorted(SortKey::Number(cpu)),
            );
            let memory = load.memory.percent();
            cells.push(
                Cell::text([Span::new(format!("{memory}%")).mono()])
                    .sorted(SortKey::Number(f64::from(memory))),
            );
        }
        None => {
            // A host out of date offers its fix; one picked from that is not online says
            // so where its load would be.
            let cell = match (view, state) {
                (HostView::Pick, Some(state)) => Cell::of(Content::State(glyph(state), None)),
                _ => Cell::text(line.and_then(|line| line.fix.clone())),
            };
            cells.push(Cell { span: 2, ..cell });
        }
    }
    let tone = if sessions == 0 {
        Tone::Muted
    } else {
        Tone::Current
    };
    cells.push(
        Cell::text([Span::new(sessions.to_string()).mono().tone(tone)])
            .sorted(SortKey::Number(f64::from(sessions))),
    );
    cells
}

#[component]
pub fn HostTable(
    #[prop(into)] hosts: Signal<Vec<HostLine>>,
    /// How many sessions the server's own place holds, where it is listed.
    #[prop(optional, into)]
    server: Signal<Option<u32>>,
    #[prop(optional)] view: HostView,
    #[prop(into)] key: String,
    /// The host picked, by its key.
    #[prop(optional, into)]
    selected: Signal<Option<String>>,
    #[prop(optional, into)] on_pick: Option<Callback<String>>,
    #[prop(into)] sort: Signal<Option<Sorted>>,
    #[prop(into)] on_sort: Callback<Sorted>,
) -> impl IntoView {
    let pick = view == HostView::Pick;
    let mut columns = vec![Column::new("machine", "Machine", Width::Fr(1.4)).sorts()];
    if !pick {
        columns.push(Column::new("host", "State", Width::Px(124)).sorts());
    }
    let column = |key, title, width, priority| Column {
        priority,
        ..Column::new(key, title, width).sorts()
    };
    columns.push(column("cpu", "CPU", Width::Px(130), 1));
    columns.push(column("mem", "Mem", Width::Px(52), 2));
    columns.push(Column {
        right: true,
        ..Column::new("sessions", "Sessions", Width::Px(84)).sorts()
    });
    // Each row's key and cells: the hosts', then the server's place.
    let all = Memo::new_with_compare(
        move |_| {
            let mut all: Vec<(String, Option<HostLine>, Vec<Cell>)> = hosts.with(|hosts| {
                (hosts.iter())
                    .map(|line| {
                        let cells = cells(Some(line), &line.host.name, line.host.sessions, view);
                        (line.key(), Some(line.clone()), cells)
                    })
                    .collect()
            });
            if let Some(sessions) = server.get() {
                let cells = cells(None, &Shelter::of(&Site::Scratch).name, sessions, view);
                all.push((SERVER.to_owned(), None, cells));
            }
            all
        },
        |_, _| true,
    );
    let at = {
        let columns = columns.clone();
        move |key: &str| columns.iter().position(|column| column.key == key)
    };
    // The keys in the order the chosen column put them in as it was chosen.
    let placed = Memo::new(move |_| {
        let sorted = sort.get()?;
        let index = at(&sorted.column)?;
        all.with_untracked(|all| {
            let keys: Vec<Option<SortKey>> = (all.iter())
                .map(|(_, _, cells)| {
                    let mut start = 0;
                    cells.iter().find_map(|cell| {
                        let here = start == index;
                        start += cell.span.max(1) as usize;
                        here.then(|| cell.sort.clone()).flatten()
                    })
                })
                .collect();
            let places = order(&keys, sorted.direction);
            Some(
                places
                    .into_iter()
                    .map(|at| all[at].0.clone())
                    .collect::<Vec<_>>(),
            )
        })
    });
    let rows = Memo::new_with_compare(
        move |_| {
            let chosen = selected.get();
            let mut all = all.get();
            if let Some(placed) = placed.get() {
                let rank = |key: &str| {
                    placed
                        .iter()
                        .position(|placed| placed == key)
                        .unwrap_or(usize::MAX)
                };
                all.sort_by_key(|(key, ..)| rank(key));
            }
            (all.into_iter())
                .map(|(key, line, cells)| {
                    let cells = cells
                        .into_iter()
                        .map(|cell| Cell { sort: None, ..cell })
                        .collect();
                    let starts = line.as_ref().is_some_and(|line| line.host.starts);
                    let picked = key.clone();
                    Row {
                        selected: chosen.as_deref() == Some(key.as_str()),
                        href: line
                            .as_ref()
                            .and_then(|line| line.href.clone())
                            .filter(|_| !pick),
                        disabled: pick && !starts,
                        on_pick: on_pick
                            .filter(|_| starts)
                            .map(|on_pick| Callback::new(move |()| on_pick.run(picked.clone()))),
                        ..Row::new(key, cells)
                    }
                })
                .collect::<Vec<_>>()
        },
        |_, _| true,
    );
    view! {
        <div class="host-table">
            <DataTable
                key=key
                frame=Frame::Flush
                dense=true
                head=true
                choose=if pick { Choose::Radio } else { Choose::None }
                group="machine"
                columns=columns
                rows=rows
                sort=sort
                on_sort=on_sort
            />
        </div>
    }
}
