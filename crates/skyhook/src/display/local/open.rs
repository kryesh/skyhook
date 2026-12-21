//! The one owner of the sessions open in this process for a host: every move of one is
//! made under its one lock, and every task that moves one is its own.
//!
//! A session here is being opened or is live, and its viewers are counted with it, so a
//! viewer joining and the decision to close are made under the same lock: one either
//! joins an instance that stays live for it, or finds it closing and waits to open it
//! afresh. Why an instance closes is held once, beside it, and only ever raised, so
//! where reasons compete the greatest stands whichever came first; its viewers and its
//! keeper read that one value. Each live instance has one task, its keeper, which alone
//! closes it and lets go of it.
use super::{Host, Open, Setup, Viewer};
use crate::agent::SessionHandle;
use crate::session::{CoreState, SessionError, SessionStore};
use skyhook_display::identity::{HostName, SessionId};
use skyhook_display::session::{RuntimeEvent, SessionSummary};
use skyhook_display::{Closure, Entry, Held, PlaceKind, Refusal};
use std::collections::HashMap;
use std::collections::hash_map::Entry::{Occupied, Vacant};
use std::collections::hash_map::VacantEntry;
use std::sync::{Arc, Mutex};
use tokio::sync::watch;
use tokio_util::task::TaskTracker;

/// The sessions open in this process for one host, which every [`Sessions`] made over
/// them shares: a session open here is joined, whichever of them opens it again, and
/// every task that opens or closes one is the owner's, which [`stopped`] awaits.
///
/// [`Sessions`]: super::Sessions
/// [`stopped`]: Self::stopped
#[derive(Clone, Default)]
pub struct OpenSessions(Arc<Owner>);

#[derive(Default)]
struct Owner {
    state: Mutex<State>,
    tasks: TaskTracker,
}

#[derive(Default)]
struct State {
    here: HashMap<SessionId, Here>,
    /// One entry per [`Deleting`] kept: a session among them is not opened.
    deleting: Vec<SessionId>,
    stopped: Option<Closure>,
}

struct Here {
    /// Raised by whatever ends it, never lowered, and written under the owner's lock.
    ending: watch::Sender<Option<Closure>>,
    /// Told as it is published, and as it is let go of with how shutting it down went.
    moved: watch::Sender<Moved>,
    stage: Stage,
    /// Changed only by [`seat`](Self::seat), under the owner's lock, so viewers are told
    /// each count in the order it was made.
    viewers: u32,
}

type Moved = Option<Result<(), Refusal>>;

enum Stage {
    /// Being opened by the one opener holding its [`Claim`].
    Opening,
    Live(Arc<Open>),
}

pub(super) enum Entered {
    Joined(Viewer),
    Claimed(Claim),
    /// Being opened or closed: what moves once that is done, to ask again then.
    Busy(watch::Receiver<Moved>),
}

/// An opener's hold on a session it is opening: until it publishes the session or lets
/// go of this, whoever opens it waits.
pub(super) struct Claim {
    owner: OpenSessions,
    id: SessionId,
    ending: watch::Receiver<Option<Closure>>,
    /// The host asked to open it, told it is closed if this lets go of it unpublished.
    hosted: Option<(Arc<dyn Host>, HostName, PlaceKind)>,
}

/// A deletion of a session under way: the session is not opened here while this is
/// kept, which its host keeps until it no longer has a record of it.
pub struct Deleting {
    owner: OpenSessions,
    id: SessionId,
}

enum Decision {
    Close,
    /// Nobody views it: follow changes until it can unload.
    Follow,
    Wait,
}

pub(super) async fn moved(mut moved: watch::Receiver<Moved>) -> Moved {
    let _ = moved.changed().await;
    moved.borrow().clone()
}

pub(super) async fn shut(session: &SessionHandle) -> Result<(), Refusal> {
    let shut = session.shutdown().await;
    let _ = session.close().await;
    Ok(shut?)
}

impl Here {
    fn end(&self, closure: Closure) -> watch::Receiver<Moved> {
        self.ending.send_if_modified(|ending| match *ending {
            Some(held) if held >= closure => false,
            _ => {
                *ending = Some(closure);
                true
            }
        });
        if let Stage::Live(open) = &self.stage {
            open.woken.notify_one();
        }
        self.moved.subscribe()
    }

    fn ending(&self) -> Option<Closure> {
        *self.ending.borrow()
    }

    /// Count `viewers` of the live instance, telling them how many they are.
    fn seat(&mut self, viewers: u32) {
        self.viewers = viewers;
        if let Stage::Live(open) = &self.stage {
            (open.session.store()).post(RuntimeEvent::Viewers(viewers));
        }
    }
}

impl State {
    /// `open`, while its keeper has not let go of it.
    fn live(&mut self, open: &Arc<Open>) -> Option<&mut Here> {
        let here = self.here.get_mut(&open.facts.id)?;
        matches!(&here.stage, Stage::Live(live) if Arc::ptr_eq(live, open)).then_some(here)
    }

    /// The opening `claim` holds, while it is one: no claim reaches another's entry.
    fn opening(&mut self, claim: &Claim) -> Option<&mut Here> {
        let here = self.here.get_mut(&claim.id)?;
        let own = here.ending.subscribe().same_channel(&claim.ending);
        (own && matches!(here.stage, Stage::Opening)).then_some(here)
    }
}

impl OpenSessions {
    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.0.state.lock().unwrap()
    }

    pub(super) fn enter(&self, id: SessionId) -> Result<Entered, Refusal> {
        let mut state = self.state();
        let deleted = state.deleting.contains(&id).then_some(Closure::Deleted);
        if let Some(refused) = state.stopped.max(deleted) {
            return Err(Refusal::Closed(refused));
        }
        Ok(match state.here.entry(id) {
            Occupied(mut here) => match (here.get().ending(), &here.get().stage) {
                (None, Stage::Live(open)) => {
                    let open = open.clone();
                    let viewers = here.get().viewers + 1;
                    here.get_mut().seat(viewers);
                    Entered::Joined(Viewer::of(self.clone(), open, Entry::Joined))
                }
                _ => Entered::Busy(here.get().moved.subscribe()),
            },
            Vacant(vacant) => Entered::Claimed(self.pending(vacant)),
        })
    }

    /// A claim on the id of a session to create, taken before anything of the session
    /// exists, so whoever finds the session kept finds it held.
    pub(super) fn claim_new(&self) -> Result<Claim, Refusal> {
        let mut state = self.state();
        if let Some(stopped) = state.stopped {
            return Err(Refusal::Closed(stopped));
        }
        loop {
            let id = SessionId::generate().map_err(SessionError::from)?;
            if let Vacant(vacant) = state.here.entry(id) {
                return Ok(self.pending(vacant));
            }
        }
    }

    fn pending(&self, vacant: VacantEntry<'_, SessionId, Here>) -> Claim {
        let id = *vacant.key();
        let here = vacant.insert(Here {
            ending: watch::Sender::new(None),
            moved: watch::Sender::new(None),
            stage: Stage::Opening,
            viewers: 0,
        });
        Claim {
            owner: self.clone(),
            id,
            ending: here.ending.subscribe(),
            hosted: None,
        }
    }

    /// `work` begun as the owner's, unless nothing is opened here any more: what a
    /// stop awaits is never added to after it.
    pub(in crate::display) fn own<T: Send + 'static>(
        &self,
        work: impl Future<Output = T> + Send + 'static,
    ) -> Result<tokio::task::JoinHandle<T>, Refusal> {
        match self.state().stopped {
            Some(stopped) => Err(Refusal::Closed(stopped)),
            None => Ok(self.0.tasks.spawn(work)),
        }
    }

    /// `work` done as the owner's, whatever becomes of whoever awaits it.
    pub(in crate::display) async fn owned<T: Send + 'static>(
        &self,
        work: impl Future<Output = Result<T, Refusal>> + Send + 'static,
    ) -> Result<T, Refusal> {
        match self.own(work)?.await {
            Ok(done) => done,
            Err(error) => std::panic::resume_unwind(error.into_panic()),
        }
    }

    /// Whether the session `id` is open here, or being opened.
    pub fn holds(&self, id: SessionId) -> bool {
        self.state().here.contains_key(&id)
    }

    pub(super) fn live(&self, id: SessionId) -> Option<SessionHandle> {
        match &self.state().here.get(&id)?.stage {
            Stage::Live(open) => Some(open.session.clone()),
            Stage::Opening => None,
        }
    }

    /// Delete `session` here, whoever views it: an opening of it publishes nothing, and
    /// an instance of it closes, each viewer told it was deleted whatever else ends it.
    /// Returns once it is closed. Until what this returns is dropped, or this is
    /// dropped before it returns, every open of the session is refused as deleted.
    pub async fn delete(&self, session: SessionId) -> Deleting {
        let moving = {
            let mut state = self.state();
            state.deleting.push(session);
            state
                .here
                .get(&session)
                .map(|here| here.end(Closure::Deleted))
        };
        let deleting = Deleting {
            owner: self.clone(),
            id: session,
        };
        if let Some(moving) = moving {
            moved(moving).await;
        }
        deleting
    }

    /// End `session` for `closure` where it is here, as [`delete`](Self::delete) ends
    /// one, unless every session here is stopping, for the stop's reason. Whether it may
    /// be opened again is its host's to say: only a deletion keeps it from being opened
    /// here.
    pub fn end(&self, session: SessionId, closure: Closure) {
        let state = self.state();
        if let (None, Some(here)) = (state.stopped, state.here.get(&session)) {
            drop(here.end(closure));
        }
    }

    /// End every session here for `closure`, as [`delete`](Self::delete) ends one, and
    /// refuse every open with `closure` from here on. Each is ended as this is called;
    /// the future returned resolves once every instance is closed.
    pub fn stop(&self, closure: Closure) -> impl Future<Output = ()> + Send + use<> {
        let moving: Vec<_> = {
            let mut state = self.state();
            state.stopped = state.stopped.max(Some(closure));
            state.here.values().map(|here| here.end(closure)).collect()
        };
        async move {
            for moving in moving {
                moved(moving).await;
            }
        }
    }

    /// Wait for every task of the owner's, once nothing more is opened here.
    pub async fn stopped(&self) {
        self.0.tasks.close();
        self.0.tasks.wait().await;
    }

    fn leave(&self, open: &Arc<Open>) {
        let mut state = self.state();
        let Some(here) = state.live(open) else {
            return;
        };
        here.seat(here.viewers - 1);
        if here.viewers == 0 {
            open.woken.notify_one();
        }
    }

    pub(in crate::display) async fn stop_one(&self, open: &Arc<Open>) -> Result<(), Refusal> {
        let moving = self
            .state()
            .live(open)
            .map(|here| here.end(Closure::Stopped));
        match moving {
            Some(moving) => moved(moving).await.unwrap_or(Ok(())),
            None => Ok(()),
        }
    }

    /// Check for work only once the keeper follows changes, so a change that
    /// lets the session unload always wakes it.
    fn decide(&self, open: &Arc<Open>, following: bool) -> Decision {
        let mut state = self.state();
        let here = state
            .live(open)
            .expect("an instance's keeper alone lets go of it");
        match (here.ending(), here.viewers) {
            (Some(_), _) => Decision::Close,
            (None, 1..) => Decision::Wait,
            (None, 0) if following && open.session.store().read(CoreState::can_unload) => {
                here.end(Closure::Stopped);
                Decision::Close
            }
            (None, 0) => Decision::Follow,
        }
    }

    /// Let go of `open`, which shut down as `shut` says: its host is told it closed, then
    /// how it is listed closed, before it can be opened here again, which an opening's
    /// rows then follow.
    async fn release(&self, open: &Arc<Open>, shut: Result<(), Refusal>) {
        let id = open.facts.id;
        // Told as soon as it shut, as its journal's lock was let go: whoever saw that
        // may at once reuse what hosted it.
        open.host.closed(
            id,
            &open.facts.catalog.profile.host,
            open.facts.catalog.place,
        );
        let closed = open.closed().await;
        open.host.listed(id, closed, Held::Free);
        let here = self.state().here.remove(&id);
        let here = here.expect("an instance's keeper alone lets go of it");
        here.moved.send_replace(Some(shut));
    }
}

impl Drop for Deleting {
    fn drop(&mut self) {
        let mut state = self.owner.state();
        if let Some(at) = state.deleting.iter().position(|id| *id == self.id) {
            state.deleting.swap_remove(at);
        }
    }
}

impl Claim {
    pub(super) fn id(&self) -> SessionId {
        self.id
    }

    /// `host` is asked to open the session as `product`'s in a place of the kind `place`:
    /// whatever it registers then is let go of as the session closes, published or not.
    pub(super) fn hosted(&mut self, host: &Arc<dyn Host>, product: &HostName, place: PlaceKind) {
        self.hosted = Some((host.clone(), product.clone(), place));
    }

    pub(super) fn ending(&self) -> watch::Receiver<Option<Closure>> {
        self.ending.clone()
    }

    pub(super) async fn ended(&self) -> Closure {
        let mut ending = self.ending.clone();
        let ended = ending.wait_for(Option::is_some).await.ok();
        ended
            .and_then(|ended| *ended)
            .expect("an opening's claim alone lets go of it")
    }

    /// The host's answer, unless deleted. Only deletion can abandon a keep:
    /// it removes both the record and the files. It can also win during the
    /// host's last poll, before the first turn is handed to the root.
    pub(super) async fn keep(
        &self,
        keep: impl Future<Output = Result<(), Refusal>>,
    ) -> Option<Result<(), Refusal>> {
        let mut ending = self.ending();
        let deleted = |reason: &Option<Closure>| *reason == Some(Closure::Deleted);
        tokio::select! {
            biased;
            _ = ending.wait_for(deleted) => None,
            kept = keep => (!deleted(&self.ending.borrow())).then_some(kept),
        }
    }

    /// An instance already ended is never published. Unless deleted, a creation
    /// has been kept: give its opener the closed viewer rather than inviting it
    /// to send the same first message again.
    pub(super) async fn publish(
        &self,
        open: Arc<Open>,
        viewed: bool,
    ) -> Result<Option<Viewer>, Refusal> {
        if let Err(closure) = self.install(&open, viewed) {
            let _ = shut(&open.session).await;
            if closure == Closure::Deleted || matches!(open.setup, Setup::Reopened) {
                return Err(Refusal::Closed(closure));
            }
        }
        Ok(viewed.then(|| Viewer::of(self.owner.clone(), open, Entry::Launched)))
    }

    fn install(&self, open: &Arc<Open>, viewed: bool) -> Result<(), Closure> {
        let owner = &self.owner;
        let mut state = owner.state();
        let here = state.opening(self);
        let here = here.expect("an opening's claim alone lets go of it");
        if let Some(closure) = here.ending() {
            return Err(closure);
        }
        here.stage = Stage::Live(open.clone());
        here.seat(u32::from(viewed));
        here.moved.send_modify(|_| ());
        let keeper = keep(owner.clone(), open.clone(), open.session.store().listed());
        drop(owner.0.tasks.spawn(keeper));
        Ok(())
    }
}

impl Open {
    /// What it shows closed: as its journal leaves it, or, where that cannot be read, as
    /// it stands, closed. Either reflects every change it made, whether or not its host
    /// was told the change before.
    async fn closed(&self) -> SessionSummary {
        let (id, product) = (self.facts.id, &self.facts.catalog.profile.host);
        let read = SessionStore::summary(&self.sessions, id, product, self.schema).await;
        read.unwrap_or_else(|_| self.session.store().read(CoreState::summary).closed())
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        if self.owner.state().opening(self).is_none() {
            return;
        }
        // Told before it can be opened here again, and outside the owner's lock, as its
        // keeper tells it.
        if let Some((host, product, place)) = &self.hosted {
            host.closed(self.id, product, *place);
        }
        self.owner.state().here.remove(&self.id);
    }
}

/// Keep `open` until it closes, viewed or not, telling its host each of its rows in
/// order: as it opened, each `listed` brings, and as it closed. Only this tells them, so
/// none follows the row it closed with; a change not yet told as it closes is told by
/// that row alone.
async fn keep(owner: OpenSessions, open: Arc<Open>, mut listed: watch::Receiver<SessionSummary>) {
    let store = open.session.store().clone();
    // Updates only wake the keeper. Read agent queues and the jobs' private
    // mailboxes together from the core, even if the updates lag behind.
    let mut followed = None;
    let mut listing = true;
    let tell = |summary| (open.host).listed(open.facts.id, summary, Held::Here);
    // The prompt is told as it first stands and as it changes; a change made just before
    // the close is told once the loop ends.
    let mut prompt = None;
    let mut prompted = || {
        let now = store.read(CoreState::prompt);
        if now != prompt {
            prompt.clone_from(&now);
            if let Some(now) = now {
                open.host.prompted(open.facts.id, now);
            }
        }
    };
    // Followed from before this is read, so no change after it goes untold.
    tell(store.read(CoreState::summary));
    prompted();
    loop {
        let woken = open.woken.notified();
        match owner.decide(&open, followed.is_some()) {
            Decision::Close => break,
            Decision::Follow if followed.is_none() => {
                followed = Some(store.published());
                continue;
            }
            Decision::Follow => {}
            Decision::Wait => followed = None,
        }
        let following = async {
            match &mut followed {
                Some(updates) => updates.recv().await,
                _ => std::future::pending().await,
            }
        };
        tokio::select! {
            () = woken => {}
            changed = listed.changed(), if listing => match changed {
                Ok(()) => {
                    // Out of the watch before it is told: a host's telling holds no lock
                    // the session's changes wait on.
                    let row = listed.borrow_and_update().clone();
                    tell(row);
                    prompted();
                }
                Err(_) => listing = false,
            },
            _ = following => {}
        }
    }
    prompted();
    let shut = shut(&open.session).await;
    owner.release(&open, shut).await;
}

impl Viewer {
    /// A viewer of `open`, already counted if the instance is live.
    fn of(owner: OpenSessions, open: Arc<Open>, entry: Entry) -> Self {
        let saves = Default::default();
        Self(Arc::new(super::Seat {
            owner,
            open,
            entry,
            saves,
            editor: Default::default(),
        }))
    }
}

impl Drop for super::Seat {
    fn drop(&mut self) {
        if let Some(editor) = self.editor.take() {
            self.open.session.leave_edits(editor);
        }
        self.owner.leave(&self.open);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A claim lets go only of its own opening: one whose opening went, as what it
    /// published closed, leaves alone the opening another opener then claimed.
    #[test]
    fn an_old_claim_leaves_a_new_opening_alone() {
        let open = OpenSessions::default();
        let old = open.claim_new().unwrap();
        let id = old.id();
        // What the old claim published was let go of, as its keeper lets go of it.
        open.state().here.remove(&id);
        let Ok(Entered::Claimed(new)) = open.enter(id) else {
            panic!("a session nothing holds here is claimed")
        };
        drop(old);
        assert!(open.state().opening(&new).is_some());
    }

    /// Its viewers are told how many the session has as each joins and leaves.
    #[tokio::test]
    async fn viewers_are_told_how_many_they_are() {
        use crate::display::local::tests::{new, sessions};
        use crate::display::ops::prompts::tests::next;
        use skyhook_display::{Attendance::Attended, Opening};
        let root = tempfile::tempdir().unwrap();
        let sessions = sessions(root.path());
        let first = new(&sessions).await;
        let observed = first.observe().await.unwrap();
        assert_eq!(observed.snapshot.views.viewers, 1);
        let mut updates = observed.updates;
        let joining = sessions.open(Opening::resume(first.facts().id, Attended));
        let second = crate::tests::bounded(joining).await.unwrap();
        let count = |event| match event {
            RuntimeEvent::Viewers(viewers) => Some(viewers),
            _ => None,
        };
        assert_eq!(next(&mut updates, count).await, 2);
        drop(second);
        assert_eq!(next(&mut updates, count).await, 1);
        first.session().shutdown().await.unwrap();
    }
}
