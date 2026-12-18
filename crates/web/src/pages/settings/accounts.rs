//! Every account, as an admin manages them: each one's role, how it signs in and whether it
//! has a password, set here, and its deletion, confirmed with what it takes with it; and a
//! new account. A row is an account's, found by its name; what it shows is read as the
//! account now stands, and what is typed or focused in it stays while the account changes.

use std::{collections::HashMap, sync::Arc};

use leptos::prelude::*;
use skyhook_base::enums::NamedEnum as _;
use skyhook_display::accounts::{Access, AccountRecord, Role};
use skyhook_display::words::Precision;

use crate::{
    accounts::{self, Offers, Password},
    api,
    components::{
        Action, AskCard, Button, Cell, Column, Confirm, Content, Control, DataTable, Field,
        FieldNote, Glyph, IconName, Level, Opt, PageHeader, Row, Select, Size, Sorted, Span,
        TagTone, Tone, Variant, Width, slug,
    },
    live::{AllHosts, Followed},
    page,
    table::{Direction, SortKey},
};

/// What an admin has open on an account's row.
#[derive(Clone, PartialEq, Eq)]
enum Open {
    Delete(String),
    Password(String),
}

/// What every row reads as it is drawn: the accounts as they stand, whom the page is signed
/// in as, what the server offers, and what is open.
#[derive(Clone, Copy)]
struct Table {
    records: Memo<Vec<AccountRecord>>,
    own: StoredValue<String>,
    passwords: bool,
    roles_follow_oidc: bool,
    open: RwSignal<Option<Open>>,
    hosts: Followed<AllHosts>,
    tasks: page::Tasks,
}

impl Table {
    /// The account `name` as it now stands, read where it is drawn.
    fn record(self, name: &str) -> Option<AccountRecord> {
        self.records.with(|records| {
            (records.binary_search_by(|record| record.name.as_str().cmp(name)))
                .ok()
                .map(|at| records[at].clone())
        })
    }

    fn offers(self, name: &str) -> Option<Offers> {
        let record = self.record(name)?;
        let offers = self.own.with_value(|own| {
            self.records
                .with(|records| Offers::of(records, &record, own, self.passwords))
        });
        Some(offers)
    }
}

/// The views of an account's row that hold a pointer, a focus or what is typed: made once
/// for the name, each reading the account as it now stands.
#[derive(Clone)]
struct Views {
    role: Arc<ViewFn>,
    actions: Arc<ViewFn>,
}

fn role_options() -> Vec<Opt> {
    [Role::Admin, Role::User]
        .map(|role| Opt::new(role.as_str(), words(role)))
        .to_vec()
}

fn words(role: Role) -> &'static str {
    match role {
        Role::Admin => "Admin",
        Role::User => "User",
    }
}

impl Views {
    fn of(name: &str, table: Table) -> Self {
        Self {
            role: Arc::new(role_view(name.to_owned(), table)),
            actions: Arc::new(actions_view(name.to_owned(), table)),
        }
    }
}

/// The account's role, changed in place; a role the server refuses goes back to the one it
/// holds, its words under it.
fn role_view(name: String, table: Table) -> ViewFn {
    ViewFn::from(move || {
        let name = name.clone();
        let held = Memo::new({
            let name = name.clone();
            move |_| {
                let record = table.record(&name)?;
                let offers = table.offers(&name)?;
                Some((record.role, offers.role, record.access))
            }
        });
        // The role asked for, until the account is told again.
        let asked = RwSignal::new(None::<Role>);
        Effect::new(move |_| {
            held.track();
            asked.set(None);
        });
        let refused = RwSignal::new(None::<String>);
        let value = Signal::derive(move || {
            let role = asked
                .get()
                .or_else(|| held.with(|held| held.map(|(role, ..)| role)));
            role.map(|role| role.as_str().to_owned())
                .unwrap_or_default()
        });
        let disabled =
            Signal::derive(move || !held.with(|held| held.is_some_and(|(_, offered, _)| offered)));
        let change = {
            let name = name.clone();
            move |picked: String| {
                let Some(role) = Role::parse(&picked) else {
                    return;
                };
                asked.set(Some(role));
                refused.set(None);
                let name = name.clone();
                table.tasks.spawn(async move {
                    if let Err(failure) = api::set_role(&name, role).await {
                        asked.try_set(None);
                        refused.try_set(Some(failure.said()));
                    }
                });
            }
        };
        let follows = move || {
            let oidc = held.with(|held| held.is_some_and(|(.., access)| access == Access::Oidc));
            (oidc && table.roles_follow_oidc).then(|| {
                view! {
                    <span class="all-accounts-role-note">"Set by OIDC"</span>
                }
            })
        };
        view! {
            <span class="all-accounts-role">
                <Select
                    id=format!("all-accounts-role-{}", slug(&name))
                    options=role_options()
                    value=value
                    size=Size::Row
                    disabled=disabled
                    on_change=change
                />
                {follows}
                {move || refused.get().map(|text| view! { <FieldNote text error=true/> })}
            </span>
        }
    })
}

/// The account's actions: its password set and its deletion, as the server serves them.
fn actions_view(name: String, table: Table) -> ViewFn {
    ViewFn::from(move || {
        let name = name.clone();
        let shown = Memo::new({
            let name = name.clone();
            move |_| {
                let password = table.record(&name).map(|record| Password::of(&record));
                Some((table.offers(&name)?, password?))
            }
        });
        move || {
            let (offers, password) = shown.get()?;
            let open = table.open;
            let mut actions = Vec::new();
            if offers.password {
                let opening = Open::Password(name.clone());
                let variant = match password {
                    Password::NotSet => Variant::Secondary,
                    _ => Variant::Neutral,
                };
                actions.push(Action {
                    on_press: Some(Callback::new(move |()| open.set(Some(opening.clone())))),
                    ..Action::new("Set password", variant)
                });
            }
            if offers.delete {
                let opening = Open::Delete(name.clone());
                actions.push(Action {
                    on_press: Some(Callback::new(move |()| open.set(Some(opening.clone())))),
                    ..Action::new("Delete", Variant::Danger)
                });
            }
            Some(view! {
                <span class="all-accounts-actions">
                    {actions.into_iter().map(|action| action.button(Size::Row)).collect_view()}
                </span>
            })
        }
    })
}

/// Deleting the account, once its name is typed, with what goes named as the account and
/// its hosts now stand; it leaves the table as the server says it is gone.
fn delete_view(name: String, table: Table) -> impl IntoView {
    let items = Signal::derive({
        let name = name.clone();
        move || {
            table.hosts.held.with(|hosts| {
                let empty = skyhook_display::Hosts::default();
                accounts::goes(&name, hosts.as_ref().unwrap_or(&empty))
            })
        }
    });
    let refused = RwSignal::new(None::<String>);
    let confirm = {
        let name = name.clone();
        move |()| {
            refused.set(None);
            let name = name.clone();
            table.tasks.spawn(async move {
                match api::delete_account(&name).await {
                    Ok(()) => {
                        table.open.try_set(None);
                    }
                    Err(failure) => {
                        refused.try_set(Some(failure.said()));
                    }
                }
            });
        }
    };
    view! {
        <Confirm
            id=format!("delete-{}", slug(&name))
            title=format!("Delete {name}?")
            text="This cannot be undone. Deleting it:"
            items=items
            type_name=name.clone()
            confirm="Delete"
            refused=refused
            on_confirm=confirm
            on_cancel=move |()| table.open.set(None)
        />
    }
}

/// A new password for the account, which ends its sign-ins and replaces its enrolment token.
fn password_view(name: String, table: Table) -> impl IntoView {
    let typed = RwSignal::new(String::new());
    page::protect(move || !typed.with(String::is_empty));
    let refused = RwSignal::new(None::<String>);
    let set = Callback::new({
        let name = name.clone();
        move |()| {
            refused.set(None);
            let (name, password) = (name.clone(), typed.get_untracked());
            table.tasks.spawn(async move {
                match api::set_password(&name, &password).await {
                    Ok(()) => {
                        table.open.try_set(None);
                    }
                    Err(failure) => {
                        refused.try_set(Some(failure.said()));
                    }
                }
            });
        }
    });
    let buttons = move || {
        view! {
            <Button label="Cancel" variant=Variant::Neutral size=Size::Toolbar on_press=move |()| table.open.set(None)/>
            <Button
                label="Set password"
                size=Size::Toolbar
                disabled=Signal::derive(move || typed.with(String::is_empty))
                on_press=set
            />
        }
    };
    let id = format!("all-accounts-password-{}", slug(&name));
    view! {
        <AskCard dialog=format!("{id}-label") on_cancel=move |()| table.open.set(None) buttons=buttons>
            <Field
                id=id
                label=format!("New password for {name}")
                control=Control::Secret
                value=typed
                size=Size::Toolbar
                help="Ends its sign-ins and replaces its enrolment token."
                error=refused
                on_change=move |next| typed.set(next)
            />
        </AskCard>
    }
}

/// A new local account being written: its name, role and password, if it is to have one.
#[derive(Clone, Copy)]
struct Draft {
    adding: RwSignal<bool>,
    name: RwSignal<String>,
    role: RwSignal<Role>,
    password: RwSignal<String>,
    refused: RwSignal<Option<String>>,
    tasks: page::Tasks,
}

impl Draft {
    fn new(tasks: page::Tasks) -> Self {
        let draft = Self {
            adding: RwSignal::new(false),
            name: RwSignal::new(String::new()),
            role: RwSignal::new(Role::User),
            password: RwSignal::new(String::new()),
            refused: RwSignal::new(None),
            tasks,
        };
        page::protect(move || {
            !draft.name.with(String::is_empty) || !draft.password.with(String::is_empty)
        });
        draft
    }

    fn close(self) {
        self.adding.set(false);
        self.name.set(String::new());
        self.role.set(Role::User);
        self.password.set(String::new());
        self.refused.set(None);
    }

    /// Create the account; it joins the table as the server tells of it.
    fn create(self) {
        let name = self.name.get_untracked().trim().to_owned();
        if name.is_empty() {
            return;
        }
        let (role, password) = (self.role.get_untracked(), self.password.get_untracked());
        self.refused.set(None);
        self.tasks.spawn(async move {
            let password = (!password.is_empty()).then_some(password.as_str());
            match api::create_account(&name, role, password).await {
                Ok(()) => self.close(),
                Err(failure) => {
                    self.refused.try_set(Some(failure.said()));
                }
            }
        });
    }

    /// The row it is written in, its controls drawn once for the page.
    fn row(self, passwords: bool) -> Row {
        let name = Cell::of(Content::view(move || {
            view! {
                <Field
                    id="all-accounts-new-name"
                    value=self.name
                    size=Size::Row
                    error=self.refused
                    on_change=move |next| self.name.set(next)
                />
            }
        }));
        let role = Cell::of(Content::view(move || {
            view! {
                <Select
                    id="all-accounts-new-role"
                    options=role_options()
                    value=Signal::derive(move || self.role.get().as_str().to_owned())
                    size=Size::Row
                    on_change=move |picked: String| {
                        if let Some(role) = Role::parse(&picked) {
                            self.role.set(role);
                        }
                    }
                />
            }
        }));
        let password = Cell::of(Content::view(move || {
            view! {
                <Field
                    id="all-accounts-new-password"
                    control=Control::Secret
                    value=self.password
                    asks="Optional"
                    size=Size::Row
                    on_change=move |next| self.password.set(next)
                />
            }
        }));
        let actions = Cell::of(Content::view(move || {
            view! {
                <span class="all-accounts-actions">
                    <Button label="Cancel" variant=Variant::Neutral size=Size::Row on_press=move |()| self.close()/>
                    <Button
                        label="Create"
                        size=Size::Row
                        disabled=Signal::derive(move || self.name.with(|name| name.trim().is_empty()))
                        on_press=move |()| self.create()
                    />
                </span>
            }
        }));
        let mut cells = vec![name, role];
        if passwords {
            cells.push(password);
        }
        cells.extend([Cell::text([]), actions]);
        Row::new("new-account", cells)
    }
}

/// The row of `record`, its views those made for its name.
fn row(record: &AccountRecord, table: Table, views: &Views) -> Row {
    let mut account = Cell::text([Span::new(record.name.clone()).strong()])
        .sorted(SortKey::Text(record.name.clone()));
    if table.own.with_value(|own| *own == record.name) {
        account = account.tag("You", TagTone::Neutral);
    }
    if record.access == Access::Oidc {
        account = account.tag("OIDC", TagTone::Neutral);
    }
    let rank = match record.role {
        Role::Admin => 0,
        Role::User => 1,
    };
    let role = Cell::of(Content::View(views.role.clone())).sorted(SortKey::Rank(rank));
    let mut cells = vec![account, role];
    if table.passwords {
        let password = Password::of(record);
        let (tone, glyph) = match password {
            Password::None => (Tone::Muted, None),
            Password::NotSet => (Tone::Warn, Some(Glyph::Needs)),
            Password::Set => (Tone::Second, None),
        };
        cells.push(
            Cell::of(Content::Text {
                spans: vec![Span::new(password.words()).tone(tone)],
                sub: None,
                glyph,
                badge: None,
                tags: Vec::new(),
            })
            .sorted(SortKey::Text(password.words().to_owned())),
        );
    }
    cells.push(
        Cell::text([
            Span::new(page::local_time(record.created, Precision::Minutes)).tone(Tone::Muted),
        ])
        .sorted(SortKey::Number(record.created as f64)),
    );
    cells.push(Cell::of(Content::View(views.actions.clone())));
    Row::new(record.name.clone(), cells)
}

#[component]
pub fn AllAccounts(
    records: Memo<Vec<AccountRecord>>,
    server: api::Server,
    own: String,
    hosts: Followed<AllHosts>,
) -> impl IntoView {
    let passwords = server.sign_in.password();
    let table = Table {
        records,
        own: StoredValue::new(own),
        passwords,
        roles_follow_oidc: server.held.is_some_and(|held| held.roles_follow_oidc),
        open: RwSignal::new(None),
        hosts,
        tasks: page::Tasks::here(),
    };
    // What is open closes as its account leaves, so it never reopens on a later one of its name.
    Effect::new(move |_| {
        records.with(|records| {
            let gone = table.open.with_untracked(|open| {
                let name = match open {
                    Some(Open::Delete(name) | Open::Password(name)) => name,
                    None => return false,
                };
                records
                    .binary_search_by(|record| record.name.cmp(name))
                    .is_err()
            });
            if gone {
                table.open.set(None);
            }
        })
    });
    let asked = Memo::new(move |_| table.open.get());
    let draft = Draft::new(table.tasks);
    let new_row = draft.row(passwords);
    // The views each account's row holds, made once for its name and let go with it.
    let views = StoredValue::new_local(HashMap::<String, Views>::new());
    let rows = Memo::new_with_compare(
        move |_| {
            let adding = draft.adding.get();
            records.with(|records| {
                let rows = views.try_update_value(|views| {
                    views.retain(|name, _| records.iter().any(|record| record.name == *name));
                    let mut rows: Vec<Row> = adding.then(|| new_row.clone()).into_iter().collect();
                    rows.extend(records.iter().map(|record| {
                        let views = views
                            .entry(record.name.clone())
                            .or_insert_with(|| Views::of(&record.name, table));
                        row(record, table, views)
                    }));
                    rows
                });
                rows.unwrap_or_default()
            })
        },
        |_, _| true,
    );
    let sort = RwSignal::new(Some(Sorted {
        column: "created".to_owned(),
        direction: Direction::Ascending,
    }));
    let mut columns = vec![
        Column::new("account", "Account", Width::Fr(2.0)).sorts(),
        Column::new("role", "Role", Width::Px(110)).sorts(),
    ];
    if passwords {
        columns.push(Column::new("password", "Password", Width::Fr(1.2)).sorts());
    }
    columns.push(Column {
        priority: 1,
        ..Column::new("created", "Created", Width::Px(80)).sorts()
    });
    columns.push(Column {
        right: true,
        ..Column::new("actions", "", Width::Px(if passwords { 190 } else { 80 }))
    });
    let add = passwords.then(|| Action {
        icon: Some(IconName::Plus),
        icon_only: true,
        size: Some(Size::Row),
        pressed: draft.adding.into(),
        on_press: Some(Callback::new(move |()| {
            match draft.adding.get_untracked() {
                true => draft.close(),
                false => draft.adding.set(true),
            }
        })),
        ..Action::new("Add account", Variant::Ghost)
    });
    view! {
        <section aria-labelledby="accounts-title" class="all-accounts">
            <PageHeader
                level=Level::Section
                id="accounts-title"
                title="All accounts"
                tag=("Admin".to_owned(), TagTone::Caution)
                actions=add.into_iter().collect()
            />
            <DataTable
                key="accounts"
                columns=columns
                rows=rows
                sort=sort
                on_sort=move |sorted| sort.set(Some(sorted))
            />
            {move || asked.get().map(|open| match open {
                Open::Delete(name) => delete_view(name, table).into_any(),
                Open::Password(name) => password_view(name, table).into_any(),
            })}
        </section>
    }
}
