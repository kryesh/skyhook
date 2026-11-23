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
use super::{Host, Open, Viewer};
use crate::agent::SessionHandle;
use crate::session::{Observation, SessionError};
use skyhook_display::identity::{HostName, SessionId};
use skyhook_display::session::{ObservationSnapshot, ObservedActivity};
use skyhook_display::{Closure, Entry, PlaceKind, Refusal};
use std::collections::HashMap;
use std::collections::hash_map::Entry::{Occupied, Vacant};
use std::collections::hash_map::VacantEntry;
use std::sync::{Arc, Mutex};
use tokio::sync::{broadcast::error::RecvError, watch};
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
    viewers: usize,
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
    /// Nobody views it and it may close once nothing of it runs: follow its work.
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
                    here.get_mut().viewers += 1;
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
    pub(super) fn holds(&self, id: SessionId) -> bool {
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
        here.viewers -= 1;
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

    /// What `open`'s keeper does next, as the instance is and as `observed` shows its
    /// work: committing it to closing once nobody views it and nothing of it runs.
    fn decide(&self, open: &Arc<Open>, observed: Option<&ObservationSnapshot>) -> Decision {
        let mut state = self.state();
        let here = state
            .live(open)
            .expect("an instance's keeper alone lets go of it");
        match (here.ending(), here.viewers, observed) {
            (Some(_), ..) => Decision::Close,
            (None, 1.., _) => Decision::Wait,
            (None, 0, Some(observed)) if unloads(observed) || !open.session.phase().runs() => {
                here.end(Closure::Stopped);
                Decision::Close
            }
            (None, 0, _) => Decision::Follow,
        }
    }

    fn release(&self, open: &Arc<Open>, shut: Result<(), Refusal>) {
        let id = open.facts.id;
        open.host
            .closed(id, &open.facts.catalog.profile.host, open.place);
        let here = self.state().here.remove(&id);
        let here = here.expect("an instance's keeper alone lets go of it");
        open.host.listed();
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

    pub(super) fn publish(&self, open: Arc<Open>, viewed: bool) -> Result<Option<Viewer>, Closure> {
        let owner = &self.owner;
        let mut state = owner.state();
        let here = state.opening(self);
        let here = here.expect("an opening's claim alone lets go of it");
        if let Some(closure) = here.ending() {
            return Err(closure);
        }
        here.stage = Stage::Live(open.clone());
        here.viewers = usize::from(viewed);
        here.moved.send_modify(|_| ());
        drop(owner.0.tasks.spawn(keep(owner.clone(), open.clone())));
        drop(state);
        open.host.listed();
        Ok(viewed.then(|| Viewer::of(owner.clone(), open, Entry::Launched)))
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

async fn keep(owner: OpenSessions, open: Arc<Open>) {
    let store = open.session.store().clone();
    // The session's work, followed while nobody views it: it closes once nothing of it
    // runs.
    let mut followed: Option<Observation> = None;
    let mut publishing = true;
    // What a list row of it shows, told its host as it changes, viewed or not.
    let mut listed = store.listed();
    let mut listing = true;
    loop {
        let woken = open.woken.notified();
        match owner.decide(&open, followed.as_ref().map(|followed| &followed.snapshot)) {
            Decision::Close => break,
            Decision::Follow if followed.is_none() => {
                followed = Some(store.observe());
                publishing = true;
                continue;
            }
            Decision::Follow => {}
            Decision::Wait => followed = None,
        }
        let following = async {
            match &mut followed {
                Some(observed) if publishing => Some(observed.updates.recv().await),
                _ => std::future::pending().await,
            }
        };
        tokio::select! {
            () = woken => {}
            changed = listed.changed(), if listing => match changed {
                Ok(()) => open.host.listed(),
                Err(_) => listing = false,
            },
            Some(update) = following => {
                let observed = followed.as_mut().expect("followed while its updates are");
                match update {
                    Ok(update) => drop(observed.snapshot.apply(update)),
                    Err(RecvError::Lagged(_)) => *observed = store.observe(),
                    Err(RecvError::Closed) => publishing = false,
                }
            }
        }
    }
    let shut = shut(&open.session).await;
    owner.release(&open, shut);
}

/// Whether a session nobody views may be let go: nothing of it runs, and no stop
/// holds prompts queued for its root, which would be lost with it.
fn unloads(snapshot: &ObservationSnapshot) -> bool {
    let holds = snapshot.activity.values().any(ObservedActivity::holds);
    settled_work(snapshot) && !holds
}

fn settled_work(snapshot: &ObservationSnapshot) -> bool {
    let busy = snapshot
        .activity
        .values()
        .any(|activity| activity.state.is_busy());
    !busy && !snapshot.open_jobs()
}

impl Viewer {
    /// A viewer of `open`, already counted among its viewers.
    fn of(owner: OpenSessions, open: Arc<Open>, entry: Entry) -> Self {
        Self(Arc::new(super::Seat { owner, open, entry }))
    }
}

impl Drop for super::Seat {
    fn drop(&mut self) {
        self.owner.leave(&self.open);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use skyhook_display::session::{AgentActivity, ObservedActivity, TurnFailure};

    /// A session nobody views is let go once nothing of it runs, its root's turn
    /// included, unless a stop holds prompts queued for its root: those would be lost
    /// with it.
    #[test]
    fn a_session_nobody_views_is_let_go_once_nothing_of_it_runs_or_is_held() {
        let root = skyhook_display::identity::AgentId::root(SessionId::from_bytes([3; 16]));
        let stopped = AgentActivity::Stopped(TurnFailure::Interrupted);
        let unloads = |state, queued| {
            let mut snapshot = ObservationSnapshot::default();
            let activity = ObservedActivity {
                state,
                since: 0,
                queued,
                held: true,
            };
            snapshot.activity.insert(root.clone(), activity);
            unloads(&snapshot)
        };
        let row = skyhook_display::session::QueuedRow {
            id: skyhook_display::agent::RowId(1),
            text: "held".into(),
            attachments: 0,
            model: None,
            mode: None,
            claimed: false,
        };
        assert!(!unloads(stopped.clone(), vec![row]));
        assert!(!unloads(AgentActivity::Working, Vec::new()));
        assert!(unloads(stopped, Vec::new()));
    }
}
