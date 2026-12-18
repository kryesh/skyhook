//! The configuration's kinds of entries, each a list beside the pane of the entry picked,
//! drawn from the schema the server serves; and the defaults new sessions take.

use leptos::prelude::*;
use skyhook_base::decode::Layer;
use skyhook_display::code::Language;
use skyhook_display::config::effective::{Access, LoginShown, Shown, Signed};
use skyhook_display::config::row::{Named, Row};
use skyhook_display::provider::model::ProviderName;
use skyhook_display::{Account, Attempt};

use serde_json::Value;

use super::super::shell::Held;
use crate::{
    api,
    components::{
        Button, CodeEditor, Control as FieldControl, DeviceSignIn, Field, Glyph, Level, ListBeside,
        ListItem, Markdown, Notice, NoticeTone, OnEdit, Opt, PageHeader, Plus, SettingRows,
        SettingsList, SettingsListPane, SettingsPane, SettingsPaneHeader, Size, Span, StateGlyph,
        Variant,
    },
    editor::{Configured, Editor, Readiness, ValueEditor},
    entries::{self, Change, Changing, Grantee, Key, Kind, Owner, Shows, Tab},
    page::Tasks,
    settings::{self, Choice, Control, Edit, Setting, State},
};

/// An editor of the top level's entries of `section`, each called a `noun`, as the tab the
/// settings share shows them.
pub(super) fn editor(section: &str, noun: &'static str, readiness: Readiness) -> Editor {
    let configured = expect_context::<Configured>();
    Editor::new(configured, None, Kind::of(section), noun, readiness)
}

#[component]
pub fn Providers() -> impl IntoView {
    let editor = editor("providers", "provider", Readiness::Told);
    // An entry that signs in shows its login, and the sign-in under way, beneath the
    // settings that connect it.
    let beneath = ViewFn::from(move || {
        let Some(Key::Saved(owner, Row::Entry { name, .. })) = untrack(|| editor.picked()) else {
            return ().into_any();
        };
        let Some(layer) = owner.layer() else {
            return ().into_any();
        };
        match name.as_str().parse::<ProviderName>() {
            Ok(provider) => view! { <SignIn layer provider/> }.into_any(),
            Err(_) => ().into_any(),
        }
    });
    view! { <SettingsListPane editor beneath=Some(beneath)/> }
}

/// The login of `layer`'s provider entry `provider`, where it signs in: whether it is
/// signed in, signed in or out where the account writes the layer, and a sign-in under way,
/// with where to enter its code.
#[component]
fn SignIn(layer: Layer, provider: ProviderName) -> impl IntoView {
    let configured = expect_context::<Configured>();
    let held = expect_context::<Held>();
    let writes = Owner::in_layer(layer).writes(configured.admin.get_untracked());
    let login = Memo::new({
        let provider = provider.clone();
        move |_| {
            let logins = configured.logins();
            let login = logins
                .into_iter()
                .find(|login| login.layer == layer && login.provider == provider);
            login.map(|login| login.login)
        }
    });
    let refused = RwSignal::new(None::<String>);
    let tasks = Tasks::here();
    let ask = {
        let provider = provider.clone();
        move |make: fn(ProviderName, Layer) -> Account| {
            let Some(sessions) = held.link.0.get_untracked() else {
                return;
            };
            let asked = make(provider.clone(), layer);
            refused.set(None);
            tasks.spawn(async move {
                if let Err(refusal) = sessions.call(asked).await {
                    refused.try_set(Some(refusal.to_string()));
                }
            });
        }
    };
    let name = provider.to_string();
    move || {
        let ask = ask.clone();
        let login = login.get()?;
        let (signed, attempt) = match login {
            LoginShown::Kept { signed, attempt } => (signed == Signed::In, attempt),
            LoginShown::Shared { usable } => (usable, None),
        };
        if let (true, Some(Attempt::Pending(code))) = (writes, &attempt) {
            let cancel = ask.clone();
            return Some(view! {
                <DeviceSignIn
                    name=name.clone()
                    url=code.url.clone()
                    code=code.code.clone()
                    on_cancel=move |()| cancel(|provider, layer| Account::Cancel { provider, layer })
                />
            }.into_any());
        }
        let failed = match &attempt {
            Some(Attempt::Failed(reason)) => Some(reason.clone()),
            _ => None,
        };
        let said = refused.get().or(failed);
        let (glyph, words) = match signed {
            true => (Glyph::Done, "Signed in"),
            false => (Glyph::Needs, "Not signed in"),
        };
        let act = writes.then(|| {
            let (label, make): (&str, fn(ProviderName, Layer) -> Account) = match signed {
                true => ("Sign out", |provider, layer| Account::LogOut { provider, layer }),
                false => ("Sign in", |provider, layer| Account::LogIn { provider, layer }),
            };
            let ask = ask.clone();
            view! { <Button label=label variant=Variant::Secondary size=Size::Row on_press=move |()| ask(make)/> }
        });
        Some(
            view! {
                // A row of the settings that connect the entry, as one of theirs is drawn.
                <div role="group" class="setting-rows">
                    <div data-setting="signin" class="setting-rows-row setting-rows-wide">
                        <span class="setting-rows-label"><span class="setting-rows-words">"Sign-in"</span></span>
                        <div class="setting-rows-control settings-sign-in">
                            <StateGlyph glyph=glyph text=words size=11/>
                            {act}
                            {said.map(|said| view! { <StateGlyph glyph=Glyph::Failed text=said size=11/> })}
                        </div>
                    </div>
                </div>
            }
            .into_any(),
        )
    }
}

/// The value by which an account switches each MCP server on or off for its new sessions.
pub const MCP_DEFAULTS: &str = "mcp_defaults";

/// The central MCP servers: to everyone, an admin's, each with whom it is granted to; to
/// the account, those it is granted and its own, each switched on or off for its sessions.
#[component]
pub fn McpServers() -> impl IntoView {
    let configured = expect_context::<Configured>();
    let kind = Kind {
        switched_by: MCP_DEFAULTS.parse().ok(),
        ..Kind::of("mcp")
    };
    let editor = Editor::new(configured, None, kind, "server", Readiness::Attention);
    let tasks = Tasks::here();
    // Whom each central server of the system's is granted to, as an admin reads it.
    let access = Memo::new(move |_| {
        if !configured.admin.get() {
            return Vec::new();
        }
        let shared = Shows {
            only: Some(Owner::Shared),
            tab: Tab::All,
        };
        configured.entries.with(|held| {
            let items = entries::items(&Kind::of("mcp"), &shared, held).into_iter();
            let granted = items.filter_map(|item| match &item.entry.shown {
                Shown::Written(written) => Some((item.entry.row.clone(), written.granted.clone()?)),
                _ => None,
            });
            granted.collect::<Vec<_>>()
        })
    });
    Effect::new(move |_| {
        let details = access.with(|access| {
            access
                .iter()
                .map(|(row, access)| (Key::Saved(Owner::Shared, row.clone()), granted(access)))
                .collect()
        });
        editor.detail(details);
    });
    let beneath = ViewFn::from(move || {
        let Some(Key::Saved(Owner::Shared, row)) = untrack(|| editor.picked()) else {
            return ().into_any();
        };
        if !access.with_untracked(|access| access.iter().any(|(held, _)| *held == row)) {
            return ().into_any();
        }
        let refused = RwSignal::new(None::<String>);
        let held = Memo::new({
            let row = row.clone();
            move |_| {
                access.with(|access| {
                    access
                        .iter()
                        .find(|(held, _)| *held == row)
                        .map(|(_, access)| access.clone())
                })
            }
        });
        let rows = Signal::derive(move || {
            held.get()
                .map(|access| access_rows(&access))
                .unwrap_or_default()
        });
        let on_edit: OnEdit = Callback::new(move |(path, edit): (settings::Path, Edit)| {
            let Some(was) = held.get_untracked() else {
                return Ok(());
            };
            let row = row.clone();
            let change = match (path.first().map(String::as_str), edit) {
                (Some(WHO), Edit::Put(serde_json::Value::String(who))) => {
                    Some((None, who == EVERY))
                }
                (Some(ACCOUNTS), Edit::Put(serde_json::Value::Array(items))) => {
                    let named: Vec<String> = items
                        .iter()
                        .filter_map(|item| item.as_str().map(str::to_owned))
                        .collect();
                    let was = Vec::from_iter(was.accounts.iter().map(|name| name.to_string()));
                    let added = named.iter().find(|name| !was.contains(name)).cloned();
                    let gone = was.iter().find(|name| !named.contains(name)).cloned();
                    added
                        .map(|added| (Some(added), true))
                        .or(gone.map(|gone| (Some(gone), false)))
                }
                _ => None,
            };
            if let Some((account, granted)) = change {
                let grantee = account.map_or(Grantee::Every, Grantee::Account);
                let change = match granted {
                    true => Change::Grant(grantee),
                    false => Change::Withdraw(grantee),
                };
                // A grant moves no revision of its server, so it names none.
                let changing = Changing {
                    row: row.clone(),
                    change,
                    expected: None,
                };
                refused.set(None);
                tasks.spawn(async move {
                    if let Err(failure) =
                        api::change(&Named::Config, Layer::System, &[changing]).await
                    {
                        refused.try_set(Some(failure.said()));
                    }
                });
            }
            Ok(())
        });
        let notes = Signal::derive(move || {
            refused
                .get()
                .map(|said| vec![(vec![WHO.to_owned()], said)])
                .unwrap_or_default()
        });
        view! { <SettingRows key="Access" rows=rows notes=notes on_edit=on_edit/> }.into_any()
    });
    view! { <SettingsListPane editor beneath=Some(beneath)/> }
}

/// The settings of whom a central server is granted to.
const WHO: &str = "who";
const ACCOUNTS: &str = "accounts";
const EVERY: &str = "every";
const NAMED: &str = "named";

/// Whom a central server is granted to, in a word.
fn granted(access: &Access) -> String {
    match (access.every, access.accounts.len()) {
        (true, _) => "Every account".to_owned(),
        (false, 0) => "No accounts".to_owned(),
        (false, 1) => "1 account".to_owned(),
        (false, count) => format!("{count} accounts"),
    }
}

/// The rows of whom a central server is granted to: every account or those named, and,
/// named, which.
fn access_rows(access: &Access) -> Vec<Setting> {
    let row = |key: &str, label: &str, control: Control| Setting {
        path: vec![key.to_owned()],
        label: label.to_owned(),
        state: State::Set,
        nullable: false,
        required: true,
        control,
    };
    let choice = |name: &str, label: &str| Choice {
        name: name.to_owned(),
        label: label.to_owned(),
        short: None,
        group: None,
    };
    let who = match access.every {
        true => EVERY,
        false => NAMED,
    };
    let mut rows = vec![row(
        WHO,
        "Access",
        Control::Select {
            value: Some(who.to_owned()),
            options: vec![
                choice(EVERY, "Every account"),
                choice(NAMED, "Named accounts"),
            ],
            left: String::new(),
        },
    )];
    if !access.every {
        let items = access.accounts.iter().map(|name| settings::Item {
            kind: None,
            text: name.to_string(),
        });
        rows.push(row(
            ACCOUNTS,
            "Accounts",
            Control::List {
                items: items.collect(),
                kinds: Vec::new(),
                placeholder: Some("Add an account".to_owned()),
                mono: false,
            },
        ));
    }
    rows
}

/// What the modes' list picks: an owner's instruction text every mode gives, or a mode.
#[derive(Clone, Debug, PartialEq, Eq)]
enum ModeKey {
    All(Owner),
    Mode(Key),
}

/// The modes: the instruction text for every mode of each owner the tab shows first, the
/// system's, the account's own, then to an admin each other account's that has one; then
/// the modes, the built-in one marked.
#[component]
pub fn Modes() -> impl IntoView {
    let configured = expect_context::<Configured>();
    let editor = editor("modes", "mode", Readiness::Attention);
    let all = RwSignal::new(None::<Owner>);
    Effect::new(move |_| {
        configured.tab.track();
        all.set(None);
    });
    let picked = Memo::new(move |_| match all.get() {
        Some(owner) => Some(ModeKey::All(owner)),
        None => editor.picked().map(ModeKey::Mode),
    });
    let rows = Signal::derive(move || {
        let shows = Shows {
            only: None,
            tab: configured.tab.get(),
        };
        let mut owners = vec![Owner::Shared, Owner::You];
        configured.followed.held.with(|held| {
            let instructions = held.iter().flat_map(|held| &held.instructions);
            for instruction in instructions {
                let owner = Owner::of_layer(instruction.layer, instruction.account.as_ref());
                if !owners.contains(&owner) {
                    owners.push(owner);
                }
            }
        });
        let owners = owners.into_iter().filter(|owner| shows.holds(owner));
        let firsts = owners.map(|owner| ListItem {
            owner: Some(owner.words()),
            ..ListItem::new(ModeKey::All(owner), "All modes")
        });
        let modes = editor
            .rows()
            .into_iter()
            .map(|row| row.keyed(ModeKey::Mode));
        firsts.chain(modes).collect::<Vec<_>>()
    });
    let plus = Signal::derive(move || {
        editor.plus().map(|label| Plus {
            label,
            on_add: Callback::new(move |()| {
                all.set(None);
                editor.add();
            }),
        })
    });
    let pick = move |key: ModeKey| match key {
        ModeKey::All(owner) => all.set(Some(owner)),
        ModeKey::Mode(key) => {
            all.set(None);
            editor.pick(key);
        }
    };
    let begun = Memo::new(move |_| editor.begun());
    let list = move || {
        view! { <SettingsList placeholder=editor.placeholder() rows=rows plus=plus selected=picked on_pick=pick/> }
    };
    view! {
        <ListBeside list=list>
            {move || {
                begun.get();
                match picked.get() {
                    Some(ModeKey::All(owner)) => view! { <Instructions owner/> }.into_any(),
                    Some(ModeKey::Mode(_)) => view! { <SettingsPane editor/> }.into_any(),
                    None => ().into_any(),
                }
            }}
        </ListBeside>
    }
}

/// An owner's instruction text, which every agent of every mode is given: written where the
/// account writes it, read elsewhere.
#[component]
fn Instructions(owner: Owner) -> impl IntoView {
    let configured = expect_context::<Configured>();
    let writes = owner.writes(configured.admin.get_untracked());
    // The layer it is written in, where the account writes it.
    let layer = owner.layer().filter(|_| writes);
    let held = Memo::new({
        let owner = owner.clone();
        move |_| {
            configured.followed.held.with(|held| {
                let instructions = held.iter().flat_map(|held| &held.instructions);
                let mut instructions = instructions.filter(|instruction| {
                    Owner::of_layer(instruction.layer, instruction.account.as_ref()) == owner
                });
                instructions
                    .next()
                    .map(|instruction| instruction.body.clone())
                    .unwrap_or_default()
            })
        }
    });
    // What is typed, none while it is as read.
    let draft = RwSignal::new(None::<String>);
    let refused = RwSignal::new(None::<String>);
    let tasks = Tasks::here();
    let text = Signal::derive(move || draft.get().unwrap_or_else(|| held.get()));
    let dirty = Signal::derive(move || {
        draft.with(|draft| draft.as_ref().is_some_and(|draft| *draft != held.get()))
    });
    crate::page::protect(move || dirty.get());
    let save = move |()| {
        let (Some(sent), Some(layer)) = (draft.get_untracked(), layer) else {
            return;
        };
        refused.set(None);
        tasks.spawn(async move {
            match api::set_instructions(layer, &sent).await {
                // What was typed while it was saved stays, unsaved.
                Ok(()) => drop(draft.try_update(|draft| {
                    if draft.as_ref() == Some(&sent) {
                        *draft = None;
                    }
                })),
                Err(failure) => drop(refused.try_set(Some(failure.said()))),
            }
        });
    };
    let status = Signal::derive(move || refused.get().map(|said| (Glyph::Failed, said)));
    let whose = match &owner {
        Owner::Shared => "shared".to_owned(),
        Owner::You => "yours".to_owned(),
        Owner::Account(account) => account.to_string(),
    };
    let path = format!("{whose} / Instructions");
    let markdown = Some(Language::Named("markdown".to_owned()));
    let typed = move |next: String| draft.set(Some(next));
    let editing = move || match writes {
        true => view! {
            <CodeEditor
                path=Some(path.clone())
                language=markdown.clone()
                text=text
                on_change=typed
            />
        }
        .into_any(),
        false => view! { <Markdown text=held/> }.into_any(),
    };
    view! {
        <section data-pane="all-modes" class="settings-instructions">
            <SettingsPaneHeader
                title="All modes"
                mono=false
                status=status
                tag=(owner != Owner::You).then(|| owner.words())
                dirty=dirty
                deletable=false
                on_save=save
                on_revert=move |()| draft.set(None)
            />
            <div class="settings-instructions-text">{editing}</div>
        </section>
    }
}

/// The values the defaults set, in the order the form shows them.
const DEFAULTS: [&str; 4] = [
    "default_model",
    "default_delegation",
    "default_approvals",
    "max_child_depth",
];

/// What new sessions start with, as the layer the screen writes sets it: a model, a
/// delegation, whether approvals are asked for, and how deep agents may delegate; saved
/// in one turn, over what the form read of each.
#[component]
pub fn Defaults() -> impl IntoView {
    let configured = expect_context::<Configured>();
    let layer = configured.values;
    let editor = ValueEditor::new(
        Named::Config,
        layer.into(),
        configured.entries,
        |row| matches!(row, Row::Value { machine: None, key } if DEFAULTS.contains(&key.as_str())),
    );
    let row = |key: &str| entries::top(&key.parse().expect("a default's key is a name"));
    let set = move |key: &str, next| editor.draft.update(|draft| draft.set(row(key), next));
    let dirty = editor.dirty();
    let text = move |key: &'static str| {
        Signal::derive(move || {
            editor.draft.with(|draft| match draft.value(&row(key)) {
                Some(Value::String(text)) => text.clone(),
                Some(Value::Number(number)) => number.to_string(),
                _ => String::new(),
            })
        })
    };
    // The models and delegations the account's sessions run with, as a choice names them.
    let choices = |names: Vec<String>| {
        let none = std::iter::once(Opt::new("", "None"));
        none.chain(names.into_iter().map(|name| Opt::new(name.clone(), name)))
            .collect::<Vec<_>>()
    };
    let models = Signal::derive(move || {
        configured
            .entries
            .with(|held| choices(entries::offered(held, None).models))
    });
    let delegations = Signal::derive(move || {
        configured.entries.with(|held| {
            let items = entries::run_with(&Kind::of("delegations"), held).into_iter();
            // A row of the account's own and the system's it takes the place of are one name.
            let mut seen = std::collections::BTreeSet::new();
            let names = items
                .map(|item| item.name)
                .filter(|name| seen.insert(name.clone()));
            choices(names.collect())
        })
    });
    let chosen = |next: String| (!next.is_empty()).then(|| Value::String(next));
    let pick = move |key: &'static str| Callback::new(move |next: String| set(key, chosen(next)));
    let depth = Callback::new(move |next: String| {
        let next = next.trim();
        set(
            "max_child_depth",
            (!next.is_empty()).then(|| {
                next.parse::<u64>()
                    .map_or_else(|_| Value::String(next.to_owned()), Value::from)
            }),
        )
    });
    // What a value left out takes, as the layer's schema says.
    let left = move |key: &'static str| {
        Signal::derive(move || match configured.left_out(key, layer.get()) {
            Some(Value::String(text)) => text,
            Some(Value::Number(number)) => number.to_string(),
            _ => String::new(),
        })
    };
    // Whether approvals are asked for, or left to what the layer beneath gives: the shared
    // configuration's to an account's own, else the schema's default.
    let approvals = Signal::derive(move || {
        let chosen = [Opt::new("ask", "Ask"), Opt::new("allow", "Allow")];
        let left = match layer.get() {
            Layer::User => "Shared".to_owned(),
            Layer::System => {
                let default = left("default_approvals").get();
                let default = chosen.iter().find(|option| option.value == default);
                default.map_or_else(
                    || "Default".to_owned(),
                    |option| format!("Default · {}", option.label),
                )
            }
        };
        std::iter::once(Opt::new("", left))
            .chain(chosen)
            .collect::<Vec<_>>()
    });
    view! {
        <section aria-labelledby="defaults-title" class="settings-defaults">
            <div class="settings-defaults-head">
                <PageHeader level=Level::Section id="defaults-title" title="Defaults"/>
                {move || dirty.get().then(|| view! {
                    <span class="settings-defaults-save">
                        <Button label="Revert" variant=Variant::Neutral size=Size::Toolbar on_press=move |()| editor.revert()/>
                        <Button label="Save" variant=Variant::Primary size=Size::Toolbar on_press=move |()| editor.save()/>
                    </span>
                })}
            </div>
            {editor.stale()}
            {move || editor.refused().map(|said| view! { <Notice tone=NoticeTone::Bad spans=vec![Span::new(said)]/> })}
            <div class="settings-defaults-form">
                <Field id="defaults-model" label="Model" control=FieldControl::Select options=models value=text("default_model") on_change=pick("default_model")/>
                <Field id="defaults-delegation" label="Delegation" control=FieldControl::Select options=delegations value=text("default_delegation") on_change=pick("default_delegation")/>
                <Field id="defaults-approvals" label="Approvals" control=FieldControl::Segmented options=approvals value=text("default_approvals") on_change=pick("default_approvals")/>
                <Field id="defaults-depth" label="Delegation depth" value=text("max_child_depth") placeholder=left("max_child_depth") numeric=true on_change=depth/>
            </div>
        </section>
    }
}
