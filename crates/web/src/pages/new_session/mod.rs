//! A new session: its product, the machine and directory it works in, what it runs on and
//! its mode, approvals, MCP servers and scope, kept current with what the server offers
//! there, and its first message with what it attaches. While the account may use no machine at all it shows the
//! steps that connect one instead, until one connects and is chosen; while none it may use
//! is online, each is shown in its state and nothing can be started.

use futures_util::future::AbortHandle;
use leptos::prelude::*;
use leptos_router::hooks::use_query_map;
use skyhook_base::{
    decode::Layer,
    host::{Arch, Os, Platform},
    path::TargetPath,
};
use skyhook_display::{
    Attendance, Directories, Draft, DraftPlace, HostId, MachineId, Place, Workspaces,
    WorkspacesPage, config::delegation::ModelChoice, interaction::ApprovalMode,
    tool::policy::ModeCapabilities,
};

use crate::{
    api,
    completion::{Ask, Asked, Listed},
    components::{
        Approvals, Composer, ComposerKind, ConnectMachine, Enrolment, HostLine, HostView, Icon,
        IconName, ListRow, MachineList, MainHeader, ModeChoices, NewSessionSummary, Older, Opt,
        PageHeader, PickerSheet, Product, ProductPicker, RowControl, SectionLabel, Segment,
        Segmented, SessionOptions, Sorted, Tone, WorkspacePicker, narrow, scope_fields,
    },
    draft::{self, Answer, Chosen, Starter},
    listing::host::Host,
    live, page,
    pages::{
        opening::{current, note, offered, sender},
        shell::Held,
    },
};

/// How long typing pauses before the path is completed again from the directory it
/// completed from last.
const PAUSE_MS: i32 = 200;

/// The platform a daemon is first offered for: the common one where the server holds it.
pub(crate) fn first_platform(daemons: &[Platform]) -> Option<Platform> {
    let common = Platform {
        os: Os::Linux,
        arch: Arch::X86_64,
    };
    (daemons.contains(&common))
        .then_some(common)
        .or_else(|| daemons.first().copied())
}

#[component]
pub fn NewSession() -> impl IntoView {
    let held = expect_context::<Held>();
    let tasks = page::Tasks::here();
    let query = use_query_map();
    let chosen = RwSignal::new(Chosen::default());
    let products = Memo::new(move |_| {
        held.offered.with(|offered| {
            (Starter::Session.products(offered))
                .map(|offered| Product {
                    key: offered.profile.host.to_string(),
                    title: offered.profile.display_name.to_string(),
                    badge: offered.profile.badge.clone(),
                })
                .collect::<Vec<_>>()
        })
    });
    let product = Memo::new(move |_| {
        held.offered.with(|offered| {
            chosen.with(|chosen| {
                (chosen.product(Starter::Session, offered))
                    .map(|offered| offered.profile.host.clone())
            })
        })
    });

    // The machines the account may use, in their states; none until the hosts are read.
    let counts = held.counts();
    let usable = Memo::new(move |_| {
        counts.with(|counts| {
            let sessions = |id| {
                counts
                    .as_ref()
                    .map_or(0, |counts| counts.on(HostId::Machine(id)))
            };
            held.hosts.held.with(|hosts| {
                let hosts = hosts.as_ref()?;
                Some(
                    (hosts.machines.iter())
                        .filter(|machine| machine.uses)
                        .map(|machine| {
                            let workspace = machine.workspace.clone();
                            (
                                machine.id,
                                Host::machine(machine, sessions(machine.id)),
                                workspace,
                            )
                        })
                        .collect::<Vec<_>>(),
                )
            })
        })
    });
    let asked = Memo::new(move |_| {
        query.with(|query| {
            Some((
                MachineId(query.get("machine")?.parse().ok()?),
                query.get("workspace"),
            ))
        })
    });
    let machine = Memo::new(move |_| {
        let asked = asked.with(|asked| asked.as_ref().map(|(id, _)| *id));
        let first = usable.with(|usable| {
            usable
                .iter()
                .flatten()
                .find(|(_, host, _)| host.starts)
                .map(|(id, ..)| *id)
        });
        chosen.with(|chosen| chosen.machine(asked, first))
    });
    let machine_name = Signal::derive(move || {
        let id = machine.get();
        usable.with(|usable| {
            (usable.iter().flatten())
                .find(|(held, ..)| Some(*held) == id)
                .map(|(_, host, _)| host.name.clone())
                .unwrap_or_else(|| id.map(|id| format!("Machine {id}")).unwrap_or_default())
        })
    });
    let host_lines = Memo::new(move |_| {
        usable.with(|usable| {
            (usable.iter().flatten())
                .map(|(_, host, _)| HostLine {
                    host: host.clone(),
                    href: None,
                    fix: None,
                })
                .collect::<Vec<_>>()
        })
    });
    let search = RwSignal::new(String::new());
    let sort = RwSignal::new(None::<Sorted>);

    // The directories used on the machine chosen, the newest first, as many pages of them
    // as were asked for, and why the last page asked for was refused; a page answered once
    // another machine is chosen is not added.
    let pages = RwSignal::new((None, WorkspacesPage::default()));
    let unlisted = RwSignal::new(None::<String>);
    let add = move |on: MachineId, after| {
        let Some(sessions) = held.link.0.get_untracked() else {
            return;
        };
        tasks.spawn(async move {
            let page = sessions.call(Workspaces { machine: on, after }).await;
            if machine.get_untracked() != Some(on) {
                return;
            }
            match page {
                Ok(page) => {
                    unlisted.try_set(None);
                    pages.try_update(|(_, used)| used.add(after, page));
                }
                Err(refusal) => drop(unlisted.try_set(Some(refusal.to_string()))),
            }
        });
    };
    Effect::new(move |_| {
        let (Some(_), Some(machine)) = (held.link.0.get(), machine.get()) else {
            return;
        };
        pages.set((Some(machine), WorkspacesPage::default()));
        unlisted.set(None);
        add(machine, None);
    });
    let more = Signal::derive(move || {
        pages.with(|(_, used)| {
            let after = used.next?;
            Some(Older {
                shown: used.workspaces.len() as u64,
                total: u64::from(used.total),
                noun: "workspace",
                on_more: Callback::new(move |()| {
                    if let Some(machine) = machine.get_untracked() {
                        add(machine, Some(after));
                    }
                }),
            })
        })
    });
    // The machine's own directory.
    let own = Memo::new(move |_| {
        let id = machine.get();
        usable.with(|usable| {
            (usable.iter().flatten())
                .find(|(held, ..)| Some(*held) == id)
                .and_then(|(.., own)| own.clone())
        })
    });
    let workspace = Memo::new(move |_| {
        let asked = asked.get().and_then(|(_, path)| path);
        own.with(|own| {
            chosen.with(|chosen| {
                // The machine can change before the effect resetting its page runs.
                pages.with(|(on, page)| {
                    let used = if *on == machine.get() {
                        page.workspaces.as_slice()
                    } else {
                        &[]
                    };
                    chosen.workspace(asked.as_deref(), used, own.as_ref())
                })
            })
        })
    });
    let on_path = Callback::new(move |path: String| {
        if let Some(id) = machine.get_untracked() {
            chosen.update(|chosen| chosen.destination = Some((id, Some(path))));
        }
    });
    let used_paths = Signal::derive(move || {
        pages.with(|(_, used)| {
            (used.workspaces.iter())
                .map(|path| path.as_str().to_owned())
                .collect::<Vec<_>>()
        })
    });

    // The directories that complete the path, asked of the machine while the path has the
    // focus and a session can be rooted there: one answer awaited at a time, which what
    // is typed next drops unless it can still answer it.
    let focused = RwSignal::new(false);
    let starts = Memo::new(move |_| {
        let id = machine.get();
        usable.with(|usable| {
            (usable.iter().flatten()).any(|(held, host, _)| Some(*held) == id && host.starts)
        })
    });
    let now = Memo::new(move |_| {
        (focused.get() && starts.get())
            .then(|| workspace.with(|path| Asked::of(path)))
            .flatten()
    });
    let answer = RwSignal::new(None::<Listed>);
    let awaited = StoredValue::new(None::<(Asked, AbortHandle)>);
    let pausing = StoredValue::new(None::<AbortHandle>);
    let unpause = move || {
        if let Some(held) = pausing.try_update_value(Option::take).flatten() {
            held.abort();
        }
    };
    let unawait = move || {
        if let Some((_, held)) = awaited.try_update_value(Option::take).flatten() {
            held.abort();
        }
    };
    let ask = move |asked: Asked| {
        unawait();
        let (Some(sessions), Some(machine), Some(product)) = (
            held.link.0.get_untracked(),
            machine.get_untracked(),
            product.get_untracked(),
        ) else {
            return;
        };
        let call = Directories {
            product,
            machine,
            dir: asked.dir.clone(),
            beginning: asked.beginning.clone(),
        };
        let asking = asked.clone();
        let task = tasks.spawn(async move {
            let replied = sessions.call(call).await;
            awaited.set_value(None);
            if let Ok(names) = replied {
                let arrived = now.with_untracked(|now| Listed::arrived(asked, names, now.as_ref()));
                if arrived.is_some() {
                    answer.try_set(arrived);
                }
            }
        });
        awaited.set_value(Some((asking, task)));
    };
    Effect::new(move |_| {
        machine.track();
        answer.set(None);
        unawait();
    });
    Effect::new(move |_| {
        let now = now.get();
        let held = answer.get();
        let awaiting =
            awaited.with_value(|awaited| awaited.as_ref().map(|(asked, _)| asked.clone()));
        unpause();
        match Ask::as_typed(now.as_ref(), held.as_ref(), awaiting.as_ref()) {
            Ask::Not if now.is_none() => unawait(),
            Ask::Not => {}
            Ask::Now(asked) => ask(asked),
            Ask::Paused(asked) => {
                unawait();
                let task = tasks.spawn(async move {
                    page::wait(PAUSE_MS).await;
                    pausing.set_value(None);
                    ask(asked);
                });
                pausing.set_value(Some(task));
            }
        }
    });
    let completions = Memo::new(move |_| {
        now.with(|now| {
            answer.with(|held| match (now, held) {
                (Some(now), Some(held)) => held.shown(now),
                _ => Vec::new(),
            })
        })
    });

    // Named its workspace, whose file sets the modes it offers, once typing it settles.
    let draft = live::follow(held.link, move || {
        if !starts.get() {
            return None;
        }
        let workspace =
            workspace.with(|path| (!path.trim().is_empty()).then(|| TargetPath::new(path.trim())));
        Some(Draft {
            product: product.get()?,
            place: DraftPlace::Machine {
                machine: machine.get()?,
                workspace,
            },
            attendance: Attendance::Attended,
            blocked: ModeCapabilities::empty(),
        })
    });
    let picking = RwSignal::new(false);

    let choices = Signal::derive(move || {
        offered(draft, |catalog| draft::choices(&catalog.catalog)).unwrap_or_default()
    });
    let choice = Signal::derive(move || {
        chosen
            .with(|chosen| chosen.choice.clone())
            .or_else(|| offered(draft, |catalog| catalog.preselected.clone()).flatten())
    });
    // Each mode offered with what it says of itself, and as the wide form's select names it.
    let mode_rows = Signal::derive(move || {
        offered(draft, |catalog| draft::modes(&catalog.catalog)).unwrap_or_default()
    });
    let modes = Signal::derive(move || {
        mode_rows.with(|rows| {
            let mut options = (rows.iter())
                .map(|(name, said)| match said.is_empty() {
                    true => Opt::new(name.as_str(), name.clone()),
                    false => Opt::new(name.as_str(), format!("{name} · {said}")),
                })
                .collect::<Vec<_>>();
            if let Some(name) = chosen.with(|chosen| chosen.mode.clone())
                && !rows.iter().any(|(value, _)| value == name.as_str())
            {
                options.push(Opt::new(name.to_string(), format!("{name} · unavailable")));
            }
            options
        })
    });
    let mode = Signal::derive(move || {
        chosen
            .with(|chosen| chosen.mode.as_ref().map(ToString::to_string))
            .or_else(|| offered(draft, |catalog| catalog.default_mode.to_string()))
            .unwrap_or_default()
    });
    let approvals = Signal::derive(move || {
        chosen
            .with(|chosen| offered(draft, |catalog| chosen.approvals(catalog)))
            .flatten()
    });
    let capabilities = Signal::derive(move || {
        let mode = mode.get();
        let granted = offered(draft, |catalog| {
            let entry = catalog
                .catalog
                .modes
                .iter()
                .find(|(name, _)| name.as_str() == mode);
            entry.map(|(_, entry)| {
                entry
                    .capabilities
                    .iter()
                    .map(|capability| capability.as_str().to_owned())
                    .collect::<Vec<_>>()
            })
        });
        granted.flatten().unwrap_or_default()
    });
    let children = Signal::derive(move || {
        let ModelChoice::Delegation(name) = choice.get()? else {
            return None;
        };
        let models = offered(draft, |catalog| {
            let delegation = catalog.catalog.delegation(&name)?;
            let models: Vec<String> = delegation
                .children
                .iter()
                .map(|(model, _)| model.to_string())
                .collect();
            (!models.is_empty()).then_some(models)
        });
        models.flatten().map(|models| (name.to_string(), models))
    });
    let servers = Signal::derive(move || {
        let servers = chosen.with(|chosen| {
            offered(draft, |catalog| {
                let on = chosen.mcp(catalog);
                (catalog.catalog.mcp.keys())
                    .map(|name| (name.clone(), on.contains(name)))
                    .collect::<Vec<_>>()
            })
        });
        servers.unwrap_or_default()
    });
    let fields = Memo::new(move |_| {
        offered(draft, |catalog| {
            chosen.with(|chosen| chosen.fields(catalog))
        })
        .unwrap_or_default()
    });
    let answer = Callback::new(move |(at, answer): (usize, Answer)| {
        chosen.update(|chosen| {
            chosen.scope.insert(at, answer);
        })
    });
    let scope = move || {
        offered(draft, |catalog| {
            catalog
                .form
                .as_ref()
                .map(|form| scope_fields(form, fields, answer))
        })
        .flatten()
    };
    let placeholder = Signal::derive(move || {
        offered(draft, |catalog| {
            catalog.form.as_ref().map(|form| form.message.clone())
        })
        .flatten()
        .unwrap_or_else(|| "What should it do?".to_owned())
    });
    // What would start now, from what is offered and chosen.
    let sending = sender(chosen, move |attached| {
        let place = Place::Machine {
            machine: machine.get()?,
            workspace: workspace.with(|path| TargetPath::new(path.trim())),
        };
        let product = product.get()?;
        current(draft, |catalog| {
            chosen.with(|chosen| {
                chosen.start_with(catalog, &product, place, attached, &fields.read())
            })
        })
        .flatten()
    });
    let refused = note(sending, draft, chosen);
    let note = Signal::derive(move || {
        if machine.get().is_some() && !starts.get() {
            Some(format!(
                "{} is unavailable. Choose another machine or wait for it to return.",
                machine_name.get()
            ))
        } else {
            refused.get()
        }
    });

    // The steps that connect a machine, while the account may use none.
    let first_run = Memo::new(move |_| {
        machine.get().is_none() && usable.with(|usable| usable.as_ref().is_some_and(Vec::is_empty))
    });
    let enrolment = Enrolment::new(Layer::User);
    let masked = RwSignal::new(true);
    let server = RwSignal::new(None::<api::Held>);
    let platform = RwSignal::new(None::<Platform>);
    Effect::new(move |_| {
        if !first_run.get() {
            return;
        }
        enrolment.read();
        tasks.spawn(async move {
            if let Some(held) = api::server().await.ok().and_then(|about| about.held) {
                platform.try_set(first_platform(&held.daemons));
                server.try_set(Some(held));
            }
        });
    });
    let connect = move || {
        let about = server.get()?;
        let first = first_platform(&about.daemons)?;
        let chosen = Signal::derive(move || platform.get().unwrap_or(first));
        Some(view! {
            <ConnectMachine
                enrolment=enrolment
                masked=masked
                on_mask=move |next| masked.set(next)
                platforms=about.daemons.clone()
                platform=chosen
                on_platform=move |next| platform.set(Some(next))
                server=about.daemon_server()
            />
        })
    };

    let pick_product = Callback::new(move |key: String| {
        if let Ok(picked) = key.parse() {
            chosen.update(|chosen| *chosen = chosen.of_product(picked));
        }
    });
    let product_picker = move || {
        view! {
            <ProductPicker
                products=products.get()
                value=Signal::derive(move || product.get().map(|product| product.to_string()))
                on_pick=pick_product
            />
        }
    };
    let ready = Memo::new(move |_| machine.get().is_some());
    // A machine picked by its row's key; a row of anything else picks nothing.
    let pick_machine = Callback::new(move |key: String| {
        let id = key.strip_prefix('m').and_then(|id| id.parse().ok());
        if let Some(id) = id {
            chosen.update(|chosen| {
                chosen.destination = Some((MachineId(id), None));
            });
        }
    });
    let machines = move || {
        view! {
            <MachineList
                hosts=host_lines
                view=HostView::Pick
                selected=Signal::derive(move || machine.get().map(|id| HostLine::key_of(HostId::Machine(id))))
                on_pick=pick_machine
                sort=sort
                on_sort=move |next| sort.set(Some(next))
                search=search
                on_search=move |next| search.set(next)
            />
        }
    };
    let workspace_picker = move || {
        view! {
            <WorkspacePicker
                machine=machine_name
                path=workspace
                on_path=on_path
                used=used_paths
                more=more
                unlisted=unlisted
                completions=completions
                on_focus=move |now| focused.set(now)
            />
        }
    };
    let pick_choice = Callback::new(move |next| chosen.update(|chosen| chosen.choice = Some(next)));
    let pick_mode =
        Callback::new(move |name: String| chosen.update(|chosen| chosen.mode = name.parse().ok()));
    let pick_approvals =
        Callback::new(move |next| chosen.update(|chosen| chosen.approvals = Some(next)));
    let parts = move || {
        ready.get().then(|| {
            view! {
                {workspace_picker()}
                <SessionOptions
                    choices=choices
                    choice=choice
                    on_choose=pick_choice
                    picking=picking
                    on_picking=move |open| picking.set(open)
                    modes=modes
                    mode=mode
                    on_mode=pick_mode
                    approvals=approvals
                    on_approvals=pick_approvals
                />
                {scope}
            }
        })
    };
    let composer = move || {
        view! {
            <Composer
                kind=ComposerKind::Start
                placeholder=placeholder
                text=Signal::derive(move || chosen.with(|chosen| chosen.message.clone()))
                on_text=move |typed| chosen.update(|chosen| chosen.message = typed)
                sendable=sending.sendable
                on_send=sending.send
                attach=sending.attach
                refused=note
            />
        }
    };
    // What a session gets is told once a machine it can start on is chosen.
    let summary = move || {
        ready.get().then(|| {
            view! {
                <NewSessionSummary
                    mode=mode
                    capabilities=capabilities
                    children=children
                    servers=servers
                    on_server=move |(name, on): (String, bool)| chosen.update(|chosen| {
                        chosen.mcp.insert(name, on);
                    })
                />
            }
        })
    };
    let submit = |event: leptos::ev::SubmitEvent| event.prevent_default();
    // A phone's form: a row for each of where, in what and on what it starts, the scope its
    // product asks, the machines to pick from, the message last; what it runs on picked in a
    // sheet.
    let placing = RwSignal::new(false);
    let using = Memo::new(move |_| {
        let chosen = choice.get()?;
        let held = choices.with(|choices| draft::named(choices, &chosen));
        let told = approvals.get().map(|mode| match mode {
            ApprovalMode::Ask => "Approvals: Ask",
            ApprovalMode::Allow => "Approvals: Allow",
        });
        let mut detail = Vec::new();
        if held.delegation() {
            detail.push(held.detail.clone());
        }
        detail.push(mode.get());
        detail.extend(told.map(str::to_owned));
        Some((held.delegation(), held.title, detail.join(" · ")))
    });
    let close = Callback::new(move |()| picking.set(false));
    let picker = move || {
        picking.get().then(|| {
            let modes = ModeChoices {
                modes: mode_rows,
                value: mode,
                on_pick: pick_mode,
            };
            let approving = Approvals {
                value: approvals,
                on_pick: pick_approvals,
            };
            view! {
                <PickerSheet
                    modes=Some(modes)
                    choices=choices
                    value=choice
                    on_pick=pick_choice
                    approvals=Some(approving)
                    now=held.now
                    on_close=close
                />
            }
        })
    };
    let product_pills = Signal::derive(move || {
        (products.get().into_iter())
            .map(|product| Segment {
                badge: product.badge,
                ..Segment::new(product.key, product.title)
            })
            .collect::<Vec<_>>()
    });
    let phone_machines = move || {
        host_lines.get().into_iter().map(|line| {
            let key = line.key();
            let checked = {
                let key = key.clone();
                Signal::derive(move || machine.get().map(|id| HostLine::key_of(HostId::Machine(id))) == Some(key.clone()))
            };
            let pick = Callback::new(move |()| pick_machine.run(key.clone()));
            view! { <ListRow title=line.host.name.clone() detail=line.host.held() mono=true control=RowControl::Choice { checked, on_press: pick }/> }
        }).collect_view()
    };
    let phone = move || {
        view! {
            <div class="new-session-phone">
                <div class="new-session-rows">
                    <a href=format!("{}#new-session-machines", crate::listing::SESSIONS.create.href) class="new-session-row" data-sk-hover="true">
                        <span class="new-session-lead">"To"</span>
                        <span class="new-session-words">
                            <span class="new-session-title">{machine_name}</span>
                            <span class="new-session-detail">{move || {
                                let id = machine.get();
                                host_lines.with(|lines| lines.iter().find(|line| Some(line.host.id) == id.map(HostId::Machine)).map(|line| line.host.held()))
                            }}</span>
                        </span>
                        <Icon icon=IconName::ChevronRight size=10 tone=Tone::Muted/>
                    </a>
                    <button type="button" class="new-session-row" data-sk-hover="true" on:click=move |_| placing.update(|open| *open = !*open)>
                        <span class="new-session-lead">"In"</span>
                        <span class="new-session-words"><span class="new-session-title">{workspace}</span></span>
                        <Icon icon=IconName::ChevronRight size=10 tone=Tone::Muted/>
                    </button>
                    {move || placing.get().then(|| view! {
                        <div class="new-session-place">
                            {workspace_picker()}
                        </div>
                    })}
                    <div class="new-session-row">
                        <span class="new-session-lead">"As"</span>
                        <Segmented
                            options=product_pills
                            value=Signal::derive(move || product.get().map(|product| product.to_string()).unwrap_or_default())
                            pills=true
                            on_change=pick_product
                        />
                    </div>
                    <button type="button" class="new-session-row" data-sk-hover="true" on:click=move |_| picking.set(true)>
                        <span class="new-session-lead">"Using"</span>
                        <span class="new-session-words">
                            {move || using.get().map(|(delegation, title, detail)| view! {
                                <span class="new-session-title">
                                    {delegation.then(|| view! { <Icon icon=IconName::Delegation size=12 tone=Tone::Second/> })}
                                    {title}
                                </span>
                                <span class="new-session-detail">{detail}</span>
                            })}
                        </span>
                        <Icon icon=IconName::ChevronRight size=10 tone=Tone::Muted/>
                    </button>
                    {move || scope().map(|scope| view! {
                        <div class="new-session-row new-session-row-top">
                            <span class="new-session-lead">"Scope"</span>
                            <div class="new-session-scope">{scope}</div>
                        </div>
                    })}
                </div>
                <section id="new-session-machines" aria-labelledby="new-session-machines-title" class="new-session-machines">
                    <span class="new-session-machines-label"><SectionLabel text="Machines" id="new-session-machines-title"/></span>
                    <div role="radiogroup" aria-labelledby="new-session-machines-title" class="new-session-machines-rows">{phone_machines}</div>
                </section>
            </div>
            <div class="new-session-phone-end">{composer}</div>
            {picker}
        }
    };
    let narrow = narrow();
    // Alone, the steps that connect a machine take a narrower column.
    let body = move |alone| match alone {
        true => view! {
            <form class="new-session-form new-session-alone" on:submit=submit>
                {product_picker}
                {connect}
            </form>
        }
        .into_any(),
        false => view! {
            <div class="new-session">
                <form class="new-session-form" on:submit=submit>
                    {product_picker}
                    {machines}
                    {parts}
                    <div class="new-session-end">{composer}</div>
                </form>
                <div class="new-session-aside">{summary}</div>
            </div>
        }
        .into_any(),
    };
    move || match (narrow.get(), first_run.get()) {
        (true, false) => view! {
            <PageHeader title="New session" cancel="sessions"/>
            {phone}
        }
        .into_any(),
        (_, alone) => view! {
            <MainHeader ruled=true><PageHeader title="New session" cancel="sessions"/></MainHeader>
            {body(alone)}
        }
        .into_any(),
    }
}
