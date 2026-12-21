//! Settings > Machines: the account's hosts and their activity, with the selected peer's
//! connection, configuration, workspaces and sessions, and enrolment for a new machine.

mod activity;

use leptos::prelude::*;
use skyhook_base::decode::{Layer, Shape};
use skyhook_config::target::MachineName;
use skyhook_display::{Client, HostId, PeerStatus, accounts::AccountName};

use crate::{
    accounts::Grant,
    api,
    components::{
        Button, Cell, Column, Confirm, ConnectMachine, DataTable, Field, Glyph, HostLine,
        HostTable, IconName, Level, MachineHealth, Notice, OnEdit, OwnerChoice, PageHeader, Row,
        Samples, SectionLabel, SettingRows, SettingsPaneHeader, SettingsScopeTabs,
        SettingsTablePane, Size, Sorted, Span, Variant, Width, host_glyph,
    },
    editor::{Configured, Editor},
    entries::{Kind, Owner, Section, Tab},
    hosts::{self, Changed, Filter, Inventory, Pick, Waiting},
    listing::load::Trends,
    page::{self, Tasks},
    pages::shell::{self, Held, Signed},
    settings::{self, Edit, Setting},
    table::SortKey,
};
use activity::Activity;

#[component]
pub fn Machines() -> impl IntoView {
    let held = expect_context::<Held>();
    let account = expect_context::<Signed>().name;
    let configured = expect_context::<Configured>();
    let admin = configured.admin;
    let path = shell::at();
    let named = Memo::new(move |_| {
        path.with(|path| {
            let under = path.strip_prefix("settings/machines").unwrap_or_default();
            Pick::parse(under.trim_matches('/'))
        })
    });
    let sort = RwSignal::new(None::<Sorted<usize>>);
    let search = RwSignal::new(String::new());
    let counts = held.counts();
    let me = account.clone();
    let inventory = Memo::new(move |_| {
        held.hosts.held.with(|hosts| {
            hosts
                .as_ref()
                .map(|hosts| Inventory::of(hosts, &me, counts.read().as_ref()))
                .unwrap_or_default()
        })
    });
    let filter = Memo::new(move |_| Filter::new(configured.tab.get(), &search.read()));
    let connecting = Memo::new(move |_| named.get() == Some(Pick::Connect));
    let downloads =
        Memo::new(move |_| connecting.get() || inventory.with(Inventory::needs_daemons));
    let about = held.about.daemons(downloads);
    // Keep the bare route's choice separate so Back never inherits a named peer.
    let implicit = Memo::new(move |before: Option<&Option<Pick>>| {
        inventory
            .read()
            .implicit(before.copied().flatten(), &filter.read())
    });
    let shown = Memo::new(move |_| {
        let pick = named.get().or_else(|| implicit.get())?;
        inventory.read().selected(pick).cloned()
    });
    let host = Memo::new(move |_| shown.with(|line| line.as_ref().map(|line| line.host.id)));
    let samples = samples(held, host);
    // A new selection owns fresh editors and confirmations. Live readings and renames
    // must not remount a form while someone is typing in it.
    let selected = Memo::new(move |_| {
        shown.with(|line| {
            let line = line.as_ref()?;
            Some((line.host.id, line.status, line.owner.clone(), admin.get()))
        })
    });
    let pane = move || {
        let (id, status, owner, admin) = selected.get()?;
        let peer = Peer {
            id,
            status,
            shown,
            samples,
            about,
        };
        Some(match id {
            HostId::Machine(id) => view! { <MachinePane id peer owner admin held/> }.into_any(),
            HostId::Client(id) => view! { <ClientPane id peer owner admin held/> }.into_any(),
        })
    };
    let history = expect_context::<page::History>();
    let pick = Callback::new(move |pick: Pick| {
        search.set(String::new());
        configured.tab.set(Tab::All);
        history.replace(&pick.href());
    });
    let ready = Memo::new(move |_| held.hosts.held.with(Option::is_some));
    let empty = Memo::new(move |_| inventory.read().visible(&filter.read()).next().is_none());
    let missing = move || {
        let Pick::Host(id) = named.get()? else {
            return None;
        };
        let message = match id {
            HostId::Machine(_) => "Machine no longer available",
            HostId::Client(_) => "Tethered client no longer available",
        };
        (ready.get() && host.get().is_none())
            .then(|| view! { <p class="machines-empty">{message}</p> })
    };
    let connect = move || {
        (connecting.get() && ready.get()).then(|| {
            view! { <ConnectPane admin=admin.get() account=account.clone() held about pick/> }
        })
    };
    view! {
        <div class="settings-machines">
            <div class="machines-toolbar">
                <SettingsScopeTabs tab=configured.tab admin=admin/>
                <Field input_type="search" value=search placeholder="Find a machine" size=Size::Toolbar on_change=move |next| search.set(next)/>
                {move || if connecting.get() {
                    view! { <Button label="Cancel" size=Size::Toolbar variant=Variant::Neutral href=Some(Signal::from("settings/machines".to_owned()))/> }.into_any()
                } else {
                    view! { <Button label="Connect a machine" icon=IconName::Plus size=Size::Toolbar variant=Variant::Neutral href=Some(Signal::from(Pick::Connect.href()))/> }.into_any()
                }}
            </div>
            {connect}
            <nav aria-label="Machines" class="machines-list">
                <HostTable key="machines" hosts=inventory filter about
                    selected=Signal::derive(move || host.get().map(HostLine::key_of))
                    sort=sort on_sort=move |next| sort.set(Some(next))/>
                {move || (ready.get() && empty.get()).then(|| view! {
                    <p class="machines-empty">"No machines found"</p>
                })}
            </nav>
            {missing}
            {pane}
        </div>
    }
}

fn samples(held: Held, shown: Memo<Option<HostId>>) -> Memo<Samples> {
    let trends = RwSignal::new(Trends::default());
    Effect::new(move |_| {
        let source = held.hosts.held.read();
        let Some(hosts) = source.as_ref() else { return };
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
    Memo::new(move |_| {
        let id = shown.get();
        trends.with(|trends| {
            let trend = id.and_then(|id| trends.of(id));
            trend.map_or_else(Samples::default, |trend| Samples {
                cpu: trend.cpu.iter().copied().collect(),
                memory: trend.memory.iter().copied().collect(),
            })
        })
    })
}

#[derive(Clone, Copy)]
struct Peer {
    id: HostId,
    status: PeerStatus,
    shown: Memo<Option<HostLine>>,
    samples: Memo<Samples>,
    about: Memo<Option<api::Held>>,
}

/// The common heading, activity and lifecycle of a machine or a tethered client.
#[component]
fn PeerPane(
    peer: Peer,
    kind: String,
    manages: bool,
    #[prop(optional, into)] dirty: Signal<bool>,
    #[prop(optional, into)] refused: Signal<Option<String>>,
    #[prop(optional, into)] on_save: Option<Callback<()>>,
    #[prop(optional, into)] on_revert: Option<Callback<()>>,
    children: Children,
) -> impl IntoView {
    let Peer {
        id,
        status,
        shown,
        samples,
        about,
    } = peer;
    let activity = Activity::new(expect_context::<Held>(), id);
    let title = Signal::derive(move || {
        shown.with(|line| {
            line.as_ref()
                .map(|line| line.host.name.clone())
                .unwrap_or_default()
        })
    });
    let load = Signal::derive(move || shown.with(|line| line.as_ref()?.host.load.clone()));
    let health = Signal::derive(move || {
        shown.with(|line| {
            let state = line.as_ref()?.host.state;
            (status == PeerStatus::Enrolled).then(|| host_glyph(state))
        })
    });
    let state = Signal::derive(move || {
        refused.get().map(|said| (Glyph::Failed, said)).or_else(|| {
            (status == PeerStatus::Revoked).then(|| (Glyph::Cancelled, "Revoked".to_owned()))
        })
    });
    let tasks = Tasks::here();
    let removal = RwSignal::new(None::<String>);
    let remove = move |()| {
        removal.set(None);
        tasks.spawn(async move {
            let done = match status {
                PeerStatus::Enrolled => api::revoke(id).await,
                PeerStatus::Revoked => api::delete_host(id).await,
            };
            if let Err(failure) = done {
                removal.try_set(Some(failure.said()));
            }
        });
    };
    view! {
        <section data-host=HostLine::key_of(id) class="machines-shown">
            <div class="machines-title">
                <SettingsPaneHeader
                    title=title kind=Signal::stored(Some(kind)) health=health status=state
                    action=hosts::action(status) confirm_text=activity.confirm(status)
                    dirty=dirty deletable=manages
                    on_save=crate::components::forward(on_save)
                    on_revert=crate::components::forward(on_revert)
                    on_delete=remove refused=removal
                />
                {activity.launch()}
            </div>
            <MachineHealth load samples/>
            {move || shown.with(|line| line.as_ref()?.fix(about)).map(|fix| view! { <Notice spans=vec![fix]/> })}
            <div class="machines-settings">{children()}</div>
            {activity.workspaces()}
        </section>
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
    peer: Peer,
    owner: Owner,
    admin: bool,
    held: Held,
) -> impl IntoView {
    let configured = expect_context::<Configured>();
    let tasks = Tasks::here();
    let hosts = held.hosts.held;
    let machine = Memo::new(move |_| hosts.with(|hosts| hosts.as_ref()?.machine(id).cloned()));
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
        ..Kind::of(Section::Targets)
    });
    let me = expect_context::<Signed>().name;
    let servers = Memo::new(move |_| {
        let shadowed = machine.with(|machine| {
            hosts.with(|hosts| match (machine, hosts) {
                (Some(machine), Some(hosts)) => hosts::shadowed(machine, &hosts.machines, &me),
                _ => Vec::new(),
            })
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
            ..Kind::of(Section::Mcp)
        }
    });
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
    let withdrawing = RwSignal::new(None::<AccountName>);
    // What was refused of the account last typed to grant the machine to.
    let granting = RwSignal::new(None::<String>);
    let on_edit: OnEdit = Callback::new(move |(path, edit): (settings::Path, Edit)| {
        let key = path.first().cloned().unwrap_or_default();
        if key != "grants" {
            changed.update(|changed| changed.edit(&key, edit));
            return Ok(());
        }
        let change = machine.with_untracked(|machine| {
            let Some(grants) = machine.as_ref().and_then(|machine| machine.grants.as_ref()) else {
                return Ok(None);
            };
            Grant::change(grants.iter().map(String::as_str), edit)
        });
        match change {
            Ok(Some(Grant::Add(added))) => {
                granting.set(None);
                tasks.spawn(async move {
                    if let Err(failure) = api::grant_machine(id, &added, true).await {
                        granting.try_set(Some(failure.said()));
                    }
                });
            }
            Ok(Some(Grant::Withdraw(account))) => withdrawing.set(Some(account)),
            Err(misnamed) => granting.set(Some(misnamed.to_string())),
            Ok(None) => {}
        }
        Ok(())
    });
    let rows = Memo::new(move |_| {
        let machine = machine.read();
        let Some(machine) = machine.as_ref() else {
            return Vec::new();
        };
        changed.get().rows(
            machine,
            manages,
            format!(
                "{} {}",
                machine.platform.os.as_str(),
                machine.platform.arch.as_str()
            ),
            since(machine.connected),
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
        if withdrawing.with(|account| {
            account
                .as_ref()
                .is_some_and(|account| !granted(account.as_str()))
        }) {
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
                    let gone = gone.clone();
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
    // Editors are scoped to the machine name and to the layers that can address it.
    let group = move |kind: Memo<Kind>, key: &'static str| {
        let only = only.clone();
        move || {
            let kind = kind.get();
            let title = kind.section.label();
            let editor = Editor::new(configured, only.clone(), kind);
            view! { <SettingsTablePane editor title key/> }
        }
    };
    let config = (peer.status == PeerStatus::Enrolled).then(|| {
        view! {
            {group(targets, "targets")}
            {group(servers, "mcp-servers")}
        }
    });
    view! {
        <PeerPane peer kind=hosts::kind(&owner) manages dirty refused on_save=save on_revert=move |()| changed.set(Changed::default())>
            <section class="machines-group machines-connection">
                <SectionLabel text="Connection" level=Some(3)/>
                <SettingRows key="General" rows=rows notes=Signal::derive(move || granting.get().map(|said| vec![(vec!["grants".to_owned()], said)]).unwrap_or_default()) on_edit=on_edit/>
                {withdraw}
            </section>
            {config}
        </PeerPane>
    }
}

/// A tethered client: its name, key and terminals, and the targets and MCP servers of the
/// file it was started with, as its terminal told them.
#[component]
fn ClientPane(
    id: skyhook_display::ClientId,
    peer: Peer,
    owner: Owner,
    admin: bool,
    held: Held,
) -> impl IntoView {
    let configured = expect_context::<Configured>();
    let client = Memo::new(move |_| {
        held.hosts
            .held
            .with(|hosts| hosts.as_ref()?.client(id).cloned())
    });
    let rows = Memo::new(move |_| {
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
    view! {
        <PeerPane peer kind=format!("Tethered client · {}", owner.words()) manages=hosts::manages(&owner, admin)>
            <section class="machines-group machines-connection">
                <SectionLabel text="Connection" level=Some(3)/>
                <SettingRows key="General" rows=rows read_only=true on_edit=Callback::new(|_| Ok(()))/>
            </section>
            <ClientFile client configured/>
        </PeerPane>
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FileSection {
    Targets,
    Mcp,
}

impl FileSection {
    fn entries(self) -> Section {
        match self {
            Self::Targets => Section::Targets,
            Self::Mcp => Section::Mcp,
        }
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
    let picked = RwSignal::new(None::<(FileSection, String)>);
    let table = move |section: FileSection| {
        let rows = Signal::derive(move || {
            let selected = picked.get();
            file.with(|file| {
                let Some(file) = file else {
                    return Vec::new();
                };
                let named: Vec<(String, serde_json::Value)> = match section {
                    FileSection::Targets => file
                        .targets
                        .iter()
                        .map(|(name, value)| (name.as_str().to_owned(), value.clone()))
                        .collect(),
                    FileSection::Mcp => file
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
                            FileSection::Targets => record
                                .as_ref()
                                .map(|record| settings::cells(record, &value))
                                .unwrap_or_default(),
                            FileSection::Mcp => vec![(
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
        let mut columns = vec![Column::new("Name", Width::Fr(1.0))];
        if section == FileSection::Targets {
            columns.push(Column::new("Host", Width::Fr(1.0)));
        }
        columns.push(Column::new("Transport", Width::Px(120)));
        let columns = Column::indexed(columns);
        let sorted = RwSignal::new(None::<Sorted<usize>>);
        let label = section.entries().label();
        view! {
            <section class="settings-machines-file-table">
                <SectionLabel text=label level=Some(3)/>
                <DataTable key=format!("file-{}", section.entries().key()) columns=columns rows=rows choose=crate::components::Choose::Radio sort=sorted on_sort=move |next| sorted.set(Some(next))/>
            </section>
        }
    };
    let entry = move || {
        let (section, name) = picked.get()?;
        let value = file.with(|file| {
            let file = file.as_ref()?;
            match section {
                FileSection::Targets => file
                    .targets
                    .iter()
                    .find(|(held, _)| held.as_str() == name)
                    .map(|(_, value)| value.clone()),
                FileSection::Mcp => file.mcp.get(&name).cloned(),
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
                (FileSection::Targets, [key], settings::Control::Text { text, .. })
                    if key == "workspace" && text == "." =>
                {
                    fixed("Home directory".to_owned())
                }
                (FileSection::Targets, [key], _) if key == "via" && row.holds_nothing() => {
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
        <div class="settings-machines-file" aria-label="Config file">
            {move || match file.with(Option::is_some) {
                true => view! { {table(FileSection::Targets)} {table(FileSection::Mcp)} }.into_any(),
                false => view! { <span class="settings-machines-unconnected">"Not connected"</span> }.into_any(),
            }}
            {entry}
        </div>
    }
}

/// What a schema says an entry of a file's `section` may hold, as the account writes it. A
/// file's servers run where its terminal roots sessions, as a machine's do: they are
/// described as a machine's, whose name the description does not depend on.
fn record_of(configured: Configured, section: FileSection) -> Option<skyhook_base::decode::Record> {
    let kind = match section {
        FileSection::Mcp => Kind {
            machine: Some("entry".parse().ok()?),
            ..Kind::of(section.entries())
        },
        FileSection::Targets => Kind::of(section.entries()),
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
    held: Held,
    about: Memo<Option<api::Held>>,
    pick: Callback<Pick>,
) -> impl IntoView {
    let hosts = held.hosts.held;
    let layer = RwSignal::new(Layer::User);
    let waiting = hosts.with_untracked(|hosts| hosts.as_ref().map(Waiting::from_hosts));
    Effect::new(move |_| {
        let owner = Owner::in_layer(layer.get());
        let new = hosts.with(|hosts| {
            waiting
                .as_ref()?
                .enrolled(hosts.as_ref()?, &account, &owner)
        });
        if let Some(new) = new {
            pick.run(Pick::Host(HostId::Machine(new)));
        }
    });
    let owners = admin.then(|| {
        view! {
            <OwnerChoice choices=vec![Layer::User, Layer::System] value=layer on_change=move |next| layer.set(next)/>
        }
    });
    view! {
        <section data-pane="connect" class="settings-machines-host">
            <PageHeader level=Level::Detail title="Connect a machine"/>
            <div class="settings-machines-connect">
                {owners}
                <ConnectMachine layer about/>
            </div>
        </section>
    }
}
