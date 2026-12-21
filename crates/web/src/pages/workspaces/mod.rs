//! The account's saved workspaces and the directories known from its sessions.

use leptos::{either::Either, prelude::*};
use leptos_router::hooks::{use_location, use_params_map};
use skyhook_display::{ForgetWorkspace, HostId, MachineId, SaveWorkspace};
use wasm_bindgen::JsCast as _;

use crate::{
    components::{
        Action, Button, ChoiceField, Field, HostLine, IconName, Notice, NoticeTone, Opt,
        SidebarToggle, Size, Tag, Variant, WorkspacePath,
    },
    draft::Starter,
    listing::dock::{Area, edit_workspace, editing},
    live::{self, Followed, Link, SavedDirectories},
    page,
    pages::shell::{Held, Navigation, Place},
};

pub use crate::listing::Saved;

pub(super) fn adding_on(machine: MachineId) -> String {
    let href = crate::listing::SESSIONS.create.href;
    format!("{href}?machine={}", machine.0)
}

type Done = Callback<Result<Saved, String>>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Change {
    Save,
    Edit,
    Forget,
}

/// One catalog per signed-in frame. A change can outlive its form, but its answer
/// belongs only to this connection and its callback only to the original form.
#[derive(Clone, Copy)]
pub struct Catalog {
    pub saved: Followed<SavedDirectories>,
    link: Link,
    tasks: page::Tasks,
    changing: RwSignal<Option<Done>>,
}

impl Catalog {
    pub fn new(link: Link) -> Self {
        let catalog = Self {
            saved: live::follow(link, || Some(SavedDirectories)),
            link,
            tasks: page::Tasks::here(),
            changing: RwSignal::new(None),
        };
        Effect::new(move |_| {
            link.0.track();
            catalog.tasks.end();
            if let Some(done) = catalog.changing.get_untracked() {
                catalog.changing.set(None);
                done.try_run(Err(
                    "Connection lost. Check the workspace before trying again.".into(),
                ));
            }
        });
        catalog
    }

    /// History can resolve against session roots alone if the initial read failed.
    pub fn ready(self) -> bool {
        self.saved.held.with(Option::is_some) || self.saved.refused.with(Option::is_some)
    }

    pub fn error(self) -> Option<String> {
        self.saved
            .refused
            .with(|why| why.as_ref().map(ToString::to_string))
    }

    pub fn retry(self) {
        self.saved.retry();
    }

    fn editable(self) -> bool {
        self.saved.held.with(Option::is_some)
            && self.saved.refused.with(Option::is_none)
            && self.link.0.with(Option::is_some)
            && self.changing.with(Option::is_none)
    }

    fn change(self, change: Change, workspace: Saved, done: Done) {
        let Some(sessions) = self
            .link
            .0
            .get_untracked()
            .filter(|_| untrack(|| self.editable()))
        else {
            return done.run(Err(
                "Workspaces are still syncing. Try again when connected.".into(),
            ));
        };
        self.changing.set(Some(done));
        self.tasks.spawn(async move {
            // The reply settles this form only. The subscription orders every
            // change, including this one, with concurrent edits and deletions.
            let result = match change {
                Change::Forget => sessions
                    .call(ForgetWorkspace {
                        host: workspace.host,
                        path: workspace.path.clone(),
                    })
                    .await
                    .map(|()| workspace),
                Change::Save | Change::Edit => {
                    sessions
                        .call(SaveWorkspace {
                            host: workspace.host,
                            path: workspace.path,
                            title: workspace
                                .title
                                .map(Some)
                                .or((change == Change::Edit).then_some(None)),
                        })
                        .await
                }
            };
            self.changing.set(None);
            done.try_run(result.map_err(|error| error.to_string()));
        });
    }
}

fn place(row: &Saved) -> Memo<Option<Place>> {
    let nav = expect_context::<Navigation>();
    let area = Area::from(row);
    Memo::new(move |_| nav.places.with(|places| places.get(&area).cloned()))
}

fn host_name(place: Memo<Option<Place>>, id: HostId) -> String {
    place
        .with(|place| place.as_ref().and_then(|place| place.host.clone()))
        .unwrap_or_else(|| format!("Unavailable ({})", HostLine::key_of(id)))
}

fn catalog_status(catalog: Catalog) -> impl IntoView {
    move || match catalog.error() {
        None if !catalog.ready() => {
            view! { <span role="status">"Loading workspaces…"</span> }.into_any()
        }
        Some(text) => {
            let retry = Action {
                on_press: Some(Callback::new(move |()| catalog.retry())),
                ..Action::new("Retry", Variant::Neutral)
            };
            view! { <Notice title="Could not load saved workspaces" lines=vec![text] tone=NoticeTone::Bad actions=vec![retry]/> }.into_any()
        }
        _ => ().into_any(),
    }
}

#[component]
pub fn ManageWorkspaces() -> impl IntoView {
    let held = expect_context::<Held>();
    let catalog = expect_context::<Catalog>();
    let all = expect_context::<Navigation>().all;
    let params = use_params_map();
    let query = use_location().search;
    let adding = Memo::new(move |_| params.with(|params| params.get_str("path") == Some("new")));
    let edit = Memo::new(move |_| edit_workspace(&query.read()));
    let heading = move || {
        if adding.get() {
            "New workspace"
        } else if edit.with(Option::is_some) {
            "Edit workspace"
        } else {
            "Workspaces"
        }
    };
    let body = move || {
        if adding.get() {
            return view! { <WorkspaceForm/> }.into_any();
        }
        if let Some((host, path)) = edit.get() {
            let loaded = move || {
                catalog.saved.held.with(Option::is_some) && held.recent.held.with(Option::is_some)
            };
            let selected = Memo::new(move |before: Option<&Option<Saved>>| {
                let row = all.with(|all| {
                    all.iter()
                        .find(|row| row.path == path && row.host == host)
                        .cloned()
                });
                // Keep a submitted form until its reply: our own forget may reach
                // the subscription before the reply can navigate back to the list.
                if row.is_none() && catalog.changing.with(Option::is_some) {
                    return before.cloned().flatten();
                }
                row
            });
            return view! {
                <Show when=move || loaded() && selected.with(Option::is_some) fallback=move || loaded().then(|| view! {
                    <Notice title="Workspace not found" actions=vec![Action {
                        href: Some("workspaces".into()),
                        ..Action::new("All workspaces", Variant::Neutral)
                    }]/>
                })>
                    <WorkspaceForm edit=selected/>
                </Show>
            }.into_any();
        }
        view! { <WorkspaceList all/> }.into_any()
    };
    view! {
        <div class="workspaces">
            <header class="workspaces-header">
                <SidebarToggle/>
                <h1>{heading}</h1>
                <Show when=move || !adding.get() && edit.with(Option::is_none)>
                    <Button label="New workspace" size=Size::Toolbar icon=IconName::Plus href=Some("workspaces/new".into())/>
                </Show>
            </header>
            <div class="workspaces-body">
                {catalog_status(catalog)}
                {body}
            </div>
        </div>
    }
}

#[component]
fn WorkspaceList(all: Memo<Vec<Saved>>) -> impl IntoView {
    let catalog = expect_context::<Catalog>();
    let held = expect_context::<Held>();
    let empty = move || {
        all.with(Vec::is_empty)
            && catalog.saved.held.with(Option::is_some)
            && held.recent.held.with(Option::is_some)
    };
    view! {
        <ul class="workspaces-list">
            <For each=move || all.get() key=Clone::clone let:row>
                <WorkspaceRow row/>
            </For>
        </ul>
        <Show when=empty>
            <Notice title="No workspaces yet" lines=vec!["Save a directory on a machine to use it for your first session.".into()]/>
        </Show>
    }
}

#[component]
fn WorkspaceRow(row: Saved) -> impl IntoView {
    let host = row.host;
    let edit = editing(&row);
    let place = place(&row);
    let label = row.label();
    let title = move || match place.with(|place| place.as_ref().and_then(|place| place.back)) {
        Some(detail) => view! { <a href=detail.to_string()>{label.clone()}</a> }.into_any(),
        None => label.clone().into_any(),
    };
    let start = move || {
        let href = place.with(|place| place.as_ref().and_then(|place| place.create.clone()));
        match href {
            Some(href) => view! {
                <Button label=crate::listing::SESSIONS.create.label icon=IconName::Plus size=Size::Toolbar variant=Variant::Neutral href=Some(href.into())/>
            }.into_any(),
            None if matches!(host, HostId::Client(_)) => view! { <Tag text="Command line"/> }.into_any(),
            None => view! { <Tag text="Unavailable"/> }.into_any(),
        }
    };
    view! {
        <li class="workspaces-row">
            <div class="workspaces-location">
                <strong>{title}</strong>
                <span>{move || host_name(place, host)}</span>
                <code>{row.path}</code>
            </div>
            <div class="workspaces-actions">
                {start}
                <Button label="Edit" icon=IconName::Edit size=Size::Toolbar variant=Variant::Ghost href=Some(edit.into())/>
            </div>
        </li>
    }
}

#[component]
fn WorkspaceForm(#[prop(optional)] edit: Option<Memo<Option<Saved>>>) -> impl IntoView {
    let history = expect_context::<page::History>();
    let on_save = Callback::new(move |_| history.replace("workspaces"));
    let editor = edit.map_or(Editor::New(None), Editor::Edit);
    workspace_editor(editor, on_save, None)
}

#[component]
pub fn NewWorkspace(
    #[prop(optional_no_strip)] initial: Option<MachineId>,
    on_save: Callback<Saved>,
    #[prop(into)] on_cancel: Callback<()>,
) -> impl IntoView {
    workspace_editor(Editor::New(initial), on_save, Some(on_cancel))
}

enum Editor {
    New(Option<MachineId>),
    Edit(Memo<Option<Saved>>),
}

fn workspace_editor(
    editor: Editor,
    on_save: Callback<Saved>,
    inline_cancel: Option<Callback<()>>,
) -> impl IntoView {
    let catalog = expect_context::<Catalog>();
    let editing = matches!(editor, Editor::Edit(_));
    let path = RwSignal::new(String::new());
    // Follow edits from other viewers until this form has a draft of its own.
    let original = match &editor {
        Editor::New(_) => Signal::stored(String::new()),
        Editor::Edit(selected) => {
            let selected = *selected;
            Signal::derive(move || {
                selected.with(|row| {
                    row.as_ref()
                        .and_then(|row| row.title.clone())
                        .unwrap_or_default()
                })
            })
        }
    };
    let draft = RwSignal::new(None::<String>);
    let title = Signal::derive(move || draft.get().unwrap_or_else(|| original.get()));
    let edit_title = move |next| draft.set((original.get_untracked() != next).then_some(next));
    let failure = RwSignal::new(None::<String>);
    let pending = RwSignal::new(None::<Change>);
    let busy = Signal::derive(move || pending.with(Option::is_some));
    let ready = Signal::derive(move || catalog.editable());
    page::protect(move || {
        busy.get()
            || title.get() != original.get()
            || (!editing && path.with(|path| !path.is_empty()))
    });
    let done = Callback::new(move |result: Result<Saved, String>| {
        pending.set(None);
        match result {
            Ok(saved) => on_save.run(saved),
            Err(text) => failure.set(Some(text)),
        }
    });
    let (host, location, forget) = match editor {
        Editor::New(initial) => {
            let (host, location) = new_location(initial, path, busy);
            (host, location.into_any(), None)
        }
        Editor::Edit(selected) => {
            let workspace = selected.get_untracked().expect("the workspace shown");
            path.set(workspace.path.clone());
            let id = workspace.host;
            let place = place(&workspace);
            let location = view! {
                <div class="workspaces-location">
                    <strong>{move || host_name(place, id)}</strong>
                    <code>{path}</code>
                </div>
            };
            let forget = Callback::new(move |()| {
                pending.set(Some(Change::Forget));
                failure.set(None);
                catalog.change(Change::Forget, workspace.clone(), done);
            });
            // The only workspaces without a session to return to are explicitly saved.
            let empty = move || {
                place.with(|place| place.as_ref().is_some_and(|place| place.back.is_none()))
            };
            let label = Signal::derive(move || {
                match pending.get() {
                    Some(Change::Forget) => "Forgetting…",
                    _ => "Forget workspace",
                }
                .to_owned()
            });
            let remove = view! {
                <Show when=empty>
                    <div class="workspaces-forget">
                        <span>"Remove this workspace from your account. Files on the machine are not affected."</span>
                        <Button label=label variant=Variant::Danger size=Size::Toolbar disabled=Signal::derive(move || !ready.get()) on_press=forget/>
                    </div>
                </Show>
            };
            (Signal::stored(Some(id)), location.into_any(), Some(remove))
        }
    };
    let disabled = Signal::derive(move || {
        !ready.get() || host.get().is_none() || path.with(|path| path.trim().is_empty())
    });
    let save = move |()| {
        if disabled.get_untracked() {
            return;
        }
        let Some(host) = host.get_untracked() else {
            return;
        };
        let path = path.get_untracked();
        let title = title.get_untracked();
        let workspace = Saved {
            host,
            path: if editing {
                path
            } else {
                path.trim().to_owned()
            },
            title: (!title.trim().is_empty()).then(|| title.trim().to_owned()),
        };
        let change = if editing { Change::Edit } else { Change::Save };
        pending.set(Some(change));
        failure.set(None);
        catalog.change(change, workspace, done);
    };
    let placeholder = Signal::derive(move || {
        path.with(|path| {
            if path.trim().is_empty() {
                "Directory name".to_owned()
            } else {
                Saved::directory(path.trim()).to_owned()
            }
        })
    });
    let help = if editing {
        "Clear the title to use the directory name."
    } else {
        "Leave blank to use the directory name or keep a saved title."
    };
    let save_label = Signal::derive(move || {
        match pending.get() {
            Some(Change::Save | Change::Edit) => "Saving…",
            _ if editing => "Save changes",
            _ => "Save workspace",
        }
        .to_owned()
    });
    let fields = view! {
        {location}
        <Field label="Title (optional)" value=title placeholder=placeholder help=help disabled=busy on_change=edit_title/>
        {move || failure.get().map(|text| view! { <Notice title=text tone=NoticeTone::Bad/> })}
    };
    if let Some(cancel) = inline_cancel {
        // Inside the session form, Enter saves this workspace unless directory
        // completion already handled it. Leave buttons alone.
        let enter = move |event: leptos::ev::KeyboardEvent| {
            if event.key() == "Enter"
                && !event.is_composing()
                && !event.default_prevented()
                && event_target::<web_sys::Element>(&event)
                    .is_instance_of::<web_sys::HtmlInputElement>()
            {
                event.prevent_default();
                save(());
            }
        };
        Either::Left(view! {
            <div class="workspaces-form workspaces-inline" role="group" aria-label="New workspace" on:keydown=enter>
                {catalog_status(catalog)}
                {fields}
                <div class="workspaces-actions">
                    <Button label="Cancel" variant=Variant::Ghost disabled=busy on_press=cancel/>
                    <Button label=save_label variant=Variant::Secondary disabled=disabled on_press=save/>
                </div>
            </div>
        })
    } else {
        Either::Right(view! {
            <form class="workspaces-form" on:submit=move |event| {
                event.prevent_default();
                save(());
            }>
                {fields}
                <div class="workspaces-actions">
                    <Button label="Cancel" variant=Variant::Ghost href=Some("workspaces".into())/>
                    <Button label=save_label submit=true disabled=disabled/>
                </div>
                {forget}
            </form>
        })
    }
}

fn new_location(
    initial: Option<MachineId>,
    path: RwSignal<String>,
    busy: Signal<bool>,
) -> (Signal<Option<HostId>>, impl IntoView) {
    let held = expect_context::<Held>();
    let options = Memo::new(move |_| {
        held.hosts.held.with(|hosts| {
            hosts
                .iter()
                .flat_map(|hosts| &hosts.machines)
                .filter(|machine| machine.roots())
                .map(|machine| Opt::new(machine.id, &machine.name))
                .collect::<Vec<_>>()
        })
    });
    // Choose once: a machine going offline must not retarget a typed path.
    let picked = RwSignal::new(initial);
    Effect::new(move |_| {
        if picked.get_untracked().is_none() {
            picked.set(options.with(|options| options.first().map(|opt| opt.value)));
        }
    });
    let machine = Memo::new(move |_| {
        let id = picked.get()?;
        options
            .with(|options| options.iter().any(|opt| opt.value == id))
            .then_some(id)
    });
    let host = Signal::derive(move || machine.get().map(HostId::Machine));
    let product = Memo::new(move |_| {
        held.offered.with(|offered| {
            Starter::Session
                .products(offered)
                .next()
                .map(|offered| offered.profile.host.clone())
        })
    });
    let location = view! {
        <ChoiceField label="Machine" value=machine options placeholder="Choose an online machine"
            on_change=move |id| picked.set(Some(id)) disabled=busy/>
        <Show when=move || machine.get().is_none() && held.hosts.held.with(Option::is_some)>
            <Notice title="An online machine is needed to add a directory." actions=vec![Action {
                href: Some("settings/machines".into()),
                ..Action::new("Machines", Variant::Neutral)
            }]/>
        </Show>
        <WorkspacePath link=held.link machine=machine product=product path=path on_path=move |next| path.set(next) disabled=busy/>
    };
    (host, location)
}
