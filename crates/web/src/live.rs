//! What the page's screens hold of the server: each subscription as its subject asks, its
//! first answer and then what is pushed, kept through every connection the page holds. A
//! subscription is made again when its subject changes (once a person stops changing it,
//! where the subject says to wait for that) and when the connection comes back, and asked
//! again, pausing, while the server refuses to take it up after it fell behind; the rows it
//! held are shown meanwhile, and it is dropped as its screen leaves. Only the newest
//! subject's answer is ever held: an older one's subscription is dropped before the newer
//! is made. What an older subject answered stays held, for showing, until the newer is
//! answered; what is acted on reads only the answer to the subject named now.

use std::{future::Future, pin::pin};

use futures_channel::mpsc;
use futures_util::{
    StreamExt as _,
    future::{self, AbortHandle, Either},
};
use leptos::prelude::*;
use skyhook_display::{
    Attendance, Draft, DraftCatalog, DraftPlace, Hosts, HostsPush, List, ListEdit, ListPush,
    ListQuery, Missed, PageRows, PreferencesFor, RecentPush, Refusal, SavedWorkspace, SessionList,
    WorkspacePush,
    accounts::{self, AccountRecord, AccountsPush},
    config::delegation::ModelChoice,
    config::effective::{Configuration, ConfigurationPush},
    config::row::Named,
    config::skill::TheirSkills,
    product::Presentation,
    remote::{
        AccountsSubscription, ConfigurationSubscription, DraftSubscription, HostsSubscription,
        ListSubscription, RecentSubscription, SavedWorkspacesSubscription, SelectionSubscription,
        Sessions,
    },
    tool::policy::ModeCapabilities,
};

use crate::{
    api,
    listing::{CHATS, SESSIONS, dock::Dock},
    page::Tasks,
};

/// The page's connection as its screens hold it: the sessions it reaches while it stands.
#[derive(Clone, Copy)]
pub struct Link(pub RwSignal<Option<Sessions>, LocalStorage>);

/// Signed-in server metadata is read on demand and shared across screens, but
/// never across connections. A replacement server may carry different binaries.
#[derive(Clone, Copy)]
pub struct About {
    answer: RwSignal<Option<api::Server>>,
    connection: RwSignal<Option<Tasks>>,
    pending: StoredValue<bool>,
}

impl About {
    pub fn new(link: Link) -> Self {
        let answer = RwSignal::new(None);
        let connection = RwSignal::new(None);
        let pending = StoredValue::new(false);
        Effect::new(move |_| {
            answer.set(None);
            pending.set_value(false);
            // Cleaning up the previous effect cancels its HTTP read.
            connection.set(link.0.with(Option::is_some).then(Tasks::here));
        });
        Self {
            answer,
            connection,
            pending,
        }
    }

    fn read(self, needed: Memo<bool>, admin: bool) {
        Effect::new(move |_| {
            if !needed.get() {
                return;
            }
            let Some(tasks) = self.connection.get() else {
                return;
            };
            // A promotion can make more information available without a reconnect.
            let enough = self.answer.with_untracked(|answer| {
                answer
                    .as_ref()
                    .and_then(|answer| answer.held.as_ref())
                    .is_some_and(|held| !admin || held.roles_follow_oidc.is_some())
            });
            if enough || self.pending.get_value() && !admin {
                return;
            }
            tasks.end();
            self.pending.set_value(true);
            tasks.spawn(async move {
                let answer = api::server().await;
                self.pending.set_value(false);
                if let Ok(answer) = answer {
                    self.answer.set(Some(answer));
                }
            });
        });
    }

    pub fn daemons(self, needed: Memo<bool>) -> Memo<Option<api::Held>> {
        self.read(needed, false);
        Memo::new(move |_| self.answer.with(|answer| answer.as_ref()?.held.clone()))
    }

    pub fn administration(self, admin: Memo<bool>) -> Memo<Option<(bool, bool)>> {
        self.read(admin, true);
        Memo::new(move |_| {
            if !admin.get() {
                return None;
            }
            let answer = self.answer.read();
            let server = answer.as_ref()?;
            Some((
                server.sign_in.password(),
                server.held.as_ref()?.roles_follow_oidc?,
            ))
        })
    }
}

/// What a screen subscribes to: how its subscription is made, what it is pushed, and what
/// its holder may ask of it while it stands.
pub trait Subject: Clone + PartialEq + Send + Sync + 'static {
    type Held: 'static;
    type Stream: 'static;
    type Push: 'static;

    /// Only an extensible session list takes requests alongside its pushes.
    const EXTEND: Option<fn(&mut Self::Stream, PageRows)> = None;

    /// How long it waits for the next change, in milliseconds, before it is subscribed to
    /// in place of `before`: a search is typed a character at a time.
    fn settle_ms(&self, _before: Option<&Self>) -> i32 {
        0
    }

    /// What to subscribe to again, once the connection is back, to hold what `held` held.
    fn resumed(&self, _held: &Self::Held) -> Self {
        self.clone()
    }

    fn open(
        self,
        sessions: Sessions,
    ) -> impl Future<Output = Result<(Self::Held, Self::Stream), Refusal>> + 'static;

    fn next(stream: &mut Self::Stream) -> impl Future<Output = Result<Self::Push, Missed>> + '_;

    fn apply(stream: &mut Self::Stream, held: &mut Self::Held, push: Self::Push);
}

/// A subscription as its screen holds it: what it holds, none until it is first answered,
/// and why it was refused, while it was.
pub struct Followed<S: Subject> {
    pub held: RwSignal<Option<S::Held>, LocalStorage>,
    pub refused: RwSignal<Option<Refusal>, LocalStorage>,
    retry: Trigger,
    asks: StoredValue<Option<mpsc::UnboundedSender<PageRows>>, LocalStorage>,
    /// The subject named now, and the one what it holds answers.
    subject: Memo<Option<S>>,
    answers: RwSignal<Option<S>, LocalStorage>,
}

impl<S: Subject> Clone for Followed<S> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<S: Subject> Copy for Followed<S> {}

impl Followed<ListQuery> {
    /// Ask the subscription standing now; none standing, nothing is asked.
    pub fn ask(&self, ask: PageRows) {
        self.asks.with_value(|asks| {
            if let Some(asks) = asks {
                let _ = asks.unbounded_send(ask);
            }
        });
    }
}

impl<S: Subject> Followed<S> {
    /// Retry an initial answer the server refused, keeping any older rows visible.
    pub fn retry(self) {
        self.refused.set(None);
        self.retry.notify();
    }

    /// What `read` reads of what it holds while that answers the subject named now: none
    /// while what is held is an older subject's, kept until the newer is answered.
    pub fn now<T>(&self, read: impl FnOnce(&S::Held) -> T) -> Option<T> {
        let current = (self.answers)
            .with(|answers| answers.is_some() && self.subject.with(|subject| answers == subject));
        current.then(|| self.held.with(|held| held.as_ref().map(read)))?
    }
}

/// Follow what `subject` names, none while it names nothing, for the life of the calling
/// owner.
pub fn follow<S: Subject>(
    link: Link,
    subject: impl Fn() -> Option<S> + Send + Sync + 'static,
) -> Followed<S> {
    // Told only when what it names is another.
    let subject = Memo::new(move |_| subject());
    let held = RwSignal::new_local(None);
    let refused = RwSignal::new_local(None);
    let retry = Trigger::new();
    let answers = RwSignal::new_local(None);
    let asks = StoredValue::new_local(None);
    let tasks = crate::page::Tasks::here();
    let running = StoredValue::new_local(None::<AbortHandle>);
    // What the subscription standing or last standing is of.
    let last = StoredValue::new_local(None::<S>);
    let stop = move || {
        if let Some(Some(running)) = running.try_update_value(Option::take) {
            running.abort();
        }
    };
    Effect::new(move |_| {
        retry.track();
        let sessions = link.0.get();
        let subject = subject.get();
        stop();
        // What names nothing holds nothing; what the connection lost is held until it is back.
        let Some(subject) = subject else {
            last.set_value(None);
            held.set(None);
            answers.set(None);
            return refused.set(None);
        };
        let Some(sessions) = sessions else {
            return;
        };
        let (again, settle) = last.with_value(|last| {
            (
                last.as_ref() == Some(&subject),
                subject.settle_ms(last.as_ref()),
            )
        });
        last.set_value(Some(subject.clone()));
        let named = subject.clone();
        let subject = match again {
            true => held.with_untracked(|held| held.as_ref().map(|held| subject.resumed(held))),
            false => None,
        }
        .unwrap_or(subject);
        let mut extensions = S::EXTEND.map(|extend| {
            let (ask, asked) = mpsc::unbounded();
            asks.set_value(Some(ask));
            (asked, extend)
        });
        let work = async move {
            if settle > 0 {
                crate::page::wait(settle).await;
            }
            let (first, mut stream) = match subject.open(sessions).await {
                Ok(opened) => opened,
                Err(refusal) => return refused.set(Some(refusal)),
            };
            refused.set(None);
            held.set(Some(first));
            answers.set(Some(named));
            let mut pause = crate::page::Pause::new();
            loop {
                let event = {
                    let next = pin!(S::next(&mut stream));
                    if let Some((asked, extend)) = &mut extensions {
                        match future::select(next, asked.next()).await {
                            Either::Left((push, _)) => Ok(push),
                            Either::Right((Some(rows), _)) => Err((*extend, rows)),
                            Either::Right((None, _)) => return,
                        }
                    } else {
                        Ok(next.await)
                    }
                };
                match event {
                    Ok(Ok(push)) => {
                        pause.reset();
                        held.update(|held| {
                            if let Some(held) = held {
                                S::apply(&mut stream, held, push);
                            }
                        });
                    }
                    // It fell behind and the server refused to take it up again: the
                    // stream asks again on its next call, after a pause that grows while
                    // it is refused.
                    Ok(Err(Missed::Lagged)) => pause.wait().await,
                    // The connection that ended is followed again on the next.
                    Ok(Err(_)) => return,
                    Err((extend, rows)) => extend(&mut stream, rows),
                }
            }
        };
        running.set_value(Some(tasks.spawn(work)));
    });
    Followed {
        held,
        refused,
        retry,
        asks,
        subject,
        answers,
    }
}

/// A list of sessions, which its holder asks to hold more rows of.
impl Subject for ListQuery {
    type Held = SessionList;
    type Stream = ListSubscription;
    type Push = ListPush;

    const EXTEND: Option<fn(&mut ListSubscription, PageRows)> = Some(ListSubscription::extend);

    fn settle_ms(&self, before: Option<&Self>) -> i32 {
        crate::listing::search_delay_ms(before, self)
    }

    fn resumed(&self, held: &SessionList) -> Self {
        ListQuery::resumed(self, held.rows().len())
    }

    async fn open(self, sessions: Sessions) -> Result<(SessionList, ListSubscription), Refusal> {
        let (page, stream) = sessions.subscribe_list(self.clone()).await?;
        Ok((SessionList::of(&self, page), stream))
    }

    async fn next(stream: &mut ListSubscription) -> Result<ListPush, Missed> {
        stream.recv().await
    }

    fn apply(_: &mut ListSubscription, held: &mut SessionList, push: ListPush) {
        held.apply(push);
    }
}

/// One of the frame's newest-first inventories. Maintain its dock positions in
/// the same turn as the rows, even if several pushes arrive between renders.
#[derive(Clone, Copy, PartialEq)]
pub struct Newest {
    pub presentation: Presentation,
    pub dock: WriteSignal<Dock>,
}

impl Newest {
    fn index(self, list: &SessionList, edit: ListEdit) {
        self.dock
            .maybe_update(|dock| dock.apply(self.presentation, list.rows(), edit));
    }
}

impl Subject for Newest {
    type Held = SessionList;
    type Stream = (ListSubscription, Self);
    type Push = ListPush;

    async fn open(self, sessions: Sessions) -> Result<(SessionList, Self::Stream), Refusal> {
        let mut query = List::newest().query.uncounted();
        query.filter = match self.presentation {
            Presentation::Workbench => SESSIONS.filter(),
            Presentation::Chat => CHATS.filter(),
        };
        let (list, stream) = query.open(sessions).await?;
        self.index(&list, ListEdit::Reset);
        Ok((list, (stream, self)))
    }

    async fn next((stream, _): &mut Self::Stream) -> Result<ListPush, Missed> {
        stream.recv().await
    }

    fn apply((stream, subject): &mut Self::Stream, held: &mut SessionList, push: ListPush) {
        let edit = stream.apply_newest(held, push);
        subject.index(held, edit);
    }
}

/// The configuration of one document the page's account runs its sessions with: of the
/// shared configuration, with the logins it keeps, and every other account's skills where
/// it shows them.
#[derive(Clone, PartialEq, Eq)]
pub struct Configuring(pub Named, pub TheirSkills);

/// The account's personal directories, independent of host visibility and sessions.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct SavedDirectories;

/// Recent model choices across all products and places.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Recent;

/// Every host the page's account lists.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct AllHosts;

/// The accounts the page's account may see: every one for an admin, its own for any other.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Accounts;

// These subjects take the connection's first answer as-is and fold each push
// with the same rule as any other client.
macro_rules! subject {
    ($name:ident $(($($arg:ident),+))? => $method:ident,
        $held:ty, $stream:ty, $push:ty, $apply:path) => {
        impl Subject for $name {
            type Held = $held;
            type Stream = $stream;
            type Push = $push;

            async fn open(self, sessions: Sessions) -> Result<(Self::Held, Self::Stream), Refusal> {
                $(let Self($($arg),+) = self;)?
                sessions.$method($($($arg),+)?).await
            }

            async fn next(stream: &mut Self::Stream) -> Result<Self::Push, Missed> {
                stream.recv().await
            }

            fn apply(_: &mut Self::Stream, held: &mut Self::Held, push: Self::Push) {
                $apply(held, push);
            }
        }
    };
}

subject!(
    Configuring(document, theirs) => subscribe_configuration,
    Configuration, ConfigurationSubscription, ConfigurationPush, Configuration::apply
);
subject!(
    SavedDirectories => subscribe_saved_workspaces,
    Vec<SavedWorkspace>, SavedWorkspacesSubscription, WorkspacePush, SavedWorkspace::apply
);
subject!(Recent => subscribe_recent, Vec<ModelChoice>, RecentSubscription, RecentPush, RecentPush::apply);
subject!(AllHosts => subscribe_hosts, Hosts, HostsSubscription, HostsPush, Hosts::apply);
subject!(
    Accounts => subscribe_accounts,
    Vec<AccountRecord>, AccountsSubscription, AccountsPush, accounts::apply
);

/// The draft and its defaults answer the same product and exact workspace. A change
/// of either, or of the connection, retires both reads together.
#[derive(Clone, PartialEq)]
pub struct Drafting {
    pub request: PreferencesFor,
    pub defaults: StoredValue<crate::draft::Defaults>,
    pub follow_defaults: Signal<bool>,
}

pub struct DraftStream {
    draft: DraftSubscription,
    selections: Option<SelectionSubscription>,
    subject: Drafting,
}

impl Drafting {
    fn show(&self, catalog: &mut DraftCatalog) {
        let follow = self.follow_defaults.get_untracked();
        self.defaults
            .write_value()
            .apply(&self.request, catalog, follow);
    }
}

impl Subject for Drafting {
    type Held = Result<DraftCatalog, Refusal>;
    type Stream = DraftStream;
    type Push = Option<Result<DraftCatalog, Refusal>>;

    async fn open(self, sessions: Sessions) -> Result<(Self::Held, Self::Stream), Refusal> {
        let draft = Draft {
            product: self.request.product.clone(),
            place: DraftPlace::from(&self.request.place),
            attendance: Attendance::Attended,
            blocked: ModeCapabilities::empty(),
        };
        let (opened, selected) = future::join(
            sessions.subscribe_draft(draft),
            sessions.subscribe_selection(self.request.clone()),
        )
        .await;
        let (mut catalog, draft) = opened?;
        let (last, selections) = selected
            .map(|(last, stream)| (last, Some(stream)))
            .unwrap_or_default();
        self.defaults.write_value().last = last;
        self.show(&mut catalog);
        let stream = DraftStream {
            draft,
            selections,
            subject: self,
        };
        Ok((Ok(catalog), stream))
    }

    async fn next(stream: &mut Self::Stream) -> Result<Self::Push, Missed> {
        while let Some(selections) = &mut stream.selections {
            let catalog = pin!(stream.draft.recv());
            let selection = pin!(selections.recv());
            match future::select(catalog, selection).await {
                Either::Left((catalog, _)) => return catalog.map(Some),
                Either::Right((last, _)) => {
                    stream.subject.defaults.write_value().last = last?;
                    if stream.subject.follow_defaults.get_untracked() {
                        return Ok(None);
                    }
                }
            }
        }
        stream.draft.recv().await.map(Some)
    }

    fn apply(stream: &mut Self::Stream, held: &mut Self::Held, push: Self::Push) {
        if let Some(fresh) = push {
            *held = fresh;
            if let Ok(catalog) = held {
                stream.subject.show(catalog);
            }
        } else if let Ok(catalog) = held {
            stream.subject.defaults.write_value().refresh(catalog);
        }
    }
}

/// The time the page's words of when are told at, in epoch milliseconds, which moves on
/// each second so that how long something has been going stays true. It draws again; it
/// asks the server nothing.
pub fn clock() -> Signal<i64> {
    let now = RwSignal::new(js_sys::Date::now() as i64);
    let tick = wasm_bindgen::closure::Closure::<dyn Fn()>::new(move || {
        now.try_set(js_sys::Date::now() as i64);
    });
    let window = web_sys::window().expect("the client runs in a window");
    let held = window.set_interval_with_callback_and_timeout_and_arguments_0(
        wasm_bindgen::JsCast::unchecked_ref(tick.as_ref()),
        1000,
    );
    let tick = StoredValue::new_local(tick);
    on_cleanup(move || {
        if let Ok(held) = held {
            window.clear_interval_with_handle(held);
        }
        tick.dispose();
    });
    now.into()
}

/// The clock a running time is told at, in epoch milliseconds: one timer for the page,
/// moving on each tenth of a second, the finest a running time shows, while anything reads
/// it, and stopped while nothing does. It draws again; it asks the server nothing.
#[derive(Clone, Copy)]
pub struct Running {
    now: RwSignal<i64>,
    /// How many read it, and the timer that moves it while any do.
    readers: StoredValue<Option<(usize, IntervalHandle)>, LocalStorage>,
}

impl Default for Running {
    fn default() -> Self {
        Self {
            now: RwSignal::new(js_sys::Date::now() as i64),
            readers: StoredValue::new_local(None),
        }
    }
}

impl Running {
    /// The time, moving for as long as the calling owner lives.
    pub fn now(self) -> Signal<i64> {
        let Self { now, readers } = self;
        let (count, timer) = readers.get_value().unwrap_or_else(|| {
            // A clock that was stopped is told the time before it is first read.
            now.set(js_sys::Date::now() as i64);
            let tick = move || now.set(js_sys::Date::now() as i64);
            let timer = set_interval_with_handle(tick, std::time::Duration::from_millis(100));
            (0, timer.expect("the client runs in a window"))
        });
        readers.set_value(Some((count + 1, timer)));
        on_cleanup(move || {
            let Some(Some((count, timer))) = readers.try_get_value() else {
                return;
            };
            if count == 1 {
                timer.clear();
            }
            readers.try_set_value((count > 1).then_some((count - 1, timer)));
        });
        now.into()
    }
}
