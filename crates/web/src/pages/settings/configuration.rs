//! The configuration's kinds of entries, each a list beside the pane of the entry picked,
//! drawn from the schema the server serves; and the defaults new sessions take.

use std::sync::Arc;

use leptos::prelude::*;
use skyhook_base::decode::Layer;
use skyhook_display::accounts::AccountName;
use skyhook_display::code::Language;
use skyhook_display::config::effective::{Access, LoginShown, Shown, Signed};
use skyhook_display::config::row::{Named, Row};
use skyhook_display::provider::model::ProviderName;
use skyhook_display::{Account, Attempt};

use super::super::shell::Held;
use crate::{
    accounts::Grant,
    api,
    components::{
        Button, CodeEditor, DeviceSignIn, Glyph, Level, ListItem, Markdown, Notice, NoticeTone,
        OnEdit, PageHeader, SettingField, SettingRows, SettingsListPane, SettingsPaneHeader, Size,
        Span, StateGlyph, Variant,
    },
    editor::{Configured, Editor, ValueEditor},
    entries::{self, Change, Changing, DefaultKey, Grantee, Key, Kind, Owner, Section, Shows, Tab},
    page::Tasks,
    settings::{self, Choice, Control, Edit, Setting, State},
};

pub(super) fn editor(section: Section) -> Editor {
    Editor::new(expect_context::<Configured>(), None, Kind::of(section))
}

#[component]
pub fn Providers() -> impl IntoView {
    let editor = editor(Section::Providers);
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
    view! { <SettingsListPane<()> editor beneath=Some(beneath)/> }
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
        ..Kind::of(Section::Mcp)
    };
    let editor = Editor::new(configured, None, kind);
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
            let items = entries::items(&Kind::of(Section::Mcp), &shared, held).into_iter();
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
        let notes = RwSignal::new(Vec::new());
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
            let change = held.with_untracked(|held| {
                let Some(was) = held else { return Ok(None) };
                match (path.first().map(String::as_str), edit) {
                    (Some(WHO), Edit::Put(serde_json::Value::String(who))) => {
                        Ok(Some(if who == EVERY {
                            Change::Grant(Grantee::Every)
                        } else {
                            Change::Withdraw(Grantee::Every)
                        }))
                    }
                    (Some(ACCOUNTS), edit) => {
                        let grants = was.accounts.iter().map(AccountName::as_str);
                        Grant::change(grants, edit).map(|grant| {
                            grant.map(|grant| match grant {
                                Grant::Add(account) => Change::Grant(Grantee::Account(account)),
                                Grant::Withdraw(account) => {
                                    Change::Withdraw(Grantee::Account(account))
                                }
                            })
                        })
                    }
                    _ => Ok(None),
                }
            });
            match change {
                Ok(Some(change)) => {
                    // A grant moves no revision of its server, so it names none.
                    let changing = Changing {
                        row: row.clone(),
                        change,
                        expected: None,
                    };
                    notes.set(Vec::new());
                    tasks.spawn(async move {
                        if let Err(failure) =
                            api::change(&Named::Config, Layer::System, &[changing]).await
                        {
                            notes.try_set(vec![(path, failure.said())]);
                        }
                    });
                }
                Err(error) => notes.set(vec![(path, error.to_string())]),
                Ok(None) => {}
            }
            Ok(())
        });
        view! { <SettingRows key="Access" rows=rows notes=notes on_edit=on_edit/> }.into_any()
    });
    view! { <SettingsListPane<()> editor beneath=Some(beneath)/> }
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

/// The modes: the instruction text for every mode of each owner the tab shows first, the
/// system's, the account's own, then to an admin each other account's that has one; then
/// the modes, the built-in one marked.
#[component]
pub fn Modes() -> impl IntoView {
    let configured = expect_context::<Configured>();
    let editor = editor(Section::Modes);
    let all = RwSignal::new(None::<Owner>);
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
        owners
            .map(|owner| ListItem {
                owner: Some(owner.words()),
                ..ListItem::new(owner, "All modes")
            })
            .collect::<Vec<_>>()
    });
    let pane = move || {
        all.get_untracked()
            .map(|owner| view! { <Instructions owner/> })
    };
    view! { <SettingsListPane editor before=rows extra=all pane/> }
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
    let draft = RwSignal::new(None::<Arc<String>>);
    let refused = RwSignal::new(None::<String>);
    let tasks = Tasks::here();
    let text = Signal::derive(move || draft.get().unwrap_or_else(|| Arc::new(held.get())));
    let dirty = Signal::derive(move || {
        draft.with(|draft| {
            draft
                .as_ref()
                .is_some_and(|draft| held.with(|read| draft.as_ref() != read))
        })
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
    let typed = move |next: Arc<String>| draft.set(Some(next));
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

/// Only admins edit server-wide defaults. A direct link takes everyone else to their own.
#[component]
pub fn Defaults() -> impl IntoView {
    let admin = expect_context::<Configured>().admin;
    let account = || crate::page::redirect("settings/account");
    view! {
        <Show when=move || admin.get() fallback=account>
            <DefaultsForm layer=Layer::System/>
        </Show>
    }
}

/// What new sessions start with, saved together over the layer's own revisions.
#[component]
pub(super) fn DefaultsForm(layer: Layer) -> impl IntoView {
    let configured = expect_context::<Configured>();
    let editor = ValueEditor::new(
        Named::Config,
        layer,
        configured.entries,
        DefaultKey::holds,
        move |draft| {
            configured
                .document(layer, |record| {
                    configured
                        .entries
                        .with(|held| Some(draft.defaults(record, held)))
                })
                .unwrap_or_default()
        },
    );
    let notes = Memo::new(move |_| editor.notes());
    let dirty = editor.dirty();
    let fields = DefaultKey::ALL.map(|key| {
        let id = match key {
            DefaultKey::Model => "defaults-model",
            DefaultKey::Delegation => "defaults-delegation",
            DefaultKey::Approvals => "defaults-approvals",
            DefaultKey::Depth => "defaults-depth",
        };
        let current = Memo::new(move |_| {
            editor.rows.with(|rows| rows.iter().find(|row| row.path == [key.key()]).cloned())
        });
        let on_edit: OnEdit = Callback::new(move |(_, edit)| {
            editor.draft.update(|draft| draft.edit_default(key, edit));
            Ok(())
        });
        view! { <SettingField id=id.to_owned() current notes=notes segmented=key == DefaultKey::Approvals on_edit/> }
    });
    let heading = match layer {
        Layer::User => view! { <h3 id="defaults-title" class="settings-account-heading">"Defaults"</h3> }.into_any(),
        Layer::System => view! { <PageHeader level=Level::Section id="defaults-title" title="Server-wide defaults"/> }.into_any(),
    };
    view! {
        <section aria-labelledby="defaults-title" class="settings-defaults" class:settings-account-part=layer == Layer::User>
            <div class="settings-defaults-head">
                {heading}
                {move || dirty.get().then(|| view! {
                    <span class="settings-defaults-save">
                        <Button label="Revert" variant=Variant::Neutral size=Size::Toolbar on_press=move |()| editor.revert()/>
                        <Button label="Save" variant=Variant::Primary size=Size::Toolbar disabled=editor.blocked() on_press=move |()| editor.save()/>
                    </span>
                })}
            </div>
            {editor.stale()}
            {move || editor.refused().or_else(|| configured.said()).map(|said| view! { <Notice tone=NoticeTone::Bad spans=vec![Span::new(said)]/> })}
            <div class="settings-defaults-form">{fields.into_iter().collect_view()}</div>
        </section>
    }
}
