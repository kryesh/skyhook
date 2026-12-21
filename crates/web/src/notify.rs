//! Desktop notifications: this browser's switches, which it keeps itself (the server keeps
//! none), and the moments of the account's sessions raised as the browser's notifications
//! while the switches allow. Which change of a row is a moment is `listing::moment`'s rule.

use leptos::prelude::*;
use skyhook_display::{
    Missed, Refusal, SessionActivity,
    remote::{ActivitySubscription, Sessions},
};
use wasm_bindgen::{JsCast as _, JsValue, closure::Closure};
use wasm_bindgen_futures::JsFuture;
use web_sys::{Event, Notification, NotificationOptions, NotificationPermission};

use crate::{
    listing::{Compose, Detail, Line, moment::Moment},
    live::{self, Subject},
    page::{self, Tasks},
    pages::shell::Held,
};

/// Whether this browser lets the page notify its reader.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Permission {
    Granted,
    Unasked,
    /// Refused, or not offered at all.
    Blocked,
}

impl Permission {
    fn read() -> Self {
        let window = web_sys::window().expect("the client runs in a window");
        let offered = js_sys::Reflect::has(&window, &"Notification".into()).unwrap_or(false);
        match offered.then(Notification::permission) {
            Some(NotificationPermission::Granted) => Self::Granted,
            Some(NotificationPermission::Default) => Self::Unasked,
            _ => Self::Blocked,
        }
    }
}

/// Where this browser keeps whether it notifies at all.
const NOTIFY: &str = "skyhook.notify";

/// Whether this browser keeps `key` on, if it keeps it at all.
fn kept(key: &str) -> Option<bool> {
    page::kept(key).map(|kept| kept == "on")
}

fn keep(key: &str, on: bool) {
    page::keep(key, if on { "on" } else { "off" });
}

/// This browser's notification switches as the page holds them.
#[derive(Clone, Copy)]
pub struct Switches {
    pub permission: RwSignal<Permission>,
    wanted: RwSignal<bool>,
    /// Each moment's switch, in the order of `Moment::ALL`.
    moments: [RwSignal<bool>; 3],
}

impl Switches {
    fn read() -> Self {
        Self {
            permission: RwSignal::new(Permission::read()),
            wanted: RwSignal::new(kept(NOTIFY).unwrap_or(true)),
            moments: Moment::ALL
                .map(|moment| RwSignal::new(kept(moment.key()).unwrap_or(moment.unless_said()))),
        }
    }

    /// Whether the browser notifies at all: it allows it and its reader wants it.
    pub fn on(&self) -> bool {
        self.permission.get() == Permission::Granted && self.wanted.get()
    }

    /// Whether `moment` is told.
    fn wants(&self, moment: Moment) -> bool {
        self.on() && self.switch(moment).get()
    }

    pub fn switch(&self, moment: Moment) -> RwSignal<bool> {
        let at = Moment::ALL.iter().position(|each| *each == moment);
        self.moments[at.expect("every moment is one of them")]
    }

    /// Turn notifying on or off, asking the browser to allow it as it is turned on where
    /// the browser has not been asked.
    pub fn want(&self, next: bool, tasks: Tasks) {
        self.wanted.set(next);
        keep(NOTIFY, next);
        let permission = self.permission;
        if next && permission.get_untracked() == Permission::Unasked {
            tasks.spawn(async move {
                if let Ok(asked) = Notification::request_permission() {
                    let _ = JsFuture::from(asked).await;
                }
                permission.try_set(Permission::read());
            });
        }
    }

    pub fn pick(&self, moment: Moment, next: bool) {
        self.switch(moment).set(next);
        keep(moment.key(), next);
    }
}

/// Raise the moments of the account's sessions while the switches allow, for the life of
/// the calling owner, a notification opening its session with `open`; and give the page
/// the switches.
pub fn follow(held: Held, open: Callback<Detail>) -> Switches {
    let switches = Switches::read();
    // One handler for every notification, which reads the session its notification is of.
    let pressed = Closure::<dyn Fn(Event)>::new(move |event: Event| {
        let notification = event
            .target()
            .and_then(|target| target.dyn_into::<Notification>().ok());
        let Some(notification) = notification else {
            return;
        };
        let detail = notification
            .data()
            .as_string()
            .and_then(|path| Compose::at(&path))
            .and_then(Compose::detail);
        if let Some(detail) = detail {
            if let Some(window) = web_sys::window() {
                let _ = window.focus();
            }
            open.run(detail);
        }
        notification.close();
    });
    let desktop = Watching(StoredValue::new_local(Desktop {
        held,
        switches,
        pressed,
    }));
    live::follow(held.link, move || {
        Moment::ALL
            .into_iter()
            .any(|moment| switches.wants(moment))
            .then_some(desktop)
    });
    switches
}

struct Desktop {
    held: Held,
    switches: Switches,
    pressed: Closure<dyn Fn(Event)>,
}

impl Desktop {
    fn notify(&self, activity: &SessionActivity) {
        let chosen = untrack(|| Moment::of(activity, |moment| self.switches.wants(moment)));
        let Some(moment) = chosen else {
            return;
        };
        let held = self.held;
        let line = held.away.with_untracked(|away| {
            held.offered
                .with_untracked(|offered| Line::of(&activity.row, offered, away))
        });
        // A browser that will not show a page's notification is as one that has none.
        if raise(&line, moment, held.now.get_untracked(), &self.pressed).is_none() {
            self.switches.permission.set(Permission::Blocked);
        }
    }
}

/// Act on each push as it arrives, not on a reactive snapshot that can coalesce
/// several pushes or outlive the connection that delivered them.
#[derive(Clone, Copy, PartialEq)]
struct Watching(StoredValue<Desktop, LocalStorage>);

impl Subject for Watching {
    type Held = Self;
    type Stream = ActivitySubscription;
    type Push = Vec<SessionActivity>;

    async fn open(self, sessions: Sessions) -> Result<(Self, Self::Stream), Refusal> {
        let ((), stream) = sessions.subscribe_activity().await?;
        Ok((self, stream))
    }

    async fn next(stream: &mut Self::Stream) -> Result<Self::Push, Missed> {
        stream.recv().await
    }

    fn apply(_: &mut Self::Stream, held: &mut Self, push: Self::Push) {
        held.0.with_value(|desktop| {
            for activity in &push {
                desktop.notify(activity);
            }
        });
    }
}

/// Show `line`'s session at `moment` as the browser's notification: its title, and its state
/// as its row says it at `now`; tagged by both, so the page's other tabs raising it too show
/// one. None where the browser refuses it.
fn raise(line: &Line, moment: Moment, now: i64, pressed: &Closure<dyn Fn(Event)>) -> Option<()> {
    let options = NotificationOptions::new();
    options.set_body(&moment.body(&line.shown, now));
    options.set_data(&JsValue::from_str(&line.detail.to_string()));
    options.set_tag(&format!("{} {}", moment.key(), line.detail.id));
    let notification = Notification::new_with_options(&line.title, &options).ok()?;
    notification.set_onclick(Some(pressed.as_ref().unchecked_ref()));
    Some(())
}
