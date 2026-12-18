//! The machines screen: every host the account lists with its state and load, and the one
//! shown with its load's trend since the page began to listen, its workspaces and the
//! sessions in each, and new sessions there.

use std::{collections::HashMap, sync::Arc};

use leptos::prelude::*;
use leptos_router::{
    NavigateOptions,
    hooks::{use_navigate, use_params_map},
};
use skyhook_display::{Filter, HostId, MachineId, OnHost, Order, PageRows, Shelter, Site};

use crate::{
    api,
    components::{
        Action, HostCard, HostLine, HostView, MachineHealth, MachineList, MachineWorkspaces,
        MainHeader, Notice, PageHeader, Samples, Sorted, Span, Variant, Workspace,
        host_glyph as glyph, narrow,
    },
    listing::{self, Line, host::Host, load::Trends},
    live, page,
    pages::shell::Held,
};

/// How the screen is laid out: a phone's cards, a phone's one host, or the list beside the
/// host shown.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Arranged {
    Cards,
    Host,
    Wide,
}

/// Where a new session in `path` on `machine` starts.
fn starting(machine: MachineId, path: Option<&str>) -> String {
    let href = listing::SESSIONS.create.href;
    match path {
        Some(path) => format!(
            "{href}?machine={}&workspace={}",
            machine.0,
            String::from(js_sys::encode_uri_component(path))
        ),
        None => format!("{href}?machine={}", machine.0),
    }
}

#[component]
pub fn Machines() -> impl IntoView {
    let held = expect_context::<Held>();
    let params = use_params_map();
    let counts = held.counts();
    // Look up the server's binaries only if a machine needs one, and
    // check again on reconnect in case the server restarted without it.
    let needed = Memo::new(move |_| {
        held.hosts.held.with(|hosts| {
            hosts.as_ref().is_some_and(|hosts| {
                hosts
                    .machines
                    .iter()
                    .any(|machine| machine.out_of_date.is_some())
            })
        })
    });
    let daemons = RwSignal::new(Vec::new());
    Effect::new(move |_| {
        daemons.set(Vec::new());
        if needed.get() && held.link.0.with(Option::is_some) {
            page::Tasks::here().spawn(async move {
                if let Ok(api::Server {
                    held: Some(about), ..
                }) = api::server().await
                {
                    daemons.set(about.daemons);
                }
            });
        }
    });
    // The order to draw the hosts in and one lookup for both the cards and the route.
    let hosts = Memo::new(move |_| {
        let source = held.hosts.held.read();
        let Some(hosts) = source.as_ref() else {
            return (
                Vec::<String>::new(),
                HashMap::<String, Arc<HostLine>>::new(),
            );
        };
        let counts = counts.read();
        let sessions = |host| counts.as_ref().map_or(0, |counts| counts.on(host));
        let machines = hosts
            .machines
            .iter()
            .map(|machine| Host::machine(machine, sessions(HostId::Machine(machine.id))));
        let clients = hosts
            .clients
            .iter()
            .map(|client| Host::client(client, sessions(HostId::Client(client.id))));
        machines
            .chain(clients)
            .map(|host| {
                let key = HostLine::key_of(host.id);
                let line = HostLine {
                    fix: host.outdated.map(|platform| {
                        match daemons.with(|available| host.download(available)) {
                            Some(platform) => Span {
                                download: Some(format!("download/daemon/{platform}")),
                                ..Span::new("Download daemon")
                            },
                            None => Span::new(format!(
                                "Install the matching {platform} daemon from the server release."
                            )),
                        }
                    }),
                    href: Some(format!("machines/{key}")),
                    host,
                };
                (key.clone(), (key, Arc::new(line)))
            })
            .unzip()
    });
    let server_sessions =
        Signal::derive(move || counts.with(|counts| counts.as_ref().map(|counts| counts.server)));
    let keys = Memo::new(move |_| hosts.with(|(keys, _)| keys.clone()));
    let lines = Memo::new(move |_| {
        hosts.with(|(keys, hosts)| {
            keys.iter()
                .map(|key| (*hosts[key]).clone())
                .collect::<Vec<_>>()
        })
    });
    // The host shown: the one the address names, else the first.
    let shown = Memo::new(move |_| {
        let named = params.with(|params| params.get("host"));
        hosts.with(|(keys, hosts)| {
            named
                .as_ref()
                .and_then(|key| hosts.get(key))
                .or_else(|| keys.first().map(|key| &hosts[key]))
                .cloned()
        })
    });
    let shown_id = Memo::new(move |_| shown.get().map(|line| line.host.id));
    let trends = RwSignal::new(Trends::default());
    Effect::new(move |_| {
        let source = held.hosts.held.read();
        let Some(hosts) = source.as_ref() else {
            return;
        };
        trends.update(|trends| {
            for machine in &hosts.machines {
                if let Some(totals) = &machine.totals {
                    trends.observe(HostId::Machine(machine.id), totals);
                }
            }
            for client in &hosts.clients {
                if let Some(totals) = &client.totals {
                    trends.observe(HostId::Client(client.id), totals);
                }
            }
        });
    });
    let search = RwSignal::new(String::new());
    let sort = RwSignal::new(None::<Sorted>);
    let list = move || {
        view! {
            <MachineList
                hosts=lines
                server=server_sessions
                view=HostView::Browse
                selected=Signal::derive(move || shown_id.get().map(HostLine::key_of))
                sort=sort
                on_sort=move |next| sort.set(Some(next))
                search=search
                on_search=move |next| search.set(next)
            />
        }
    };
    let name = Signal::derive(move || {
        shown
            .get()
            .map(|line| line.host.name.clone())
            .unwrap_or_default()
    });
    let health = Signal::derive(move || shown.get().map(|line| glyph(line.host.state)));
    let load = Signal::derive(move || shown.get().and_then(|line| line.host.load.clone()));
    let samples = Signal::derive(move || {
        let id = shown_id.get();
        trends.with(|trends| {
            let trend = id.and_then(|id| trends.of(id));
            trend.map_or_else(Samples::default, |trend| Samples {
                cpu: trend.cpu.iter().copied().collect(),
                memory: trend.memory.iter().copied().collect(),
            })
        })
    });
    let starts = Memo::new(move |_| {
        let line = shown.get()?;
        match line.host.id {
            HostId::Machine(id) if line.host.starts => Some(id),
            _ => None,
        }
    });
    let new_session = Signal::derive(move || starts.get().map(|machine| starting(machine, None)));
    // The shown host's newest sessions, by their directories.
    let sessions = live::follow(held.link, move || {
        let host = shown_id.get()?;
        let filter = Filter {
            host: Some(OnHost::Host(host)),
            ..listing::SESSIONS.filter()
        };
        let query = skyhook_display::ListQuery {
            filter,
            ..skyhook_display::ListQuery::first(Order::NEWEST, PageRows::EVERY)
        };
        Some(live::Newest(query.uncounted()))
    });
    let workspaces = Memo::new(move |_| {
        let Some(host) = shown_id.get() else {
            return Vec::new();
        };
        let starts = starts.get();
        held.away.with(|away| {
            held.offered.with(|offered| {
                sessions.held.with(|list| {
                    let rows = list.as_ref().map_or(&[][..], |list| list.rows());
                    (listing::workspaces(rows, host).into_iter())
                        .map(|workspace| Workspace {
                            href: starts.map(|machine| starting(machine, Some(&workspace.path))),
                            lines: (workspace.rows.iter())
                                .map(|row| Line::of(row, offered, away))
                                .collect(),
                            path: workspace.path,
                        })
                        .collect::<Vec<_>>()
                })
            })
        })
    });
    let another = RwSignal::new(String::new());
    page::protect(move || !another.with(String::is_empty));
    let navigate = use_navigate();
    let on_continue = move |()| {
        if let Some(machine) = starts.get_untracked() {
            let path = another.get_untracked();
            navigate(
                &format!("/{}", starting(machine, Some(path.trim()))),
                NavigateOptions::default(),
            );
        }
    };
    let detail = move || {
        view! {
            <section class="machines-shown">
                <MachineHealth name=name health=health load=load samples=samples new_session=new_session/>
                {move || shown.get()?.fix.clone().map(|fix| view! { <Notice spans=vec![fix]/> })}
                <MachineWorkspaces
                    workspaces=workspaces
                    starts=Signal::derive(move || starts.get().is_some())
                    another=another
                    now=held.now
                    on_another=move |typed| another.set(typed)
                    on_continue=on_continue.clone()
                />
            </section>
        }
    };
    // A phone lists the hosts as cards, and shows one host alone once it is named.
    let narrow = narrow();
    let named = Memo::new(move |_| params.with(|params| params.get("host").is_some()));
    // Drawn again only as the arrangement changes: a wide page keeps its list and its view
    // whichever host is shown.
    let arranged = Memo::new(move |_| match (narrow.get(), named.get()) {
        (true, false) => Arranged::Cards,
        (true, true) => Arranged::Host,
        (false, _) => Arranged::Wide,
    });
    let card = move |key: String| {
        let line = Memo::new(move |last: Option<&Arc<HostLine>>| {
            hosts
                .with(|(_, hosts)| hosts.get(&key).or(last).cloned())
                .expect("a card starts while its host is listed")
        });
        view! {
            <HostCard
                name=Signal::derive(move || line.with(|line| line.host.name.clone()))
                health=Signal::derive(move || line.with(|line| Some(glyph(line.host.state))))
                load=Signal::derive(move || line.with(|line| line.host.load.clone()))
                sessions=Signal::derive(move || line.with(|line| line.host.sessions))
                href=line.with_untracked(|line| line.href.clone().unwrap_or_default())
            />
        }
    };
    let body = move || {
        match arranged.get() {
        Arranged::Cards => view! {
            <section aria-labelledby="machines-title" class="machines-cards">
                <For each=move || keys.get() key=Clone::clone children=card/>
                // The server's own place, as the table lists it last.
                <HostCard name=Shelter::of(&Site::Scratch).name sessions=Signal::derive(move || server_sessions.get().unwrap_or(0))/>
            </section>
        }
        .into_any(),
        Arranged::Host => view! { <div class="machines">{detail()}</div> }.into_any(),
        Arranged::Wide => view! {
            <div class="machines">
                <nav class="machines-list">{list}</nav>
                {detail()}
            </div>
        }
        .into_any(),
    }
    };
    view! {
        <MainHeader ruled=true>
            <PageHeader
                id="machines-title"
                title="Machines"
                actions=vec![Action { href: Some("settings/machines".to_owned()), ..Action::new("Manage", Variant::Secondary) }]
            />
        </MainHeader>
        {body}
    }
}
