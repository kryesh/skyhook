//! The selected peer's workspace activity and launch menu.

use leptos::prelude::*;
use skyhook_display::{HostId, MachineId, PeerStatus, SessionList};

use crate::{
    components::{Icon, IconName, MachineWorkspaces, Workspace},
    hosts,
    listing::{self, Line},
    live,
    pages::{
        shell::{Held, Navigation},
        workspaces::adding_on,
    },
};

/// The selected peer's share of the shell's non-chat sessions and personal workspaces.
#[derive(Clone, Copy)]
pub struct Activity {
    now: Signal<i64>,
    workspaces: Memo<Vec<Workspace>>,
    starts: Memo<Option<MachineId>>,
    host: HostId,
    recent: live::Followed<live::Newest>,
}

impl Activity {
    pub fn new(held: Held, host: HostId) -> Self {
        let navigation = expect_context::<Navigation>();
        let starts = Memo::new(move |_| navigation.launches.read().machine(host));
        let workspaces = Memo::new(move |_| {
            let dock = held.dock.read();
            let places = navigation.places.read();
            let list = held.recent.held.read();
            let rows = list.as_ref().map_or(&[][..], SessionList::rows);
            let away = held.away.read();
            let offered = held.offered.read();
            navigation
                .areas
                .read()
                .on(&dock, host)
                .map(|(area, path, group)| {
                    let place = &places[area];
                    Workspace {
                        href: place.create.clone(),
                        label: place.label.clone(),
                        path: path.to_owned(),
                        lines: group
                            .rows(rows)
                            .map(|row| Line::of(row, &offered, &away))
                            .collect(),
                    }
                })
                .collect::<Vec<_>>()
        });
        Self {
            now: held.now,
            workspaces,
            starts,
            host,
            recent: held.recent,
        }
    }

    pub fn confirm(self, status: PeerStatus) -> Signal<Option<String>> {
        Signal::derive(move || {
            let titles: Vec<String> = self.recent.held.with(|held| {
                held.iter()
                    .flat_map(SessionList::rows)
                    .filter(|row| row.site.host() == Some(self.host))
                    .take(20)
                    .map(|row| {
                        row.summary.title.as_ref().map_or_else(
                            || listing::SESSIONS.untitled(),
                            |title| title.text.to_string(),
                        )
                    })
                    .collect()
            });
            hosts::revoking(status, &titles)
        })
    }

    pub fn workspaces(self) -> impl IntoView {
        view! { <MachineWorkspaces workspaces=self.workspaces now=self.now/> }
    }

    pub fn launch(self) -> impl IntoView {
        let Self {
            starts, workspaces, ..
        } = self;
        // Only redraw the menu when the launch choices change.
        let paths = Memo::new(move |_| {
            workspaces.with(|workspaces| {
                workspaces
                    .iter()
                    .filter_map(Workspace::launch)
                    .collect::<Vec<_>>()
            })
        });
        move || {
            let machine = starts.get()?;
            Some(view! {
                <button type="button" class="button button-toolbar button-neutral machines-launch" data-sk-hover="true" popovertarget="machines-start">
                    <Icon icon=IconName::Plus size=12/>{listing::SESSIONS.create.label}
                </button>
                <div class="machines-start" popover="auto" id="machines-start">
                    <a href=adding_on(machine) data-sk-hover="true">"New workspace"</a>
                    <For each=move || paths.get() key=Clone::clone let:item>
                        <a class="machines-start-path" href=item.1 data-sk-hover="true">{item.0}</a>
                    </For>
                </div>
            })
        }
    }
}
