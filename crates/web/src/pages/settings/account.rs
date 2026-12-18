//! The account section of the settings: the signed-in account, this browser's notification
//! switches and the account's sign-ins, and, to an admin, every account.

use chrono::{DateTime, Utc};
use leptos::prelude::*;
use skyhook_display::accounts::{AccountRecord, Role};
use skyhook_display::words::{self, Precision};

use super::accounts::AllAccounts;
use crate::{
    api::{self, SignIn},
    components::{
        Button, Connected, FieldNote, Level, ListRow, PageHeader, RowControl, SectionLabel, Size,
        TagTone, Variant, narrow,
    },
    listing::moment::Moment,
    live::{self, Accounts},
    notify::{Permission, Switches},
    page,
    pages::shell::{Held, Signed},
    theme::{Chosen, Theme},
};

#[component]
pub fn Account() -> impl IntoView {
    let held = expect_context::<Held>();
    let signed = expect_context::<Signed>();
    let followed = live::follow(held.link, || Some(Accounts));
    // The accounts the page's account may see, in the order of their names.
    let records = Memo::new(move |_| followed.held.get().unwrap_or_default());
    let own = signed.name.clone();
    let me = Memo::new(move |_| {
        records.with(|records| {
            (records.binary_search_by(|record| record.name.as_str().cmp(&own)))
                .ok()
                .map(|at| records[at].clone())
        })
    });
    // As its record says once it is read, which follows a change of its role.
    let admin = Memo::new(move |_| {
        me.with(|me| {
            me.as_ref()
                .map_or_else(|| signed.admin.get(), |me| me.role == Role::Admin)
        })
    });
    // Read as the section for admins is shown: what the server tells an admin it tells no
    // user, so an account made one while the page is open reads it then.
    let server = RwSignal::new(None::<api::Server>);
    let tasks = page::Tasks::here();
    Effect::new(move |_| match admin.get() {
        true => {
            tasks.spawn(async move {
                if let Ok(about) = api::server().await {
                    server.try_set(Some(about));
                }
            });
        }
        false => server.set(None),
    });
    let name = signed.name.clone();
    let all = move || {
        let server = server.get().filter(|_| admin.get())?;
        Some(view! { <AllAccounts records server own=name.clone() hosts=held.hosts/> })
    };
    view! {
        <div class="settings-account">
            <section aria-labelledby="your-account" class="settings-account-yours">
                <PageHeader level=Level::Section id="your-account" title="Your account"/>
                <div class="settings-account-parts">
                    <div class="settings-account-column">
                        <Profile name=signed.name.clone() me=me admin=admin/>
                        <Themes/>
                        <Notifications/>
                    </div>
                    <div class="settings-account-column">
                        <SignIns now=held.now/>
                    </div>
                </div>
            </section>
            {all}
        </div>
    }
}

/// The signed-in account: its name, what its provider calls its holder and its role, and
/// signing this browser out.
#[component]
fn Profile(name: String, me: Memo<Option<AccountRecord>>, admin: Memo<bool>) -> impl IntoView {
    let detail = move || {
        let role = if admin.get() { Role::Admin } else { Role::User };
        let nickname = me.with(|me| me.as_ref().and_then(|me| me.nickname.clone()));
        match nickname {
            Some(nickname) => format!("{nickname} · {}", role.as_str()),
            None => role.as_str().to_owned(),
        }
    };
    let refused = RwSignal::new(None::<String>);
    let tasks = page::Tasks::here();
    // The connection ends as the sign-in does, which shows the sign-in screen.
    let sign_out = move |()| {
        refused.set(None);
        tasks.spawn(async move {
            if let Err(failure) = api::sign_out().await {
                refused.try_set(Some(failure.said()));
            }
        });
    };
    // A phone's bar of tabs has no rail's foot to say it.
    let link = expect_context::<Held>().link;
    let narrow = narrow();
    view! {
        <div class="settings-account-part settings-profile">
            <div class="settings-profile-words">
                <span class="settings-profile-name">{name}</span>
                <span class="settings-profile-detail">{detail}</span>
                {move || narrow.get().then(|| view! { <span class="settings-profile-connected"><Connected link=link/></span> })}
            </div>
            <span class="settings-profile-out">
                <Button label="Sign out" variant=Variant::Neutral size=Size::Toolbar on_press=sign_out/>
            </span>
            {move || refused.get().map(|text| view! { <FieldNote text error=true/> })}
        </div>
    }
}

/// The theme the page is drawn in.
#[component]
fn Themes() -> impl IntoView {
    let chosen = expect_context::<Chosen>();
    let rows = Theme::ALL.map(|theme| {
        let control = RowControl::Choice {
            checked: Signal::derive(move || chosen.0.get() == theme),
            on_press: Callback::new(move |()| chosen.choose(theme)),
        };
        view! { <ListRow title=theme.words() control/> }
    });
    view! {
        <section aria-labelledby="account-theme" class="settings-account-part settings-themes">
            <SectionLabel text="Theme" id="account-theme"/>
            <div role="radiogroup" aria-labelledby="account-theme" class="settings-themes-rows">
                {rows.into_iter().collect_view()}
            </div>
        </section>
    }
}

/// This browser's notification switches, as the page holds them.
#[component]
fn Notifications() -> impl IntoView {
    let switches = expect_context::<Switches>();
    let on = Memo::new(move |_| switches.on());
    let blocked = Memo::new(move |_| switches.permission.get() == Permission::Blocked);
    let tasks = page::Tasks::here();
    let browser = RowControl::Switch {
        on: on.into(),
        disabled: blocked.into(),
        on_toggle: Callback::new(move |next| switches.want(next, tasks)),
    };
    let tag = Signal::derive(move || blocked.get().then(|| ("Blocked".to_owned(), TagTone::Warn)));
    let moments = Moment::ALL.map(|moment| {
        let control = RowControl::Switch {
            on: switches.switch(moment).into(),
            disabled: Signal::derive(move || !on.get()),
            on_toggle: Callback::new(move |next| switches.pick(moment, next)),
        };
        view! { <ListRow title=moment.words() control/> }
    });
    view! {
        <section aria-labelledby="notify-title" class="settings-account-part settings-notifications">
            <h3 id="notify-title" class="settings-account-heading">"Notifications"</h3>
            <ListRow title="In this browser" tag=tag ruled=false control=browser/>
            <div role="group" class="settings-notifications-moments">
                {moments.into_iter().collect_view()}
            </div>
        </section>
    }
}

/// The sign-ins to the account, the one asking first and the rest newest first, each ended
/// from here but the one asking; a row leaves as the server says its sign-in has ended.
#[component]
fn SignIns(now: Signal<i64>) -> impl IntoView {
    let held = RwSignal::new(Vec::<SignIn>::new());
    let unread = RwSignal::new(None::<String>);
    let refused = RwSignal::new(None::<(i64, String)>);
    let tasks = page::Tasks::here();
    tasks.spawn(async move {
        match api::sign_ins().await {
            Ok(mut sign_ins) => {
                sign_ins.sort_by_key(|s| std::cmp::Reverse((s.current, s.created)));
                held.try_set(sign_ins);
            }
            Err(failure) => {
                unread.try_set(Some(failure.said()));
            }
        }
    });
    let ids = Memo::new(move |_| held.with(|held| held.iter().map(|s| s.id).collect::<Vec<_>>()));
    let now = Memo::new(move |_| DateTime::from_timestamp_millis(now.get()).unwrap_or_default());
    // The row goes as the server says its sign-in has ended, or was already gone.
    let end = move |id: i64| {
        refused.set(None);
        tasks.spawn(async move {
            match api::end_sign_in(id).await {
                Ok(())
                | Err(api::Failure::Refused(api::Refusal {
                    error: api::Kind::NoSignIn,
                    ..
                })) => held.update(|held| held.retain(|sign_in| sign_in.id != id)),
                Err(failure) => {
                    refused.try_set(Some((id, failure.said())));
                }
            }
        });
    };
    let row = move |id: i64| {
        let sign_in = Memo::new(move |last: Option<&Option<SignIn>>| {
            let now = held.with(|held| held.iter().find(|sign_in| sign_in.id == id).cloned());
            now.or_else(|| last.cloned().flatten())
        });
        let read = move |words: fn(&SignIn, DateTime<Utc>) -> String| {
            Signal::derive(move || {
                sign_in.with(|held| {
                    held.as_ref()
                        .map(|s| words(s, now.get()))
                        .unwrap_or_default()
                })
            })
        };
        let started =
            read(|s, _| page::local_time(s.created.timestamp_millis(), Precision::Minutes));
        let title = Signal::derive(move || format!("Started {}", started.get()));
        // The one asking is in use as it is read.
        let detail = read(|s, now| {
            let used = if s.current { now } else { s.used };
            format!(
                "used {}",
                words::ago(now.timestamp_millis(), used.timestamp_millis())
            )
        });
        let first = Signal::derive(move || ids.with(|ids| ids.first() == Some(&id)));
        let current = sign_in.with_untracked(|s| s.as_ref().is_some_and(|s| s.current));
        let control = match current {
            true => RowControl::Plain,
            false => RowControl::Button {
                label: "End".to_owned(),
                on_press: Callback::new(move |()| end(id)),
            },
        };
        let tag = current.then(|| ("Current".to_owned(), TagTone::Good));
        let note = move || {
            refused.with(|refused| match refused {
                Some((at, said)) if *at == id => {
                    Some(view! { <FieldNote text=said.clone() error=true/> })
                }
                _ => None,
            })
        };
        view! {
            <ListRow title detail tag=tag ruled=Signal::derive(move || !first.get()) control/>
            {note}
        }
    };
    view! {
        <div class="settings-account-part settings-sign-ins">
            <h3 class="settings-account-heading">"Sign-ins"</h3>
            <For each=move || ids.get() key=|id| *id let:id>{row(id)}</For>
            {move || unread.get().map(|text| view! { <FieldNote text error=true/> })}
        </div>
    }
}
