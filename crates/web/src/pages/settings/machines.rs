//! The machines and tethered clients the account is listed, as one list, each by whose it
//! is, beside the one picked: a machine's general settings, its targets and its MCP servers; a tethered client's
//! terminals and the targets and MCP servers of the file it was started with; and how a
//! new machine is connected.

use leptos::prelude::*;
use leptos_router::hooks::use_navigate;
use skyhook_base::decode::{Layer, Shape};
use skyhook_base::host::Platform;
use skyhook_config::target::MachineName;
use skyhook_display::{Client, HostId, Hosts, PeerStatus, accounts::AccountName};

use super::super::shell::{self, Held, Signed};
use crate::{
    api,
    components::{
        Cell, Column, Confirm, DaemonDownload, DataTable, Enrolment, Glyph, ListBeside, ListItem,
        Notice, NoticeTone, OnEdit, OwnerChoice, PaneTab, Plus, Row, SecretField, SectionLabel,
        SettingRows, SettingsList, SettingsPaneHeader, SettingsTablePane, Span, StateGlyph,
        TabNote, Width,
    },
    editor::{Configured, Editor, Readiness},
    entries::{self, Kind, Owner, Shows},
    hosts::{self, Changed, Pick},
    listing::host::{Host, HostState},
    live::Newest,
    page,
    page::Tasks,
    settings::{self, Edit, Setting},
    table::SortKey,
};

/// The settings' machines: the machines and terminals the tab shows, as one list, and beside
/// it what the address picks, else the first host listed.
#[component]
pub fn Machines() -> impl IntoView {
    let held = expect_context::<Held>();
    let signed = expect_context::<Signed>();
    let configured = expect_context::<Configured>();
    let account = signed.name.clone();
    // Whether the account is an admin, as the configuration's subscription reads it.
    let admin = configured.admin;
    let path = shell::at();
    let named = Memo::new(move |_| {
        path.with(|path| {
            let under = path.strip_prefix("settings/machines").unwrap_or_default();
            Pick::parse(under.trim_matches('/'))
        })
    });
    let hosts = Memo::new(move |_| held.hosts.held.get().unwrap_or_default());
    let listed = {
        let account = account.clone();
        Memo::new(move |_| {
            let shows = Shows {
                only: None,
                tab: configured.tab.get(),
            };
            hosts.with(|hosts| listing(hosts, &account, &shows))
        })
    };
    let picked = Memo::new(move |_| {
        named
            .get()
            .or_else(|| listed.with(|listed| listed.first().copied()))
    });
    let navigate = use_navigate();
    let pick = Callback::new(move |pick: Pick| {
        navigate(
            &format!(
                "{}settings/machines/{}",
                page::base().pathname(),
                pick.path()
            ),
            Default::default(),
        );
    });
    let rows = {
        let account = account.clone();
        Signal::derive(move || {
            hosts.with(|hosts| {
                listed.with(|listed| {
                    (listed.iter())
                        .filter_map(|pick| item(hosts, &account, *pick))
                        .collect::<Vec<_>>()
                })
            })
        })
    };
    let plus = Signal::stored(Some(Plus {
        label: "Connect a machine".to_owned(),
        on_add: Callback::new(move |()| pick.run(Pick::Connect)),
    }));
    // What is beside the list is drawn again for each host picked, and as its status or
    // whether the account manages it changes; never as it is renamed.
    let shown = {
        let account = account.clone();
        Memo::new(move |_| {
            let pick = picked.get()?;
            hosts.with(|hosts| match pick {
                Pick::Host(HostId::Machine(id)) => {
                    let machine = hosts.machines.iter().find(|machine| machine.id == id)?;
                    let owner = Owner::of_machine(&machine.owner, &account);
                    Some(Shown::Machine(id, machine.status, owner, admin.get()))
                }
                Pick::Host(HostId::Client(id)) => {
                    let client = hosts.clients.iter().find(|client| client.id == id)?;
                    Some(Shown::Client(id, client.status))
                }
                Pick::Connect => Some(Shown::Connect(admin.get())),
            })
        })
    };
    let pane = move || {
        let account = account.clone();
        shown.get().map(|shown| match shown {
            Shown::Machine(id, status, owner, admin) => {
                view! { <MachinePane id status owner admin hosts held/> }.into_any()
            }
            Shown::Client(id, _) => view! { <ClientPane id hosts/> }.into_any(),
            Shown::Connect(admin) => view! { <ConnectPane admin account hosts pick/> }.into_any(),
        })
    };
    view! {
        <div class="settings-machines">
            <ListBeside list=move || view! { <SettingsList rows=rows plus=plus selected=picked on_pick=pick/> }>
                {pane}
            </ListBeside>
        </div>
    }
}

/// What the pane beside the list shows, by what it is drawn again for: of a machine, whose
/// it is and whether the account is an admin too; of how a new one is connected, whether the
/// account is an admin.
#[derive(Clone, PartialEq)]
enum Shown {
    Machine(skyhook_display::MachineId, PeerStatus, Owner, bool),
    Client(skyhook_display::ClientId, PeerStatus),
    Connect(bool),
}

/// The hosts `shows` shows of those listed, each by whose it is: the machines, then the
/// tethered clients.
fn listing(hosts: &Hosts, account: &str, shows: &Shows) -> Vec<Pick> {
    let machines = (hosts.machines.iter())
        .filter(|machine| shows.holds(&Owner::of_machine(&machine.owner, account)))
        .map(|machine| Pick::Host(HostId::Machine(machine.id)));
    let clients = (hosts.clients.iter())
        .filter(|client| shows.holds(&Owner::of_account(&client.account, account)))
        .map(|client| Pick::Host(HostId::Client(client.id)));
    machines.chain(clients).collect()
}

/// A host's row in the list: its name, what kind of host it is, whose it is, and its state's
/// mark, or that it is revoked.
fn item(hosts: &Hosts, account: &str, pick: Pick) -> Option<ListItem<Pick>> {
    let (host, status, kind, owner) = match pick {
        Pick::Host(HostId::Machine(id)) => {
            let machine = hosts.machines.iter().find(|machine| machine.id == id)?;
            let owner = Owner::of_machine(&machine.owner, account);
            (Host::machine(machine, 0), machine.status, "Machine", owner)
        }
        Pick::Host(HostId::Client(id)) => {
            let client = hosts.clients.iter().find(|client| client.id == id)?;
            let owner = Owner::of_account(&client.account, account);
            (Host::client(client, 0), client.status, "Terminal", owner)
        }
        Pick::Connect => return None,
    };
    let glyph = match status {
        PeerStatus::Revoked => (Glyph::Cancelled, Some("Revoked".to_owned())),
        PeerStatus::Enrolled => (health(host.state), None),
    };
    Some(ListItem {
        glyph: Some(glyph),
        detail: host.attached(),
        kind: Some(kind.to_owned()),
        owner: Some(owner.words()),
        ..ListItem::new(pick, host.name)
    })
}

fn health(state: HostState) -> Glyph {
    match state {
        HostState::Online => Glyph::Online,
        HostState::Offline => Glyph::Offline,
        HostState::Outdated => Glyph::Outdated,
    }
}

/// When a host connected, in the page's words.
fn since(connected: Option<i64>) -> String {
    let Some(at) = connected else {
        return "Not connected".to_owned();
    };
    format!(
        "Since {}",
        page::local_time(at, skyhook_display::words::Precision::Minutes)
    )
}

/// A machine: its general settings where the account manages it, its targets and its MCP
/// servers. It is drawn for the machine whatever its name, which it reads as it changes.
#[component]
fn MachinePane(
    id: skyhook_display::MachineId,
    status: PeerStatus,
    owner: Owner,
    admin: bool,
    hosts: Memo<Hosts>,
    held: Held,
) -> impl IntoView {
    let configured = expect_context::<Configured>();
    let tasks = Tasks::here();
    let machine = Memo::new(move |_| {
        hosts.with(|hosts| {
            hosts
                .machines
                .iter()
                .find(|machine| machine.id == id)
                .cloned()
        })
    });
    let manages = hosts::manages(&owner, admin);
    let only = match &owner {
        Owner::Shared => None,
        owner => Some(owner.clone()),
    };
    let named = Memo::new(move |_| {
        machine.with(|machine| {
            machine
                .as_ref()
                .and_then(|machine| machine.name.parse::<MachineName>().ok())
        })
    });
    let targets = Memo::new(move |_| Kind {
        origin: named.get(),
        ..Kind::of("targets")
    });
    let me = expect_context::<Signed>().name;
    let servers = Memo::new(move |_| {
        let shadowed = machine.with(|machine| {
            machine
                .as_ref()
                .map(|machine| hosts.with(|hosts| hosts::shadowed(machine, &hosts.machines, &me)))
                .unwrap_or_default()
        });
        let switches = !shadowed.contains(&Owner::You);
        Kind {
            machine: named.get(),
            switched_by: switches.then(|| {
                super::configuration::MCP_DEFAULTS
                    .parse()
                    .expect("a key is a name")
            }),
            shadowed,
            ..Kind::of("mcp")
        }
    });
    let count = {
        let only = only.clone();
        move |kind: Memo<Kind>| {
            let shows = Shows {
                only: only.clone(),
                tab: configured.tab.get(),
            };
            kind.with(|kind| {
                configured
                    .entries
                    .with(|held| entries::items(kind, &shows, held).len() as u64)
            })
        }
    };
    let tabs = Signal::derive(move || {
        let mut tabs = Vec::new();
        if manages {
            tabs.push(PaneTab {
                key: "general".to_owned(),
                label: "General".to_owned(),
                note: None,
            });
        }
        if status == PeerStatus::Revoked {
            return tabs;
        }
        tabs.push(PaneTab {
            key: "targets".to_owned(),
            label: "Targets".to_owned(),
            note: Some(TabNote::Count(count(targets))),
        });
        tabs.push(PaneTab {
            key: "mcp".to_owned(),
            label: "MCP servers".to_owned(),
            note: Some(TabNote::Count(count(servers))),
        });
        tabs
    });
    let tab = RwSignal::new(
        if manages || status == PeerStatus::Revoked {
            "general"
        } else {
            "targets"
        }
        .to_owned(),
    );
    // What the person changed of its settings, alone.
    let changed = RwSignal::new(Changed::default());
    let refused = RwSignal::new(None::<String>);
    let dirty = Signal::derive(move || {
        machine.with(|machine| {
            machine.as_ref().is_some_and(|machine| {
                changed.with(|changed| changed.over(machine) != Changed::default())
            })
        })
    });
    crate::page::protect(move || dirty.get());
    let save = move |()| {
        let Some(machine) = machine.get_untracked() else {
            return;
        };
        let sent = changed.with_untracked(|changed| changed.over(&machine));
        refused.set(None);
        tasks.spawn(async move {
            match api::set_machine(machine.id, &sent).await {
                // What was typed while it was saved stays, unsaved.
                Ok(()) => drop(changed.try_update(|changed| changed.saved(&sent))),
                Err(failure) => drop(refused.try_set(Some(failure.said()))),
            }
        });
    };
    let withdrawing = RwSignal::new(None::<String>);
    // What was refused of the account last typed to grant the machine to.
    let granting = RwSignal::new(None::<String>);
    let on_edit: OnEdit = Callback::new(move |(path, edit): (settings::Path, Edit)| {
        let key = path.first().cloned().unwrap_or_default();
        if key == "grants" {
            let grants = machine
                .with_untracked(|machine| {
                    machine.as_ref().and_then(|machine| machine.grants.clone())
                })
                .unwrap_or_default();
            // The last one removed leaves the list empty, which clears it.
            let named: Option<Vec<String>> = match edit {
                Edit::Put(serde_json::Value::Array(items)) => Some(
                    (items.iter())
                        .filter_map(|item| item.as_str().map(str::to_owned))
                        .collect(),
                ),
                Edit::Clear => Some(Vec::new()),
                _ => None,
            };
            if let Some(named) = named {
                if let Some(added) = named.iter().find(|name| !grants.contains(name)).cloned() {
                    // A name no account may have is refused where it is typed, in the
                    // server's words, and sent nowhere.
                    let added = match added.parse::<AccountName>() {
                        Ok(added) => added,
                        Err(misnamed) => {
                            granting.set(Some(misnamed.to_string()));
                            return Ok(());
                        }
                    };
                    granting.set(None);
                    tasks.spawn(async move {
                        if let Err(failure) = api::grant_machine(id, &added, true).await {
                            granting.try_set(Some(failure.said()));
                        }
                    });
                } else if let Some(gone) = grants.iter().find(|name| !named.contains(name)) {
                    withdrawing.set(Some(gone.clone()));
                }
            }
            return Ok(());
        }
        changed.update(|changed| changed.edit(&key, edit));
        Ok(())
    });
    let load = format!("{}machines/{}", page::base().pathname(), id.0);
    let rows: Signal<Vec<Setting>> = Signal::derive(move || {
        let Some(machine) = machine.get() else {
            return Vec::new();
        };
        changed.get().rows(
            &machine,
            manages,
            format!(
                "{} {}",
                machine.platform.os.as_str(),
                machine.platform.arch.as_str()
            ),
            since(machine.connected),
            load.clone(),
        )
    });
    // The grant being withdrawn, asked while the machine still grants it: withdrawn, here or
    // elsewhere, it is asked no more.
    let withdrawn = RwSignal::new(None::<String>);
    let granted = move |account: &str| {
        machine.with(|machine| {
            (machine.as_ref().and_then(|machine| machine.grants.as_ref()))
                .is_some_and(|grants| grants.iter().any(|held| held == account))
        })
    };
    Effect::new(move |_| {
        if withdrawing.with(|account| account.as_deref().is_some_and(|account| !granted(account))) {
            withdrawing.set(None);
            withdrawn.set(None);
        }
    });
    let withdraw = move || {
        let account = withdrawing.get()?;
        let name = Signal::derive(move || {
            machine
                .with(|machine| machine.as_ref().map(|machine| machine.name.clone()))
                .unwrap_or_default()
        });
        let (gone, named) = (account.clone(), account.clone());
        Some(view! {
            <Confirm
                id=format!("withdraw-{}", id.0)
                title=Signal::derive(move || format!("Stop granting {} to {named}?", name.get()))
                text=Signal::derive(move || format!("Stops the sessions {account} runs on {}.", name.get()))
                confirm="Withdraw"
                refused=withdrawn
                on_confirm=move |()| {
                    withdrawn.set(None);
                    let gone = match gone.parse::<AccountName>() {
                        Ok(gone) => gone,
                        Err(misnamed) => return withdrawn.set(Some(misnamed.to_string())),
                    };
                    tasks.spawn(async move {
                        if let Err(failure) = api::grant_machine(id, &gone, false).await {
                            withdrawn.try_set(Some(failure.said()));
                        }
                    });
                }
                on_cancel=move |()| {
                    withdrawing.set(None);
                    withdrawn.set(None);
                }
            />
        })
    };
    // The account's own sessions on it, which revoking it names.
    let sessions = crate::live::follow(held.link, move || {
        let filter = skyhook_display::Filter {
            host: Some(skyhook_display::OnHost::Host(HostId::Machine(id))),
            ..Default::default()
        };
        Some(Newest(shell::newest(filter, 20).uncounted()))
    });
    let confirm = Signal::derive(move || {
        let titles: Vec<String> = sessions.held.with(|held| {
            let rows = held.iter().flat_map(|list| list.rows());
            rows.map(|row| {
                row.summary
                    .title
                    .as_ref()
                    .map_or_else(|| "Untitled session".to_owned(), |title| title.text.clone())
            })
            .collect()
        });
        hosts::revoking(status, &titles)
    });
    let removal = RwSignal::new(None::<String>);
    let remove = move |()| {
        removal.set(None);
        tasks.spawn(async move {
            let done = match status {
                PeerStatus::Enrolled => api::revoke(HostId::Machine(id)).await,
                PeerStatus::Revoked => api::delete_host(HostId::Machine(id)).await,
            };
            if let Err(failure) = done {
                removal.try_set(Some(failure.said()));
            }
        });
    };
    let state = Signal::derive(move || {
        refused.get().map(|said| (Glyph::Failed, said)).or_else(|| {
            (status == PeerStatus::Revoked).then(|| (Glyph::Cancelled, "Revoked".to_owned()))
        })
    });
    let health = Signal::derive(move || {
        machine.with(|machine| {
            machine
                .as_ref()
                .filter(|machine| machine.status == PeerStatus::Enrolled)
                .map(|machine| health(Host::machine(machine, 0).state))
        })
    });
    let title = Signal::derive(move || {
        machine
            .with(|machine| machine.as_ref().map(|machine| machine.name.clone()))
            .unwrap_or_default()
    });
    let body = move || {
        match tab.get().as_str() {
            "general" => view! {
                <div role="tabpanel" class="settings-machines-general">
                    <SettingRows key="General" rows=rows notes=Signal::derive(move || granting.get().map(|said| vec![(vec!["grants".to_owned()], said)]).unwrap_or_default()) on_edit=on_edit/>
                    {withdraw}
                </div>
            }
            .into_any(),
            // A machine's entries are of its name: drawn again as it is renamed.
            "targets" => {
                let editor = Editor::new(
                    configured,
                    only.clone(),
                    targets.get(),
                    "target",
                    Readiness::Attention,
                );
                view! { <div role="tabpanel"><SettingsTablePane editor key="targets"/></div> }.into_any()
            }
            _ => {
                let editor = Editor::new(
                    configured,
                    only.clone(),
                    servers.get(),
                    "server",
                    Readiness::Attention,
                );
                view! { <div role="tabpanel"><SettingsTablePane editor key="mcp-servers"/></div> }.into_any()
            }
        }
    };
    view! {
        <section data-host=id.0 class="settings-machines-host">
            <SettingsPaneHeader
                title=title
                kind=Signal::stored(Some(hosts::kind(&owner)))
                health=health
                status=state
                action=hosts::action(status)
                confirm_text=confirm
                dirty=dirty
                deletable=manages
                tabs=tabs
                tab=tab
                on_tab=move |next: String| tab.set(next)
                on_save=save
                on_revert=move |()| changed.set(Changed::default())
                on_delete=remove
                refused=removal
            />
            {body}
        </section>
    }
}

/// A tethered client: its name, key and terminals, and the targets and MCP servers of the
/// file it was started with, as its terminal told them.
#[component]
fn ClientPane(id: skyhook_display::ClientId, hosts: Memo<Hosts>) -> impl IntoView {
    let configured = expect_context::<Configured>();
    let client = Memo::new(move |_| {
        hosts.with(|hosts| hosts.clients.iter().find(|client| client.id == id).cloned())
    });
    let status = client.with_untracked(|client| {
        client
            .as_ref()
            .map_or(PeerStatus::Enrolled, |client| client.status)
    });
    let tab = RwSignal::new("general".to_owned());
    let tabs = vec![
        PaneTab {
            key: "general".to_owned(),
            label: "General".to_owned(),
            note: None,
        },
        PaneTab {
            key: "config".to_owned(),
            label: "Config file".to_owned(),
            note: None,
        },
    ];
    let tasks = Tasks::here();
    let removal = RwSignal::new(None::<String>);
    let remove = move |()| {
        removal.set(None);
        tasks.spawn(async move {
            let done = match status {
                PeerStatus::Enrolled => api::revoke(HostId::Client(id)).await,
                PeerStatus::Revoked => api::delete_host(HostId::Client(id)).await,
            };
            if let Err(failure) = done {
                removal.try_set(Some(failure.said()));
            }
        });
    };
    let title = Signal::derive(move || {
        client
            .with(|client| client.as_ref().map(|client| client.name.clone()))
            .unwrap_or_default()
    });
    let health = Signal::derive(move || {
        client.with(|client| {
            client
                .as_ref()
                .filter(|client| client.status == PeerStatus::Enrolled)
                .map(|client| health(Host::client(client, 0).state))
        })
    });
    let state = Signal::stored(
        (status == PeerStatus::Revoked).then(|| (Glyph::Cancelled, "Revoked".to_owned())),
    );
    let rows = Signal::derive(move || {
        client.with(|client| {
            let Some(client) = client else {
                return Vec::new();
            };
            let serving = |terminal: &skyhook_display::Terminal| {
                let root = terminal
                    .serving
                    .as_ref()
                    .map(|serving| serving.root.clone());
                (since(Some(terminal.connected)), root.unwrap_or_default())
            };
            hosts::client_rows(client, client.terminals.iter().map(serving).collect())
        })
    });
    let body = move || {
        match tab.get().as_str() {
        "general" => view! {
            <div role="tabpanel" class="settings-machines-general">
                <SettingRows key="General" rows=rows read_only=true on_edit=Callback::new(|_| Ok(()))/>
            </div>
        }.into_any(),
        _ => view! { <ClientFile client configured/> }.into_any(),
    }
    };
    view! {
        <section data-host=format!("c{}", id.0) class="settings-machines-host">
            <SettingsPaneHeader
                title=title
                kind=Signal::stored(Some("Tethered client".to_owned()))
                health=health
                status=state
                action=hosts::action(status)
                confirm_text=hosts::revoking(status, &[])
                dirty=Signal::stored(false)
                tabs=Signal::stored(tabs)
                tab=tab
                on_tab=move |next: String| tab.set(next)
                on_delete=remove
                refused=removal
            />
            {body}
        </section>
    }
}

/// What a tethered client's file states, as its newest terminal told it: its targets and
/// MCP servers, each read and not written, the one picked with its settings below them.
#[component]
fn ClientFile(client: Memo<Option<Client>>, configured: Configured) -> impl IntoView {
    let file = Memo::new(move |_| {
        client.with(|client| {
            let mut serving = client
                .iter()
                .flat_map(|client| &client.terminals)
                .filter_map(|terminal| terminal.serving.as_ref());
            serving.next_back().map(|serving| serving.file.clone())
        })
    });
    // Which is picked: a target or an MCP server, by its name.
    let picked = RwSignal::new(None::<(&'static str, String)>);
    let table = move |section: &'static str| {
        let rows = Signal::derive(move || {
            let selected = picked.get();
            file.with(|file| {
                let Some(file) = file else {
                    return Vec::new();
                };
                let named: Vec<(String, serde_json::Value)> = match section {
                    "targets" => file
                        .targets
                        .iter()
                        .map(|(name, value)| (name.as_str().to_owned(), value.clone()))
                        .collect(),
                    _ => file
                        .mcp
                        .iter()
                        .map(|(name, value)| (name.clone(), value.clone()))
                        .collect(),
                };
                let record = record_of(configured, section);
                named
                    .into_iter()
                    .map(|(name, value)| {
                        let mut cells = vec![
                            Cell::text([Span::new(name.clone()).mono()])
                                .sorted(SortKey::Text(name.clone())),
                        ];
                        // An entry shown by its name alone, as an admin is shown another
                        // account's file, has no settings to tell or to open.
                        let alone = value.as_object().is_some_and(serde_json::Map::is_empty);
                        let columns = match section {
                            _ if alone => Vec::new(),
                            "targets" => record
                                .as_ref()
                                .map(|record| settings::cells(record, &value))
                                .unwrap_or_default(),
                            _ => vec![(
                                record
                                    .as_ref()
                                    .and_then(|record| settings::kind(record, &value))
                                    .unwrap_or_default(),
                                false,
                            )],
                        };
                        cells.extend((columns.into_iter()).map(|(words, mono)| {
                            let span = Span::new(words.clone());
                            let span = if mono { span.mono() } else { span };
                            Cell::text([span]).sorted(SortKey::Text(words))
                        }));
                        let pick = (section, name.clone());
                        Row {
                            selected: selected.as_ref() == Some(&pick),
                            disabled: alone,
                            on_pick: Some(Callback::new(move |()| picked.set(Some(pick.clone())))),
                            ..Row::new(name, cells)
                        }
                    })
                    .collect::<Vec<_>>()
            })
        });
        let columns = match section {
            "targets" => vec![
                Column::new("name", "Name", Width::Fr(1.0)).sorts(),
                Column::new("host", "Host", Width::Fr(1.0)).sorts(),
                Column::new("transport", "Transport", Width::Px(120)).sorts(),
            ],
            _ => vec![
                Column::new("name", "Name", Width::Fr(1.0)).sorts(),
                Column::new("reach", "Transport", Width::Px(120)).sorts(),
            ],
        };
        let sorted = RwSignal::new(None::<crate::components::Sorted>);
        let label = if section == "targets" {
            "Targets"
        } else {
            "MCP servers"
        };
        view! {
            <section class="settings-machines-file-table">
                <SectionLabel text=label level=Some(3)/>
                <DataTable key=format!("file-{section}") columns=columns rows=rows choose=crate::components::Choose::Radio sort=sorted on_sort=move |next| sorted.set(Some(next))/>
            </section>
        }
    };
    let entry = move || {
        let (section, name) = picked.get()?;
        let value = file.with(|file| {
            let file = file.as_ref()?;
            match section {
                "targets" => file
                    .targets
                    .iter()
                    .find(|(held, _)| held.as_str() == name)
                    .map(|(_, value)| value.clone()),
                _ => file.mcp.get(&name).cloned(),
            }
        })?;
        let record = record_of(configured, section)?;
        let form = settings::form(
            &record,
            &name,
            &value,
            &serde_json::Value::Null,
            &Default::default(),
        );
        let kind = settings::kind(&record, &value);
        let client = client.with(|client| client.as_ref().map(|client| client.name.clone()))?;
        // A target's start and its route in words: from the login directory, which `.` is,
        // and with no jump, directly from the machine the file is on.
        let worded = |row: &Setting| {
            let fixed = |text: String| Setting {
                state: settings::State::Set,
                control: settings::Control::fixed(text),
                ..row.clone()
            };
            match (section, &row.path[..], &row.control) {
                ("targets", [key], settings::Control::Text { text, .. })
                    if key == "workspace" && text == "." =>
                {
                    fixed("Home directory".to_owned())
                }
                ("targets", [key], _) if key == "via" && row.holds_nothing() => {
                    fixed(format!("Directly from {client}"))
                }
                _ => row.clone(),
            }
        };
        // What the entry says, its name aside, which heads it: a group that says one thing
        // says it under the group's name.
        let said = |rows: &[Setting]| -> Vec<Setting> {
            (rows.iter())
                .filter(|row| !row.path.is_empty())
                .map(worded)
                .filter(|row| !row.holds_nothing())
                .collect()
        };
        let folded = |fold: &settings::Fold| match &said(&fold.rows)[..] {
            [one] => vec![Setting {
                label: fold.label.clone(),
                ..one.clone()
            }],
            many => many.to_vec(),
        };
        let tabs = (form.tabs.iter()).flat_map(|tab| {
            said(&tab.rows)
                .into_iter()
                .chain(tab.folds.iter().flat_map(folded))
        });
        let rows: Vec<Setting> = (said(&form.rows).into_iter())
            .chain(tabs)
            .chain(form.folds.iter().flat_map(folded))
            .collect();
        Some(view! {
            <section class="settings-machines-file-entry">
                <SettingsPaneHeader title=name kind=Signal::stored(kind) dirty=Signal::stored(false) deletable=false/>
                <SettingRows key="Settings" rows=Signal::stored(rows) read_only=true on_edit=Callback::new(|_| Ok(()))/>
            </section>
        })
    };
    view! {
        <div role="tabpanel" class="settings-machines-file">
            {move || match file.with(Option::is_some) {
                true => view! { {table("targets")} {table("mcp")} }.into_any(),
                false => view! { <span class="settings-machines-unconnected">"Not connected"</span> }.into_any(),
            }}
            {entry}
        </div>
    }
}

/// What a schema says an entry of a file's `section` may hold, as the account writes it. A
/// file's servers run where its terminal roots sessions, as a machine's do: they are
/// described as a machine's, whose name the description does not depend on.
fn record_of(configured: Configured, section: &str) -> Option<skyhook_base::decode::Record> {
    let kind = match section {
        "mcp" => Kind {
            machine: Some("entry".parse().ok()?),
            ..Kind::of(section)
        },
        _ => Kind::of(section),
    };
    let row = kind.row("entry".parse().ok()?);
    match configured.shape_of(&row, Layer::User)? {
        Shape::Record(record) => Some(record),
        _ => None,
    }
}

/// How a new machine is connected: whose it is to be, where an admin chooses, the account's
/// own to begin with; the token it enrols with, the daemon to start with it, and the wait for
/// it, which ends by picking the machine once it enrols.
#[component]
fn ConnectPane(
    admin: bool,
    account: String,
    hosts: Memo<Hosts>,
    pick: Callback<Pick>,
) -> impl IntoView {
    let tasks = Tasks::here();
    let layer = RwSignal::new(Layer::User);
    let masked = RwSignal::new(true);
    let held = RwSignal::new(None::<api::Held>);
    let platform = RwSignal::new(None::<Platform>);
    tasks.spawn(async move {
        if let Ok(api::Server {
            held: Some(about), ..
        }) = api::server().await
        {
            platform.try_set(crate::pages::new_session::first_platform(&about.daemons));
            held.try_set(Some(about));
        }
    });
    // The machines listed as it opened: one of its owner's enrolled after is the one it
    // waits for.
    let before: Vec<_> =
        hosts.with_untracked(|hosts| hosts.machines.iter().map(|machine| machine.id).collect());
    Effect::new(move |_| {
        let owner = Owner::in_layer(layer.get());
        let new = hosts.with(|hosts| {
            let mut new = hosts
                .machines
                .iter()
                .filter(|machine| !before.contains(&machine.id));
            new.find(|machine| Owner::of_machine(&machine.owner, &account) == owner)
                .map(|machine| machine.id)
        });
        if let Some(new) = new {
            pick.run(Pick::Host(HostId::Machine(new)));
        }
    });
    let download = move || {
        let about = held.get()?;
        let first = crate::pages::new_session::first_platform(&about.daemons)?;
        let chosen = Signal::derive(move || platform.get().unwrap_or(first));
        Some(view! {
            <div class="settings-machines-connect-part settings-machines-connect-daemon">
                <SectionLabel text="Daemon" level=Some(3)/>
                <DaemonDownload platforms=about.daemons.clone() platform=chosen on_platform=move |next| platform.set(Some(next)) server=about.daemon_server()/>
            </div>
        })
    };
    // The token of whose the machine is to be, read again as that changes.
    let token = move || {
        let layer = layer.get();
        let enrolment = Enrolment::new(layer);
        enrolment.read();
        let label = match layer {
            Layer::System => "System enrolment token",
            Layer::User => "Your enrolment token",
        };
        view! {
            {move || enrolment.refused.get().map(|said| view! { <Notice tone=NoticeTone::Bad spans=vec![Span::new(said)]/> })}
            <div class="settings-machines-connect-part">
                <SectionLabel text=label level=Some(3)/>
                <SecretField
                    label=label
                    value=enrolment.token
                    masked=masked
                    on_mask=move |next| masked.set(next)
                    rotating="The current token stops enrolling new machines and clients."
                    on_rotate=move |()| enrolment.rotate()
                />
            </div>
        }
    };
    let owners = admin.then(|| {
        view! {
            <OwnerChoice choices=vec![Layer::User, Layer::System] value=layer on_change=move |next| layer.set(next)/>
        }
    });
    view! {
        <section data-pane="connect" class="settings-machines-host">
            <SettingsPaneHeader title="Connect a machine" mono=false dirty=Signal::stored(false) deletable=false/>
            <div class="settings-machines-connect">
                {owners}
                {token}
                {download}
                <StateGlyph glyph=Glyph::Working text="Waiting for a machine" size=11/>
            </div>
        </section>
    }
}
