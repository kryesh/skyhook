//! Hosts as a table, each a link to its own view. A sort holds the order as it was
//! when the column was chosen, so a host's load moving does not move its row;
//! a host that comes after goes last.

use std::collections::HashMap;

use leptos::prelude::*;
use skyhook_display::{HostId, PeerStatus, Shelter, Site};

use crate::{
    api,
    hosts::{Filter, HostLine, Inventory, Pick},
    listing::host::HostState,
    table::{SortKey, order},
};

use super::{Cell, Column, Content, DataTable, Frame, Glyph, Row, Sorted, Span, Tone, Width};

impl HostLine {
    pub fn fix(&self, about: Memo<Option<api::Held>>) -> Option<Span> {
        let platform = self.host.outdated?;
        Some(
            match about.with(|about| self.host.download(&about.as_ref()?.daemons)) {
                Some(platform) => Span {
                    download: Some(format!("download/daemon/{platform}")),
                    ..Span::new("Download daemon")
                },
                None => Span::new(format!(
                    "Install the matching {platform} daemon from the server release."
                )),
            },
        )
    }
}

/// The server's own place, which runs sessions and is no host.
const SERVER: &str = "server";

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
fn cells(
    line: Option<&HostLine>,
    name: &str,
    sessions: u32,
    about: Memo<Option<api::Held>>,
) -> Vec<Cell> {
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
    let rank = SortKey::Rank(rank(state));
    cells.push(match state {
        _ if line.is_some_and(|line| line.status == PeerStatus::Revoked) => {
            Cell::of(Content::State(Glyph::Cancelled, Some("Revoked".to_owned())))
                .sorted(SortKey::Rank(4))
        }
        Some(state) => Cell::of(Content::State(glyph(state), None)).sorted(rank),
        None => Cell::text([]).sorted(rank),
    });
    let owner = line.map(|line| line.owner.words()).unwrap_or_default();
    cells.push(Cell::text([Span::new(owner.clone())]).sorted(SortKey::Text(owner)));
    let kind = match line.map(|line| line.host.id) {
        Some(HostId::Machine(_)) => "Machine",
        Some(HostId::Client(_)) => "Tethered client",
        None => "Server",
    };
    cells.push(
        Cell::text([Span::new(kind).tone(Tone::Muted)]).sorted(SortKey::Text(kind.to_owned())),
    );
    match line.and_then(|line| line.host.load.as_ref()) {
        Some(load) => {
            let meter = |percent| {
                let value = f64::from(percent);
                Cell::of(Content::Meter {
                    value,
                    total: 100.0,
                })
                .sorted(SortKey::Number(value))
            };
            cells.push(meter(load.cpu.percent()));
            cells.push(meter(load.memory.percent()));
            cells.push(
                load.storage
                    .as_ref()
                    .map_or_else(|| Cell::text([]), |storage| meter(storage.percent())),
            );
        }
        None => cells.push(Cell {
            span: 3,
            ..Cell::text(line.and_then(|line| line.fix(about)))
        }),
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
    hosts: Memo<Inventory>,
    filter: Memo<Filter>,
    about: Memo<Option<api::Held>>,
    #[prop(into)] key: String,
    /// The host picked, by its key.
    #[prop(optional, into)]
    selected: Signal<Option<String>>,
    #[prop(into)] sort: Signal<Option<Sorted<usize>>>,
    #[prop(into)] on_sort: Callback<Sorted<usize>>,
) -> impl IntoView {
    let column = |title, width, priority| Column {
        priority,
        ..Column::new(title, width)
    };
    let columns = Column::indexed([
        column("Machine", Width::Fr(1.4), 0),
        column("Status", Width::Px(98), 0),
        column("Owner", Width::Fr(0.9), 4),
        column("Kind", Width::Px(122), 6),
        column("CPU", Width::Fr(1.0), 2),
        column("Memory", Width::Fr(1.0), 3),
        column("Storage", Width::Fr(1.0), 5),
        Column {
            right: true,
            ..column("Sessions", Width::Px(84), 1)
        },
    ]);
    // Each row's key and cells: the hosts', then the server's place.
    let all = Memo::new_with_compare(
        move |_| {
            let hosts = hosts.read();
            let filter = filter.read();
            let mut all: Vec<Row> = hosts
                .visible(&filter)
                .map(|line| {
                    let cells = cells(Some(line), &line.host.name, line.host.sessions, about);
                    Row {
                        href: Some(Pick::Host(line.host.id).href()),
                        ..Row::new(HostLine::key_of(line.host.id), cells)
                    }
                })
                .collect();
            if let Some(sessions) = hosts.server(&filter) {
                let cells = cells(None, &Shelter::of(&Site::Scratch).name, sessions, about);
                all.push(Row::new(SERVER, cells));
            }
            all
        },
        |_, _| true,
    );
    // The keys in the order the chosen column put them in as it was chosen.
    let placed = Memo::new(move |_| {
        let sorted = sort.get()?;
        all.with_untracked(|all| {
            let keys: Vec<_> = all.iter().map(|row| row.sort_key(sorted.column)).collect();
            let places = order(&keys, sorted.direction);
            Some(
                places
                    .into_iter()
                    .enumerate()
                    .map(|(rank, at)| (all[at].key.clone(), rank))
                    .collect::<HashMap<_, _>>(),
            )
        })
    });
    let rows = Memo::new_with_compare(
        move |_| {
            let chosen = selected.get();
            let mut all = all.get();
            if let Some(placed) = placed.read().as_ref() {
                all.sort_by_key(|row| placed.get(&row.key).copied().unwrap_or(usize::MAX));
            }
            for row in &mut all {
                row.selected = chosen.as_ref() == Some(&row.key);
            }
            all
        },
        |_, _| true,
    );
    view! {
        <div class="host-table">
            <DataTable
                key=key
                frame=Frame::Flush
                dense=true
                sourced=true
                columns=columns
                rows=rows
                sort=sort
                on_sort=on_sort
            />
        </div>
    }
}
