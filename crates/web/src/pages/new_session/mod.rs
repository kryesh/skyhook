//! New sessions use the workspace selected by the signed-in frame. Changing it
//! keeps the draft and its attachments, but the workspace's catalog must answer
//! before the session can start.

use leptos::{either::Either, prelude::*};
use leptos_router::hooks::use_url;
use skyhook_base::decode::Layer;
use skyhook_display::{
    HostId, Place, PreferencesFor, WorkspaceScope, config::delegation::ModelChoice,
    identity::HostName,
};

use crate::{
    components::{
        ApprovalsChoice, Button, ChoiceField, Composer, ComposerKind, ConnectMachine, IconName,
        Level, ModePicker, ModelPicker, NewSessionSummary, Opt, PageHeader, ProductPicker,
        SectionLabel, Shortcut, SidebarToggle, Size, SwitcherHandle, Variant, scope_fields,
    },
    draft::{self, Answer, Chosen, Starter},
    listing::{
        SESSIONS, Saved,
        dock::{Area, WorkspaceLink, starting, with_product},
    },
    pages::{
        opening::{current, draft_field, follow, note, offered, sender},
        shell::{Held, Navigation},
        workspaces::NewWorkspace,
    },
};

#[component]
pub fn NewSession() -> impl IntoView {
    let held = expect_context::<Held>();
    let navigation = expect_context::<Navigation>();
    let url = use_url();
    let chosen = RwSignal::new(Chosen::default());
    let product = navigation.product;
    Effect::watch(
        move || product.get(),
        move |_, _, _| chosen.update(Chosen::switch_product),
        false,
    );

    // Reset the form on workspace navigation or an explicit reselect, not
    // when switching products in the same draft.
    let history = expect_context::<crate::page::History>();
    let hint = move || {
        navigation.requested.with(|link| match link {
            WorkspaceLink::New(machine) => Some(*machine),
            _ => None,
        })
    };
    let adding = RwSignal::new(false);
    Effect::new(move |_| {
        history.reselected.track();
        adding.set(hint().is_some());
    });

    let pick_product = move |picked: HostName| {
        let href = url.with_untracked(|url| format!("{}?{}", SESSIONS.create.href, url.search()));
        history.visit(&with_product(&href, &picked));
    };
    let select = Callback::new(move |href: String| {
        history.visit(&match product.get_untracked() {
            Some(product) => with_product(&href, &product),
            None => href,
        });
    });
    let on_save = Callback::new(move |workspace: Saved| {
        if let HostId::Machine(machine) = workspace.host {
            let href = starting(machine, &workspace.path, product.get_untracked().as_ref());
            if untrack(hint).is_some() {
                history.replace(&href);
            } else {
                history.visit(&href);
            }
            adding.set(false);
        }
    });
    // The same launch links the dock offers, including roots known only from sessions.
    let workspaces = Memo::new(move |_| {
        navigation.places.with(|places| {
            places
                .iter()
                .filter_map(|(area, place)| {
                    let Area::Sessions(WorkspaceScope::Host { path, .. }) = area else {
                        return None;
                    };
                    let href = place.create.as_ref()?;
                    let host = place.host.as_ref()?;
                    Some(Opt {
                        detail: Some(format!("{host} · {path}")),
                        ..Opt::new(href.clone(), &place.label)
                    })
                })
                .collect::<Vec<_>>()
        })
    });
    let selected = navigation.create;
    let destination = Memo::new(move |_| {
        let workspace = navigation.current.get()?;
        let HostId::Machine(machine) = workspace.host else {
            return None;
        };
        selected.with(Option::is_some).then(|| Place::Machine {
            machine,
            workspace: workspace.path.into(),
        })
    });
    let (draft, attach) = follow(chosen, move || {
        Some(PreferencesFor {
            product: product.get()?,
            place: destination.get()?,
        })
    });
    let choices = Signal::derive(move || {
        offered(draft, |catalog| held.choices(&catalog.catalog)).unwrap_or_default()
    });
    let choice = Signal::derive(move || {
        chosen
            .with(|chosen| chosen.choice.clone())
            .or_else(|| offered(draft, |catalog| catalog.preselected.clone()).flatten())
    });
    let modes = Signal::derive(move || {
        offered(draft, |catalog| draft::modes(&catalog.catalog)).unwrap_or_default()
    });
    let mode = Memo::new(move |_| {
        offered(draft, |catalog| {
            chosen.with(|chosen| chosen.mode_label(catalog))
        })
        .unwrap_or_default()
    });
    // The steps that connect a machine, while the account may use none.
    let first_run = Memo::new(move |_| {
        held.hosts.held.with(|hosts| {
            hosts
                .as_ref()
                .is_some_and(|hosts| !hosts.machines.iter().any(|machine| machine.uses))
        })
    });
    let ready =
        Memo::new(move |_| !first_run.get() && !adding.get() && current(draft, |_| ()).is_some());
    let approvals = Memo::new(move |_| {
        if !ready.get() {
            return None;
        }
        chosen
            .with(|chosen| offered(draft, |catalog| chosen.approvals(catalog)))
            .flatten()
    });
    let capabilities = Signal::derive(move || {
        let granted = offered(draft, |catalog| {
            let entry = chosen.with(|chosen| catalog.catalog.modes.get(chosen.mode(catalog)));
            entry.map(|entry| {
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
        if !ready.get() {
            return None;
        }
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
    let sending = sender(chosen, attach, move |attached| {
        if adding.get() {
            return None;
        }
        let place = destination.get()?;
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
        if !adding.get()
            && destination.with(Option::is_none)
            && let Some(workspace) = navigation.current.get()
        {
            Some(format!(
                "{} is unavailable. Choose another workspace or wait for it to return.",
                workspace.label()
            ))
        } else {
            refused.get()
        }
    });

    let about = held.about.daemons(first_run);
    let workspace_picker = move || {
        if adding.get() {
            let initial =
                untrack(hint).or_else(|| match navigation.current.get_untracked()?.host {
                    HostId::Machine(id) => Some(id),
                    HostId::Client(_) => None,
                });
            return view! {
                <NewWorkspace initial=initial on_save=on_save on_cancel=move |()| adding.set(false)/>
            }.into_any();
        }
        let placeholder = Signal::derive(move || {
            if workspaces.with(Vec::is_empty) {
                "No available workspaces".to_owned()
            } else {
                "Choose a workspace…".to_owned()
            }
        });
        view! {
            <div class="new-session-workspace">
                <ChoiceField label="Workspace" options=workspaces placeholder
                    value=selected
                    on_change=select/>
                <Button label="New workspace" icon=IconName::Plus variant=Variant::Text
                    on_press=move |()| adding.set(true)/>
            </div>
        }
        .into_any()
    };
    // Only the pickers depend on the catalog. Keep the field, its focus and its
    // caret in place through workspace changes and the catalog arriving.
    let pickers = move || {
        ready.get().then(|| {
            let model = ModelPicker::draft(
                choices,
                choice,
                Callback::new(move |next| chosen.update(|chosen| chosen.choice = Some(next))),
            );
            let mode = ModePicker {
                handle: SwitcherHandle::new(Shortcut::MODE),
                modes,
                value: mode.into(),
                on_pick: Callback::new(move |name: String| {
                    chosen.update(|chosen| chosen.mode = name.parse().ok())
                }),
            };
            view! {
                {model.switcher()}
                {mode.switcher()}
                {model.button()}
                {mode.button()}
            }
        })
    };
    let composer = move || {
        view! {
            <Composer
                field=draft_field(Starter::Session)
                kind=ComposerKind::Session
                placeholder=placeholder
                text=Signal::derive(move || chosen.with(|chosen| chosen.message.clone()))
                on_text=move |typed| chosen.update(|chosen| chosen.message = typed)
                sendable=sending.sendable
                on_send=sending.send
                primary="Start session"
                attach=sending.attach
                refused=note>
                {pickers}
            </Composer>
        }
    };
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
    view! {
        <div class="new-session">
            <header class="session-header">
                <div class="session-header-head">
                    <SidebarToggle/>
                    <h1 class="session-header-title">{SESSIONS.create.label}</h1>
                    <ProductPicker offered=held.offered value=product on_pick=pick_product/>
                </div>
                <div class="new-session-actions">
                    {move || approvals.get().map(|value| view! {
                        <ApprovalsChoice value draft=true on_pick=move |next| {
                            chosen.update(|chosen| chosen.approvals = Some(next))
                        }/>
                    })}
                    <Button label="Cancel" variant=Variant::Text size=Size::Toolbar href=Some(navigation.history_link(SESSIONS))/>
                </div>
            </header>
            {move || if first_run.get() {
                Either::Left(view! {
                    <form class="new-session-connect" on:submit=submit>
                        <section aria-labelledby="connect-machine-title" class="new-session-connect-section">
                            <SectionLabel text="Machine" id="connect-machine-title"/>
                            <PageHeader level=Level::Section title="No machine connected"/>
                            <ConnectMachine layer=Signal::stored(Layer::User) about/>
                        </section>
                    </form>
                })
            } else {
                Either::Right(view! {
                    <form class="new-session-form" on:submit=submit>
                        <div class="new-session-setup">
                            <div class="new-session-fields">
                                {workspace_picker}
                                {scope}
                            </div>
                            {summary}
                        </div>
                        <div class="new-session-end">{composer}</div>
                    </form>
                })
            }}
        </div>
    }
}
