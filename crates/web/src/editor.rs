//! The configuration as the settings screens edit it: one subscription to it and one read
//! of each layer's schema a page load needs, shared by every screen of the settings; and,
//! for each kind of entry a screen edits, the entries its list shows and the drafts of
//! them, saved, reverted and deleted through the configuration API. The rows of a draft are
//! its schema's, whatever the kind; no kind of entry has code of its own.

use std::cell::RefCell;
use std::collections::BTreeMap;

use leptos::prelude::*;
use skyhook_base::decode::{Layer, Record, Shape};
use skyhook_display::config::effective::{
    Configuration, EffectiveEntry, EntryLogin, LoginShown, Shown, Signed,
};
use skyhook_display::config::row::{Name, Named, Row};
use skyhook_display::config::skill::TheirSkills;

use crate::api::{self, Failure};
use crate::components::{Glyph, ListItem, StaleNotice, Switched};
use crate::entries::{
    self, Drafts, Item, Key, Kind, Owner, Refused, Saving, Shows, Tab, ValuesDraft,
};
use crate::live::{self, Configuring, Followed, Link};
use crate::page::Tasks;
use crate::settings::{self, Edit, Form, Path, Unnamed};

thread_local! {
    /// Each layer's schema, read once a page load.
    static SCHEMAS: RefCell<Vec<(Layer, Shape)>> = const { RefCell::new(Vec::new()) };
}

/// What the settings screens share of the configuration: what is read of it, the schema of
/// each layer a screen writes, which of their lists' entries the screens show, and the layer
/// a screen of values writes.
#[derive(Clone, Copy)]
pub struct Configured {
    pub followed: Followed<Configuring>,
    /// Every entry and value the account reads, in their places; and, to an admin, each row
    /// of the system's that its own takes the place of, as the system's layer writes it.
    pub entries: Memo<Vec<EffectiveEntry>>,
    /// Whether the account reads it as an admin, as the subscription last read it.
    pub admin: Memo<bool>,
    pub tab: RwSignal<Tab>,
    /// Whether its subscription is shown every other account's skills: asked by the page
    /// that shows them, while it is open.
    pub theirs: RwSignal<TheirSkills>,
    /// The layer a screen that edits values writes: an admin's choice, else the account's.
    pub values: RwSignal<Layer>,
    /// Counts the schemas read into `SCHEMAS`, by which what reads one hears of it.
    arrived: RwSignal<u64>,
    asked: StoredValue<Vec<Layer>>,
    tasks: Tasks,
    /// What stopped a schema being read.
    unread: RwSignal<Option<String>>,
}

impl Configured {
    /// The configuration as `link` reads it for an account, which signed in an admin where
    /// `admin` says, until the subscription says how it reads it: its lists showing all they
    /// hold, and a screen of values the system's where it signed in an admin.
    pub fn new(link: Link, admin: ReadSignal<bool>) -> Self {
        let theirs = RwSignal::new(TheirSkills::Hidden);
        let followed = live::follow(link, move || Some(Configuring(Named::Config, theirs.get())));
        let entries = Memo::new(move |_| {
            followed
                .held
                .with(|held| held.as_ref().map(Configuration::shown).unwrap_or_default())
        });
        let values = RwSignal::new(if admin.get_untracked() {
            Layer::System
        } else {
            Layer::User
        });
        let admin = Memo::new(move |_| {
            (followed.held)
                .with(|held| held.as_ref().map_or_else(|| admin.get(), |held| held.admin))
        });
        // An account no admin now writes its own.
        Effect::new(move |_| {
            if !admin.get() && values.get_untracked() == Layer::System {
                values.set(Layer::User);
            }
        });
        Self {
            followed,
            entries,
            admin,
            tab: RwSignal::new(Tab::default()),
            theirs,
            values,
            arrived: RwSignal::new(0),
            asked: StoredValue::new(Vec::new()),
            tasks: Tasks::here(),
            unread: RwSignal::new(None),
        }
    }

    /// Read the schema of `layer`, unless it is read or being read.
    fn need(self, layer: Layer) {
        let held = SCHEMAS.with_borrow(|held| held.iter().any(|(at, _)| *at == layer));
        if held || self.asked.with_value(|asked| asked.contains(&layer)) {
            return;
        }
        self.asked.update_value(|asked| asked.push(layer));
        let (arrived, asked, unread) = (self.arrived, self.asked, self.unread);
        self.tasks.spawn(async move {
            match api::schema(&Named::Config, layer).await {
                Ok(shape) => {
                    SCHEMAS.with_borrow_mut(|held| held.push((layer, shape)));
                    arrived.try_update(|arrived| *arrived += 1);
                }
                Err(failure) => {
                    asked.try_update_value(|asked| asked.retain(|at| *at != layer));
                    unread.try_set(Some(failure.said()));
                }
            }
        });
    }

    /// What `row`, written in `layer`, may hold, as a schema read says: a layer's own, else
    /// the account's, by which what an account reads of the system's is drawn. Tracked.
    pub fn shape_of(self, row: &Row, layer: Layer) -> Option<Shape> {
        self.with_shape(row, layer, Clone::clone)
    }

    fn with_shape<T>(
        self,
        row: &Row,
        layer: Layer,
        project: impl FnOnce(&Shape) -> T,
    ) -> Option<T> {
        if self.admin.get() || layer == Layer::User {
            self.need(layer);
        }
        self.arrived.track();
        SCHEMAS.with_borrow(|held| {
            let shape = (held.iter().find(|(at, _)| *at == layer))
                .or_else(|| held.iter().find(|(at, _)| *at == Layer::User))
                .map(|(_, shape)| shape)?;
            row.shape(shape).map(project)
        })
    }

    /// What an entry of `kind` written in `layer` may hold: tracked.
    fn record(self, kind: &Kind, layer: Layer) -> Option<Record> {
        let row = kind.row("entry".parse().expect("a row's name"));
        match self.shape_of(&row, layer)? {
            Shape::Record(record) => Some(record),
            _ => None,
        }
    }

    /// Whether the schema of `layer` is read: tracked.
    fn read(self, layer: Layer) -> bool {
        self.arrived.track();
        SCHEMAS.with_borrow(|held| held.iter().any(|(at, _)| *at == layer))
    }

    /// What the value `key` of the top level takes where `layer` leaves it out, as its
    /// schema says: tracked.
    pub fn left_out(self, key: &str, layer: Layer) -> Option<serde_json::Value> {
        self.need(layer);
        self.arrived.track();
        SCHEMAS.with_borrow(|held| {
            let (_, shape) = held.iter().find(|(at, _)| *at == layer)?;
            let Shape::Record(document) = shape else {
                return None;
            };
            match &document.field(key)?.left_out {
                skyhook_base::decode::LeftOut::Default(value) => Some(value.clone()),
                _ => None,
            }
        })
    }

    /// What the page could not read, where it could not.
    pub fn said(self) -> Option<String> {
        let refused =
            (self.followed.refused).with(|refused| refused.as_ref().map(ToString::to_string));
        refused.or_else(|| self.unread.get())
    }

    /// The logins of the provider entries read that sign in: tracked.
    pub fn logins(self) -> Vec<EntryLogin> {
        self.followed.held.with(|held| {
            (held.as_ref())
                .map(|held| held.logins.clone())
                .unwrap_or_default()
        })
    }
}

/// A form saved in one request, each changed value over its own revision.
#[derive(Clone, Copy)]
pub struct ValueEditor {
    pub draft: RwSignal<ValuesDraft>,
    submit: Callback<bool>,
}

impl ValueEditor {
    pub fn new(
        named: Named,
        layer: Signal<Layer>,
        entries: Memo<Vec<EffectiveEntry>>,
        holds: impl Fn(&Row) -> bool + 'static,
    ) -> Self {
        let draft = RwSignal::new(ValuesDraft::default());
        crate::page::protect(move || draft.with(ValuesDraft::dirty));
        Effect::new(move |_| {
            let layer = layer.get();
            entries.with(|held| draft.update(|draft| draft.follow(layer, &holds, held)));
        });
        let tasks = Tasks::here();
        let submit = Callback::new(move |overwrite| {
            let Some(sent) = draft.try_update(|draft| draft.save(overwrite)).flatten() else {
                return;
            };
            let named = named.clone();
            tasks.spawn(async move {
                let answer = api::change(&named, sent.layer, &sent.changes)
                    .await
                    .map_err(|failure| {
                        let stale = failure.stale();
                        (failure.said(), stale)
                    });
                draft.try_update(|draft| draft.answer(sent, answer));
            });
        });
        Self { draft, submit }
    }

    pub fn dirty(self) -> Signal<bool> {
        Signal::derive(move || self.draft.with(ValuesDraft::dirty))
    }

    pub fn save(self) {
        self.submit.run(false);
    }

    pub fn revert(self) {
        self.draft.update(ValuesDraft::revert);
    }

    pub fn refused(self) -> Option<String> {
        self.draft.with(|draft| match &draft.refused {
            Some((said, false)) => Some(said.clone()),
            _ => None,
        })
    }

    pub fn stale(self) -> impl IntoView {
        move || {
            let (said, true) = self.draft.with(|draft| draft.refused.clone())? else {
                return None;
            };
            Some(view! {
                <StaleNotice said=said on_overwrite=move |()| self.submit.run(true) on_reload=move |()| self.draft.update(ValuesDraft::reload)/>
            })
        }
    }
}

/// A switch the server refused: what it said, and, where it refused it because the switches
/// changed since they were read, the switch, to be made again over them as they are now.
#[derive(Clone, Debug, PartialEq)]
struct Unswitched {
    said: String,
    stale: Option<(String, bool)>,
}

/// How a kind's list tells an entry's state: as ready or needing attention, as providers
/// are; or only where it needs attention.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Readiness {
    Told,
    Attention,
}

#[derive(Clone, Copy)]
pub struct Editor {
    pub configured: Configured,
    shows: Signal<Shows>,
    kind: StoredValue<Kind>,
    /// What one of the kind's entries is called, as the plus and a new entry name it.
    noun: &'static str,
    readiness: Readiness,
    drafts: RwSignal<Drafts>,
    tasks: Tasks,
    /// The last switch that was refused.
    switch_refused: RwSignal<Option<Unswitched>>,
    /// What the server refused of the deletion last asked, said in the card that asked.
    pub removal: RwSignal<Option<String>>,
    /// Whether the card asking before a deletion is open: closed as the deletion's answer
    /// is said elsewhere than in it.
    pub deleting: RwSignal<bool>,
    /// Words in place of the detail of each entry they are given for.
    details: RwSignal<BTreeMap<Key, String>>,
}

impl Editor {
    /// An editor of the entries `kind` names, each called a `noun`, of `only`'s alone
    /// where it names an owner, as the tab shown shows them.
    pub fn new(
        configured: Configured,
        only: Option<Owner>,
        kind: Kind,
        noun: &'static str,
        readiness: Readiness,
    ) -> Self {
        let tab = configured.tab;
        let shows = Signal::derive(move || Shows {
            only: only.clone(),
            tab: tab.get(),
        });
        let editor = Self {
            configured,
            shows,
            kind: StoredValue::new(kind),
            noun,
            readiness,
            drafts: RwSignal::new(Drafts::default()),
            tasks: Tasks::here(),
            switch_refused: RwSignal::new(None),
            removal: RwSignal::new(None),
            deleting: RwSignal::new(false),
            details: RwSignal::new(BTreeMap::new()),
        };
        crate::page::protect(move || {
            configured
                .entries
                .with(|held| editor.drafts.with(|drafts| drafts.unfinished(held)))
        });
        // A draft follows what is read of its row, and one of an entry the list shows no
        // more is shown no more, what was typed in it kept; the first entry the account
        // writes is shown once one is read and none is.
        Effect::new(move |_| {
            let shows = shows.get();
            let admin = configured.admin.get();
            let ready = editor.ready();
            configured.entries.with(|held| {
                editor.drafts.update(|drafts| {
                    let hidden = |key: &Key| match key {
                        Key::Saved(owner, _) => !shows.holds(owner),
                        Key::New(..) => false,
                    };
                    if drafts.opened().is_some_and(hidden) {
                        drafts.close(held);
                    }
                    drafts.follow(held);
                });
                if !ready
                    || editor
                        .drafts
                        .with_untracked(|drafts| drafts.opened().is_some())
                {
                    return;
                }
                // Of the entries it writes, the first written rather than built in; else
                // the first shown.
                let first = editor.kind.with_value(|kind| {
                    let items = entries::items(kind, &shows, held);
                    let writes = |item: &&Item| {
                        item.key.owner().writes(admin)
                            && matches!(item.entry.shown, Shown::Written(_))
                    };
                    let first = items.iter().find(writes).or(items.first());
                    first.map(|item| item.key.clone())
                });
                if let Some(first) = first {
                    editor.drafts.update(|drafts| drafts.pick(first, held));
                }
            });
        });
        editor
    }

    /// Whose a new entry of the list may be, as the account writes them: tracked.
    fn adds(self) -> Vec<Layer> {
        let admin = self.configured.admin.get();
        let mut layers = self.shows.with(|shows| shows.adds(admin));
        self.kind.with_value(|kind| {
            layers.retain(|layer| !kind.shadowed.contains(&Owner::in_layer(*layer)));
        });
        layers
    }

    /// Whether the schema of each layer the list adds to is read, which it asks for where
    /// not, and the account's own, by which what it reads of any other is drawn: tracked.
    fn ready(self) -> bool {
        let mut layers = self.adds();
        if !layers.contains(&Layer::User) {
            layers.push(Layer::User);
        }
        layers.into_iter().all(|layer| {
            self.configured.need(layer);
            self.configured.read(layer)
        })
    }

    /// What one of `layer`'s entries may hold: tracked.
    fn record(self, layer: Layer) -> Option<Record> {
        self.kind
            .with_value(|kind| self.configured.record(kind, layer))
    }

    /// A list needs the entry's kind, a table only its columns.
    pub fn rows(self) -> Vec<ListItem<Key>> {
        self.listed(false)
    }

    pub fn table(self) -> Vec<ListItem<Key>> {
        self.listed(true)
    }

    fn listed(self, table: bool) -> Vec<ListItem<Key>> {
        let shows = self.shows.get();
        let admin = self.configured.admin.get();
        let logins = (!table).then(|| self.configured.logins());
        let mut rows = self.configured.entries.with(|held| {
            let listed = self
                .kind
                .with_value(|kind| entries::items(kind, &shows, held));
            let mut rows = Vec::with_capacity(listed.len());
            for item in listed {
                let owner = item.key.owner();
                let switch = self.switched(&item);
                let glyph = logins
                    .as_ref()
                    .filter(|_| owner.writes(admin))
                    .and_then(|logins| glyph(&item, self.readiness, logins, Said::Row));
                let mut row = ListItem {
                    owner: Some(owner.words()),
                    replaces: item.replaces,
                    built_in: matches!(item.entry.shown, Shown::BuiltIn(_)),
                    glyph: glyph.map(|(glyph, _)| (glyph, None)),
                    switch,
                    ..ListItem::new(item.key, item.name)
                };
                if let Shown::Written(written) = &item.entry.shown {
                    if !table {
                        row.detail = self.details.with(|details| details.get(&row.key).cloned());
                    }
                    let layer = owner.layer().unwrap_or(Layer::User);
                    self.configured.with_shape(&item.entry.row, layer, |shape| {
                        if let Shape::Record(record) = shape {
                            if table {
                                row.cells = settings::cells(record, &written.value);
                            } else if row.detail.is_none() {
                                row.detail = settings::kind(record, &written.value);
                            }
                        }
                    });
                }
                rows.push(row);
            }
            rows
        });
        self.drafts.with(|drafts| {
            rows.extend(drafts.news().map(|(key, name)| ListItem {
                owner: Some(key.owner().words()),
                ..ListItem::new(key.clone(), name)
            }));
        });
        rows
    }

    /// The plus's name, where the list takes a new entry once the schemas it needs are
    /// read: tracked.
    pub fn plus(self) -> Option<String> {
        let adds = !self.adds().is_empty() && self.ready();
        adds.then(|| format!("Add a {}", self.noun))
    }

    /// The entry shown.
    pub fn picked(self) -> Option<Key> {
        self.drafts.with(|drafts| drafts.opened().cloned())
    }

    /// Which draft is shown, and whether the account is an admin: what draws one is drawn
    /// again for each, and for the same as the account's role changes what it may write.
    pub fn begun(self) -> (bool, u64) {
        let shown = self
            .drafts
            .with(|drafts| drafts.open().map_or(0, |(_, draft)| draft.id));
        (self.configured.admin.get(), shown)
    }

    pub fn pick(self, key: Key) {
        self.unask();
        (self.configured.entries)
            .with_untracked(|held| self.drafts.update(|drafts| drafts.pick(key, held)));
    }

    /// Begin a new entry, the account's own where it may add one, else the system's.
    pub fn add(self) {
        let Some(layer) = untrack(|| self.adds().first().copied()) else {
            return;
        };
        let Some(record) = untrack(|| self.record(layer)) else {
            return;
        };
        self.unask();
        self.configured.entries.with_untracked(|held| {
            self.drafts.update(|drafts| {
                self.kind
                    .with_value(|kind| drafts.add(kind, layer, &record, held));
            });
        });
    }

    /// Whose the new entry shown may be, and whose it is, where the account chooses: an
    /// admin's own or the system's.
    pub fn owners(self) -> Option<(Vec<Layer>, Layer)> {
        let adds = self.adds();
        let open = self.drafts.with(|drafts| match drafts.opened() {
            Some(Key::New(_, layer)) => Some(*layer),
            _ => None,
        })?;
        (adds.len() > 1).then_some((adds, open))
    }

    /// Make the new entry shown one of `layer`'s.
    pub fn reown(self, layer: Layer) {
        self.drafts.update(|drafts| drafts.reown(layer));
    }

    /// Close the card asking before a deletion, and drop what was refused of it, as another
    /// entry is shown.
    fn unask(self) {
        self.deleting.set(false);
        self.removal.set(None);
    }

    /// The entry shown is read and not written here: another account's, the system's to
    /// an account that is no admin, or one the account reads of the system's but does not
    /// write as it is shown. Read once for each draft begun.
    pub fn read_only(self) -> bool {
        let admin = self.configured.admin.get_untracked();
        self.drafts.with_untracked(|drafts| {
            let Some((key, draft)) = drafts.open() else {
                return true;
            };
            let owner = key.owner();
            let Some(row) = &draft.saved else {
                return !owner.writes(admin);
            };
            let written = self.configured.entries.with_untracked(|held| {
                (held.iter()).any(|entry| {
                    entry.row == *row
                        && Owner::of(&entry.layer) == owner
                        && matches!(entry.shown, Shown::Written(_))
                })
            });
            !owner.writes(admin) || !written
        })
    }

    /// The layer whose schema draws the entry shown: its own, else the account's.
    fn drawn(self) -> Option<Layer> {
        let owner = self.drafts.with(|drafts| drafts.opened().map(Key::owner))?;
        Some(owner.layer().unwrap_or(Layer::User))
    }

    /// What a setting naming another entry of one of `layer`'s is offered of what the
    /// account's sessions run with, and what a target of the layer may name: tracked.
    fn offered(self, layer: Layer) -> settings::Offered {
        let routes = self.configured.followed.held.with(|held| {
            let mut routes = held.iter().flat_map(|held| &held.routes);
            routes.find(|routes| routes.layer == layer).cloned()
        });
        (self.configured.entries).with(|held| entries::offered(held, routes.as_ref()))
    }

    /// The rows of the entry shown: of a machine's targets, all but the machine each
    /// starts from, which the kind says.
    pub fn form(self) -> Option<Form> {
        let layer = self.drawn()?;
        let record = self.record(layer)?;
        let offered = self.offered(layer);
        let form = self.drafts.with(|drafts| {
            drafts
                .open()
                .map(|(_, draft)| draft.form(&record, &offered))
        })?;
        let fixed = self.kind.with_value(|kind| kind.origin.is_some());
        Some(match fixed {
            true => form.without(&[entries::ORIGIN.to_owned()]),
            false => form,
        })
    }

    /// Words in place of the kind's own detail of each entry they are given for.
    pub fn detail(self, details: BTreeMap<Key, String>) {
        self.details.set(details);
    }

    /// The switch of `item`, of the account's new sessions, where it is one they may run
    /// with.
    fn switched(self, item: &Item) -> Option<Switched> {
        if !self.switches() {
            return None;
        }
        let on = self.kind.with_value(|kind| kind.on(item.entry))?;
        let name = item.name.clone();
        Some(Switched {
            on,
            on_toggle: Callback::new(move |next| self.switch(&name, next)),
        })
    }

    /// Whether the kind's entries are switched for the account's new sessions.
    pub fn switches(self) -> bool {
        self.kind.with_value(|kind| kind.switched_by.is_some())
    }

    /// Switch the entry `name` `on` in the account's new sessions.
    fn switch(self, name: &str, on: bool) {
        let changing = self
            .configured
            .entries
            .with_untracked(|held| self.kind.with_value(|kind| kind.switch(name, on, held)));
        let Some(changing) = changing else {
            return;
        };
        self.switch_refused.set(None);
        let (refused, name) = (self.switch_refused, name.to_owned());
        self.tasks.spawn(async move {
            if let Err(failure) = api::change(&Named::Config, Layer::User, &[changing]).await {
                let stale = failure.stale().then_some((name, on));
                let said = failure.said();
                refused.try_set(Some(Unswitched { said, stale }));
            }
        });
    }

    /// What the server said of the last switch it refused, but as stale.
    pub fn switch_refused(self) -> Option<String> {
        let refused = self.switch_refused.get();
        refused
            .filter(|refused| refused.stale.is_none())
            .map(|refused| refused.said)
    }

    /// What the server said of the save of the draft shown, or else of the last switch, it
    /// refused because what it named changed since it was read: tracked.
    pub fn stale(self) -> Option<String> {
        let refused = self.refused().filter(|refused| refused.stale.is_some());
        let switched = || {
            let refused = self.switch_refused.get();
            refused
                .filter(|refused| refused.stale.is_some())
                .map(|refused| refused.said)
        };
        refused.map_or_else(switched, |refused| refused.said)
    }

    /// Make what [`stale`](Self::stale) says was refused again over what is there now: the
    /// draft's save or deletion naming nothing of its rows, or the switch over the switches
    /// as they are read now.
    pub fn overwrite(self) {
        if self.draft_stale() {
            return self.submit(true);
        }
        let stale = self.switch_refused.get_untracked();
        if let Some((name, on)) = stale.and_then(|refused| refused.stale) {
            self.switch(&name, on);
        }
    }

    /// Drop what [`stale`](Self::stale) says was refused for what is there now.
    pub fn reload(self) {
        match self.draft_stale() {
            true => self.revert(),
            false => self.switch_refused.set(None),
        }
    }

    /// Whether the server refused the draft shown as stale.
    fn draft_stale(self) -> bool {
        self.drafts.with_untracked(|drafts| {
            let refused = drafts.open().and_then(|(_, draft)| draft.refused.as_ref());
            refused.is_some_and(|refused| refused.stale.is_some())
        })
    }

    pub fn title(self) -> String {
        self.drafts.with(|drafts| {
            (drafts.open())
                .map(|(_, draft)| draft.name.clone())
                .unwrap_or_default()
        })
    }

    /// What kind of entry the one shown is.
    pub fn kind(self) -> Option<String> {
        let layer = self.drawn()?;
        let record = self.record(layer)?;
        self.drafts.with(|drafts| {
            let (_, draft) = drafts.open()?;
            settings::kind(&record, draft.entry.value())
        })
    }

    /// The item the list shows of the entry shown, as `read` reads it: tracked.
    fn shown<T>(self, read: impl FnOnce(&Item) -> T) -> Option<T> {
        let key = self.picked()?;
        let shows = self.shows.get();
        self.configured.entries.with(|held| {
            let items = self
                .kind
                .with_value(|kind| entries::items(kind, &shows, held));
            items.iter().find(|item| item.key == key).map(read)
        })
    }

    /// The state of the entry shown, as its list row tells it.
    pub fn state(self) -> Option<(Glyph, String)> {
        let admin = self.configured.admin.get();
        let logins = self.configured.logins();
        self.shown(|item| {
            // What is not configured is said at the setting that names it.
            glyph(item, self.readiness, &logins, Said::Setting)
                .filter(|_| item.key.owner().writes(admin))
                .map(|(glyph, words)| (glyph, words.to_owned()))
        })
        .flatten()
    }

    /// Whether the entry shown signs in and is not signed in.
    pub fn signed_out(self) -> bool {
        let logins = self.configured.logins();
        self.shown(|item| !signed(item, &logins)).unwrap_or(false)
    }

    /// What of the entry shown sessions are not offered, at the setting that names it.
    pub fn attention(self) -> Vec<(settings::Path, String)> {
        let attention = self.shown(|item| {
            (item.entry.left_out.iter())
                .map(|left_out| (left_out.path("children"), "Not configured".to_owned()))
                .collect()
        });
        attention.unwrap_or_default()
    }

    /// Where the entry shown is, in words: whose it is, its kind and its name.
    pub fn located(self) -> String {
        let (owner, name) = self.drafts.with_untracked(|drafts| {
            drafts
                .open()
                .map(|(key, draft)| (key.owner(), draft.name.clone()))
                .unwrap_or((Owner::You, String::new()))
        });
        let layer = match owner {
            Owner::Shared => "shared".to_owned(),
            Owner::You => "yours".to_owned(),
            Owner::Account(account) => account.to_string(),
        };
        let section = self
            .kind
            .with_value(|kind| kind.section.as_str().to_owned());
        format!("{layer} / {section} / {name}")
    }

    /// What a new entry is called until it is named.
    pub fn placeholder(self) -> String {
        format!("New {}", self.noun)
    }

    /// The draft shown is of an entry not saved yet.
    pub fn unsaved(self) -> bool {
        (self.drafts).with_untracked(|drafts| {
            drafts
                .open()
                .is_some_and(|(_, draft)| draft.saved.is_none())
        })
    }

    /// The draft shown writes other than what is saved, and has a name it may be saved by.
    pub fn dirty(self) -> bool {
        self.drafts.with(|drafts| {
            let Some((_, draft)) = drafts.open() else {
                return false;
            };
            draft.name.parse::<Name>().is_ok()
                && self.configured.entries.with(|held| draft.dirty(held))
        })
    }

    /// What the server refused of the last save of the draft shown.
    pub fn refused(self) -> Option<Refused> {
        self.drafts
            .with(|drafts| drafts.open().and_then(|(_, draft)| draft.refused.clone()))
    }

    /// Make `edit` at `path` of the draft shown.
    pub fn edit(self, path: Path, edit: Edit) -> Result<(), Unnamed> {
        let layer = untrack(|| self.drawn());
        let Some(record) = layer.and_then(|layer| untrack(|| self.record(layer))) else {
            return Ok(());
        };
        self.configured.entries.with_untracked(|held| {
            let mut made = Ok(());
            self.drafts.update(|drafts| {
                made = self
                    .kind
                    .with_value(|kind| drafts.edit(kind, &record, &path, edit, held));
            });
            made
        })
    }

    pub fn revert(self) {
        (self.configured.entries)
            .with_untracked(|held| self.drafts.update(|drafts| drafts.revert(held)));
    }

    pub fn save(self) {
        self.submit(false);
    }

    fn submit(self, over: bool) {
        let layer = untrack(|| self.drawn());
        let Some(record) = layer.and_then(|layer| untrack(|| self.record(layer))) else {
            return;
        };
        let mut sent = None;
        self.configured.entries.with_untracked(|held| {
            self.drafts.update(|drafts| {
                sent = self.kind.with_value(|kind| match over {
                    true => drafts.overwrite(kind, held),
                    false => drafts.save(kind),
                });
            });
        });
        self.send(sent, Some(record));
    }

    pub fn delete(self) {
        let mut sent = None;
        (self.configured.entries)
            .with_untracked(|held| self.drafts.update(|drafts| sent = drafts.delete(held)));
        if sent.is_none() {
            self.deleting.set(false);
        }
        self.send(sent, None);
    }

    /// Send `sent`, a save of a draft `record` describes, and hold its answer: everything
    /// the answer needs is read before it is sent, and the answer touches only what may be
    /// gone by then, through the screen's tasks.
    fn send(self, sent: Option<(Saving, Layer, Vec<entries::Changing>)>, record: Option<Record>) {
        let Some((saving, layer, changes)) = sent else {
            return;
        };
        let (drafts, entries, removal) = (self.drafts, self.configured.entries, self.removal);
        let deleting = self.deleting;
        self.tasks.spawn(async move {
            let answer = api::change(&Named::Config, layer, &changes).await;
            let Some(held) = entries.try_read_untracked() else {
                return;
            };
            let mut card = false;
            let refused = drafts.try_update(|drafts| {
                card = saving.deletion_shown(drafts);
                match answer {
                    Ok(written) => {
                        drafts.saved(saving, &written, &held);
                        None
                    }
                    Err(failure) => {
                        let stale = failure.stale();
                        let (message, diagnostics) = match failure {
                            Failure::Refused(refusal) => {
                                let diagnostics = refusal.diagnostics.into_iter().map(Into::into);
                                (refusal.message, diagnostics.collect())
                            }
                            unreached => (unreached.said(), Vec::new()),
                        };
                        drafts.refused(
                            &saving,
                            (message, diagnostics, stale),
                            record.as_ref(),
                            &held,
                        )
                    }
                }
            });
            if card {
                let refused = refused.flatten();
                deleting.try_set(refused.is_some());
                removal.try_set(refused);
            }
        });
    }

    /// The columns of a table of the kind's entries: their names, then those their schema
    /// names.
    pub fn heads(self) -> Vec<settings::Head> {
        let layer = self.adds().first().copied().unwrap_or(Layer::User);
        (self.record(layer)).map_or_else(Vec::new, |record| settings::heads(&record, "Name"))
    }
}

/// Whether `item` is signed in, where it signs in at all.
fn signed(item: &Item, logins: &[EntryLogin]) -> bool {
    let login = (logins.iter()).find(|login| {
        Some(login.layer) == item.key.owner().layer() && login.provider.as_str() == item.name
    });
    matches!(
        login.map(|login| &login.login),
        Some(
            LoginShown::Kept {
                signed: Signed::In,
                ..
            } | LoginShown::Shared { usable: true }
        ) | None
    )
}

/// Where what is not configured of an entry is said: on its row of a list, or at the
/// setting that names it, and so not as the whole entry's state.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Said {
    Row,
    Setting,
}

/// The state an item of the list shows, where it shows one: why sessions cannot use it,
/// or, where its kind tells each entry's readiness, that they can.
fn glyph(
    item: &Item,
    readiness: Readiness,
    logins: &[EntryLogin],
    said_at: Said,
) -> Option<(Glyph, &'static str)> {
    let entry = item.entry;
    let fault = match &entry.shown {
        Shown::Written(written) => written.fault.is_some(),
        _ => false,
    };
    let signed = signed(item, logins);
    let said = |said| Some((Glyph::Needs, said));
    let left_out = said_at == Said::Row && !entry.left_out.is_empty();
    match (fault, !left_out, signed, readiness) {
        (true, ..) => said("Needs attention"),
        (_, false, ..) => said("Not configured"),
        (_, _, false, _) => said("Not signed in"),
        (.., Readiness::Told) => Some((Glyph::Done, "Ready")),
        (.., Readiness::Attention) => None,
    }
}
