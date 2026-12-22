//! Every open session: one `App` each, one of them on screen.
use super::app::{App, HostRequest, PreparedObservation, SlotKey, Stage, Work};
use skyhook::display::{DraftSubscription, Sessions, Viewer};
use skyhook_display::identity::SessionId;
use skyhook_display::{Attendance, DraftCatalog, Missed, Opening, Refusal, Update};

use crate::tether::Rooting;
use tokio::sync::mpsc;

/// Observation events reduced together before one projection rebuild.
const OBSERVATION_BURST: usize = 255;

struct Slot {
    key: SlotKey,
    app: App,
    work: mpsc::UnboundedReceiver<Work>,
}
pub enum SlotEvent {
    Update(Result<Update, Missed>),
    Work(Work),
}
impl Slot {
    async fn next(&mut self) -> SlotEvent {
        tokio::select! {
            update = self.app.recv_observation() => SlotEvent::Update(update),
            Some(work) = self.work.recv() => SlotEvent::Work(work),
        }
    }
}

async fn next_slot(slots: &mut [Slot], turn: usize) -> (usize, SlotEvent) {
    if let [slot] = slots {
        return (0, slot.next().await);
    }
    let mut pending: Vec<_> = slots
        .iter_mut()
        .enumerate()
        .map(|(index, slot)| Box::pin(async move { (index, slot.next().await) }))
        .collect();
    let first = turn % pending.len();
    pending.rotate_left(first);
    futures_util::future::select_all(pending).await.0
}

/// A saved session opened in the background.
pub struct Opened {
    id: SessionId,
    /// The slot that asked, and its composer revision then: focus follows only an idle user.
    from: (SlotKey, u64),
    result: Result<PreparedObservation, Refusal>,
}
pub enum HostEvent {
    Slot(usize, SlotEvent),
    Opened(Box<Opened>),
    Preferences,
    /// The drafts' catalog is this now, as what new sessions launch from changed.
    Drafted(Box<Result<DraftCatalog, Refusal>>),
}

pub struct Host {
    /// What a new draft and a saved session open from.
    process: Sessions,
    slots: Vec<Slot>,
    active: usize,
    next_key: SlotKey,
    /// Rotates the first slot polled, so a streaming session cannot starve the rest.
    turn: usize,
    quitting: bool,
    /// Peers are summarized on each tick, or at once when the slots change.
    peers_due: bool,
    opening: Vec<SessionId>,
    /// Sessions asked for while a slot here is still closing them, with whom they were
    /// asked from: each is opened once that slot has let go of it.
    closing: Vec<(SessionId, (SlotKey, u64))>,
    opened_tx: mpsc::UnboundedSender<Opened>,
    opened: mpsc::UnboundedReceiver<Opened>,
    /// What keeps the drafts' catalog as what new sessions launch from changes, until it
    /// ends.
    drafting: Option<DraftSubscription>,
    preferences: tokio::sync::watch::Receiver<skyhook_display::Preferences>,
    /// Where the sessions the terminal opens are rooted.
    rooting: Rooting,
}

/// The drafts' catalog `drafting` next yields, never once it has ended.
async fn redrafted(drafting: &mut Option<DraftSubscription>) -> Result<DraftCatalog, Refusal> {
    let Some(subscription) = drafting else {
        return std::future::pending().await;
    };
    match subscription.recv().await {
        Ok(drafted) => drafted,
        Err(_) => {
            *drafting = None;
            std::future::pending().await
        }
    }
}

/// Run `open` off the event loop and hand what it opened to `deliver`; a session
/// `deliver` hands back, as nobody received it, is left as the terminal quits it, its
/// sessions rooted as `rooting` says.
pub fn open_in_background<T: Send + 'static>(
    open: impl Future<Output = Result<T, Refusal>> + Send + 'static,
    rooting: Rooting,
    deliver: impl FnOnce(Result<T, Refusal>) -> Option<Viewer> + Send + 'static,
) {
    tokio::spawn(async move {
        if let Some(unreceived) = deliver(open.await) {
            let _ = crate::leave(&unreceived, &rooting).await;
        }
    });
}

impl Host {
    pub fn new(app: App, work: mpsc::UnboundedReceiver<Work>) -> Self {
        let (opened_tx, opened) = mpsc::unbounded_channel();
        let mut host = Self {
            drafting: app.drafts_following(),
            preferences: app.prefs.saved.subscribe(),
            rooting: app.rooting().clone(),
            process: app.sessions.clone(),
            slots: Vec::new(),
            active: 0,
            next_key: SlotKey::default(),
            turn: 0,
            quitting: false,
            peers_due: true,
            opening: Vec::new(),
            closing: Vec::new(),
            opened_tx,
            opened,
        };
        host.push(app, work);
        host
    }
    fn key(&self) -> SlotKey {
        self.slots[self.active].key
    }
    pub fn app(&mut self) -> &mut App {
        &mut self.slots[self.active].app
    }
    pub fn tick(&mut self) {
        self.slots.iter_mut().for_each(|slot| slot.app.tick());
        self.peers_due = true;
    }
    pub fn quit(&mut self) {
        self.quitting = true;
        self.slots.iter_mut().for_each(|slot| slot.app.quit());
    }
    pub fn quitting(&self) -> bool {
        self.quitting
    }
    /// Let every session finish stopping, with nothing left to draw or read input for.
    pub async fn wind_down(&mut self) {
        while self.settle() {
            let event = self.next().await;
            self.handle(event).await;
        }
    }
    /// Returns the new slot's index.
    fn push(&mut self, app: App, work: mpsc::UnboundedReceiver<Work>) -> usize {
        self.next_key = self.next_key.next();
        self.peers_due = true;
        self.slots.push(Slot {
            key: self.next_key,
            app,
            work,
        });
        self.slots.len() - 1
    }
    /// A draft beside the current session, brought forward.
    fn draft(&mut self) {
        let (tx, work) = mpsc::unbounded_channel();
        let sessions = self.process.clone();
        let app = self.app().sibling(None, sessions, tx);
        let index = self.push(app, work);
        self.activate(index);
    }
    /// A draft a new one replaces rather than joins.
    fn replaceable(&self, index: usize) -> bool {
        let slot = &self.slots[index];
        slot.app.untouched()
    }
    fn activate(&mut self, index: usize) {
        let previous = self.active;
        self.active = index;
        self.peers_due = true;
        if previous != index && previous < self.slots.len() {
            let replaceable = self.replaceable(previous);
            let left = &mut self.slots[previous].app;
            // Its viewer goes with it: a settled session unloads once nobody views it.
            if replaceable || left.settled() && !left.stopping() {
                self.slots.remove(previous);
                self.active -= usize::from(previous < index);
            } else {
                // A session out of view keeps only its summary.
                left.release();
            }
        }
        self.app().dirty = true;
    }

    pub async fn next(&mut self) -> HostEvent {
        let Self {
            slots,
            opened,
            turn,
            drafting,
            preferences,
            ..
        } = self;
        *turn = turn.wrapping_add(1);
        tokio::select! {
            (index, event) = next_slot(slots, *turn) => HostEvent::Slot(index, event),
            Some(opened) = opened.recv() => HostEvent::Opened(Box::new(opened)),
            Ok(()) = preferences.changed() => HostEvent::Preferences,
            drafted = redrafted(drafting) => HostEvent::Drafted(Box::new(drafted)),
        }
    }
    pub async fn handle(&mut self, event: HostEvent) {
        match event {
            HostEvent::Slot(index, event) => {
                let app = &mut self.slots[index].app;
                match event {
                    SlotEvent::Update(Ok(update)) => {
                        let mut records = app.observe(update);
                        for _ in 0..OBSERVATION_BURST {
                            match app.try_recv_observation() {
                                Ok(Some(update)) => records |= app.observe(update),
                                Ok(None) => break,
                                Err(missed) => {
                                    app.missed(missed);
                                    break;
                                }
                            }
                        }
                        app.observed(records);
                    }
                    SlotEvent::Update(Err(missed)) => app.missed(missed),
                    SlotEvent::Work(work) => {
                        let drafted = matches!(work, Work::Drafted(_));
                        app.work(work);
                        if drafted {
                            self.redrafted();
                        }
                    }
                }
            }
            HostEvent::Preferences => self.redrafted(),
            HostEvent::Opened(opened) => self.opened(*opened).await,
            HostEvent::Drafted(drafted) => {
                self.app().drafted(*drafted);
                self.redrafted();
            }
        }
    }
    /// The drafts' catalog was asked again: every draft here reads it.
    fn redrafted(&mut self) {
        for slot in &mut self.slots {
            slot.app.redrafted();
        }
    }
    async fn opened(&mut self, opened: Opened) {
        let Opened {
            id,
            from: (key, revision),
            result,
        } = opened;
        self.opening.retain(|opening| *opening != id);
        match result {
            Ok(observation) if self.quitting => {
                let _ = crate::leave(observation.viewer(), self.app().rooting()).await;
            }
            Ok(observation) => {
                let (tx, work) = mpsc::unbounded_channel();
                let sessions = self.process.clone();
                let mut app = self.app().sibling(Some(observation), sessions, tx);
                let idle = self.key() == key && self.app().editor.revision() == revision;
                if !idle {
                    // Opened out of view, it keeps only its summary.
                    app.release();
                }
                let index = self.push(app, work);
                if idle {
                    self.activate(index);
                } else {
                    self.app().toast("Session opened");
                }
            }
            // Only the toast: the session on screen is not what failed to open.
            Err(Refusal::AlreadyOpen(_)) => {
                let name = self.app().catalog().profile.display_name.clone();
                self.app()
                    .toast(format!("Session is open in another {name} instance"));
            }
            Err(error) => self.app().local_notice(error.to_string()),
        }
    }
    /// Apply what the last event asked for. Returns false once nothing is left open.
    pub fn settle(&mut self) -> bool {
        match self.app().host.take() {
            Some(HostRequest::New) if !self.replaceable(self.active) => self.draft(),
            Some(HostRequest::Activate(key))
                if let Some(index) = (self.slots.iter())
                    .position(|slot| slot.key == key && !slot.app.stopping()) =>
            {
                self.activate(index);
            }
            Some(HostRequest::New | HostRequest::Activate(_)) | None => {}
            Some(HostRequest::Open(id)) => self.open(id),
            Some(HostRequest::Quit) => self.quit(),
        }
        if !self.quitting
            && self.app().stage == Stage::Stopped
            && self.slots.iter().all(|slot| slot.app.stopping())
        {
            // Closing the last session leaves a fresh draft, not an empty screen.
            self.draft();
        }
        let (active, open) = (self.key(), self.slots.len());
        self.slots.retain(|slot| slot.app.stage != Stage::Stopped);
        let held = |id| self.slots.iter().any(|slot| slot.app.holds(id));
        let (held, released) = std::mem::take(&mut self.closing)
            .into_iter()
            .partition(|(id, _)| held(*id));
        self.closing = held;
        for (id, from) in released {
            self.start(id, from);
        }
        if self.slots.is_empty() {
            return false;
        }
        self.peers_due |= self.slots.len() != open;
        match self.slots.iter().position(|slot| slot.key == active) {
            Some(index) => self.active = index,
            None => {
                let live = self.slots.iter().position(|slot| !slot.app.stopping());
                self.active = live.unwrap_or_default();
                self.app().dirty = true;
            }
        }
        if std::mem::take(&mut self.peers_due) {
            let current = self.key();
            let peers = self.slots.iter_mut().filter(|slot| !slot.app.stopping());
            let peers: Vec<_> = peers
                .map(|slot| slot.app.peer(slot.key, slot.key == current))
                .collect();
            let app = self.app();
            if app.peers != peers {
                app.peers = peers;
                app.dirty = true;
            }
        }
        true
    }
    /// Bring the session `id` forward, opening it unless a slot holds it. One a slot
    /// is closing is opened afresh once that slot has let go of it.
    fn open(&mut self, id: SessionId) {
        let shows = |slot: &Slot| slot.app.holds(id) && !slot.app.stopping();
        if let Some(index) = self.slots.iter().position(shows) {
            return self.activate(index);
        }
        self.app().toast("Opening session…");
        if self.opening.contains(&id) {
            return;
        }
        let from = (self.key(), self.app().editor.revision());
        self.opening.push(id);
        match self.slots.iter().any(|slot| slot.app.holds(id)) {
            true => self.closing.push((id, from)),
            false => self.start(id, from),
        }
    }
    fn start(&mut self, id: SessionId, from: (SlotKey, u64)) {
        let sessions = self.process.clone();
        let opened = self.opened_tx.clone();
        open_in_background(
            async move {
                let opening = Opening::resume(id, Attendance::Attended);
                PreparedObservation::open(&sessions, opening, None).await
            },
            self.rooting.clone(),
            move |result| {
                let opened = opened.send(Opened { id, from, result });
                match opened {
                    Err(mpsc::error::SendError(Opened {
                        result: Ok(observation),
                        ..
                    })) => Some(observation.viewer().clone()),
                    _ => None,
                }
            },
        );
    }
    /// Quit every session still held, then the ones still being opened, and last stop
    /// whatever this process still has open, a session it left among them; one waiting
    /// for a slot here to let go of its session is not opened.
    pub async fn close(mut self) -> Result<(), Refusal> {
        let mut result = Ok(());
        for (id, _) in std::mem::take(&mut self.closing) {
            self.opening.retain(|opening| *opening != id);
        }
        for mut slot in std::mem::take(&mut self.slots) {
            slot.work.close();
            while let Ok(work) = slot.work.try_recv() {
                if let Work::Started { result: Ok(viewer) } = work {
                    let _ = crate::leave(&viewer, slot.app.rooting()).await;
                }
            }
            slot.app.flushed().await;
            if let Some(viewer) = slot.app.viewer()
                && let Err(error) = crate::leave(viewer, slot.app.rooting()).await
            {
                result = Err(error);
            }
        }
        while !self.opening.is_empty()
            && let Some(opened) = self.opened.recv().await
        {
            self.opening.retain(|opening| *opening != opened.id);
            if let Ok(observation) = opened.result {
                let _ = crate::leave(observation.viewer(), &self.rooting).await;
            }
        }
        self.process.close().await;
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::app::tests::{draft_fixture, sessions_directory, shut_down, shutdown};
    use crate::tui::{commands::Command, editor::TextField};
    use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
    use skyhook::session::SessionStore;
    use skyhook_display::Attendance::Attended;

    async fn host() -> (tempfile::TempDir, Host) {
        let (root, draft) = draft_fixture().await;
        let (tx, work) = mpsc::unbounded_channel();
        let app = draft.sibling(None, draft.sessions.clone(), tx);
        (root, Host::new(app, work))
    }
    #[tokio::test]
    async fn ready_slots_take_turns() {
        let (_root, mut host) = host().await;
        let ready = |app: &App| app.tx.send(Work::Done { result: Ok(()) }).unwrap();
        ready(host.app());
        let next = async |host: &mut Host| {
            let HostEvent::Slot(index, SlotEvent::Work(Work::Done { .. })) =
                crate::tests::bounded(host.next()).await
            else {
                panic!("expected work")
            };
            index
        };
        assert_eq!(next(&mut host).await, 0);
        host.app().editor.insert("keep this draft");
        host.draft();
        for slot in &host.slots {
            for _ in 0..4 {
                ready(&slot.app);
            }
        }
        for _ in 0..2 {
            assert_ne!(next(&mut host).await, next(&mut host).await);
        }
    }

    async fn saved(host: &mut Host) -> SessionId {
        let viewer = host.app().create().await;
        shutdown(&viewer).await;
        viewer.facts().id
    }
    /// Pump events until `done`; false when the host closed first.
    async fn drive(host: &mut Host, done: impl Fn(&Host) -> bool) -> bool {
        crate::tests::bounded(async {
            while host.settle() {
                if done(host) {
                    return true;
                }
                let event = host.next().await;
                host.handle(event).await;
            }
            false
        })
        .await
    }
    fn live(host: &Host, id: SessionId) -> bool {
        host.slots.iter().any(|s| s.app.session_id() == Some(id))
    }
    /// Open `id` as a user would.
    async fn open(host: &mut Host, id: SessionId) {
        host.app().host = Some(HostRequest::Open(id));
        assert!(drive(host, |host| live(host, id)).await);
    }
    fn sessions(host: &Host) -> Vec<Option<SessionId>> {
        host.slots.iter().map(|s| s.app.session_id()).collect()
    }
    /// Choose `id` from the session switcher, which must show it locked.
    async fn choose_locked(host: &mut Host, id: SessionId) {
        use crate::tui::app::{MenuKind, SavedStatus, SessionRef};
        host.app().command(Command::Sessions);
        let slot = &mut host.slots[host.active];
        let row = SessionRef::Saved(id, SavedStatus::Locked);
        let row = crate::tests::bounded(async {
            loop {
                let work = slot.work.recv().await.expect("work channel open");
                slot.app.work(work);
                if let Some(MenuKind::Sessions(items)) =
                    slot.app.menu.as_ref().map(|menu| &menu.kind)
                    && !items.is_empty()
                {
                    break items.iter().position(|item| item.value == row);
                }
            }
        })
        .await;
        slot.app
            .menu
            .as_mut()
            .unwrap()
            .select(row.expect("a locked row"));
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        slot.app.event(Event::Key(enter));
    }

    /// A resume that names a model runs the session on it from the start: the
    /// switch is made before anything runs, not left for the next message.
    #[tokio::test]
    async fn a_resume_naming_a_model_switches_to_it_up_front() {
        use crate::{tests::models, tui::app::tests::sessions_of};
        let (root, host) = host().await;
        let yaml = models(&["second"]);
        let product = skyhook::product::Skyhook;
        let sessions = sessions_of(&product, root.path(), &yaml).await;
        let new = crate::tui::app::tests::new_session(&sessions).await;
        let created = PreparedObservation::open(&sessions, new, None);
        let created = created.await.unwrap();
        let session = created.viewer().facts().id;
        shutdown(created.viewer()).await;
        drop(created);
        let second: skyhook_display::config::delegation::ModelChoice = "test/second"
            .parse::<skyhook_display::provider::model::ModelRef>()
            .unwrap()
            .into();
        let resume = Opening::resume(session, Attended);
        let prepared = PreparedObservation::open(&sessions, resume, Some(second.clone()));
        let prepared = prepared.await.unwrap();
        let (tx, _) = mpsc::unbounded_channel();
        let app = host.slots[0].app.sibling(Some(prepared), sessions, tx);
        assert!(app.snapshot.phase.runs());
        assert_eq!(app.choice, Some(second));
        shut_down(&app).await;
    }

    /// Switching away keeps a session only while there is something to come back
    /// to; one left settled unloads, freeing its lock for the saved list.
    #[tokio::test]
    async fn switching_away_keeps_only_unsettled_sessions() {
        let (_root, mut host) = host().await;
        let sessions_root = sessions_directory(host.app());
        let (first, second) = (saved(&mut host).await, saved(&mut host).await);
        open(&mut host, first).await;
        // The untouched draft made way.
        assert_eq!(sessions(&host), [Some(first)]);
        // An unsent draft keeps a session open beside the next.
        host.app().editor.set("unsent".into());
        open(&mut host, second).await;
        assert_eq!(sessions(&host), [Some(first), Some(second)]);
        assert_eq!(host.app().session_id(), Some(second));
        assert_eq!(host.app().peers.len(), 2);
        // Opening a live session again only brings it forward, and the settled one
        // left behind unloads.
        host.app().host = Some(HostRequest::Open(first));
        host.settle();
        assert_eq!(host.app().session_id(), Some(first));
        assert_eq!(sessions(&host), [Some(first)]);
        crate::tests::bounded(async {
            while SessionStore::is_open(&sessions_root, second).await.unwrap() {
                tokio::task::yield_now().await;
            }
        })
        .await;

        host.app().command(Command::New);
        assert!(drive(&mut host, |host| host.slots.len() == 2).await);
        assert!(host.app().untouched());
        host.app().command(Command::New);
        host.settle();
        assert_eq!(host.slots.len(), 2, "an untouched draft is reused");
        let key = host.slots[0].key;
        host.app().host = Some(HostRequest::Activate(key));
        host.settle();
        assert_eq!(sessions(&host), [Some(first)]);

        host.app().command(Command::Close);
        assert!(drive(&mut host, |host| sessions(host) == [None]).await);
        // Closing released the session: it can be opened again.
        open(&mut host, first).await;

        host.app().command(Command::Exit);
        assert!(!drive(&mut host, |_| false).await);
        assert!(host.slots.is_empty());
        host.close().await.unwrap();
    }

    /// A session being closed is gone as far as switching goes: choosing it again,
    /// though the switcher shows it locked meanwhile, opens it afresh once the
    /// closing slot lets go of it.
    #[tokio::test]
    async fn a_closing_session_is_reopened_not_brought_back() {
        let (_root, mut host) = host().await;
        let (first, second) = (saved(&mut host).await, saved(&mut host).await);
        open(&mut host, first).await;
        host.app().editor.set("unsent".into());
        open(&mut host, second).await;
        let closing = host.key();
        // Held at its first step, the closing slot's shutdown keeps the lock.
        let release = crate::tui::app::tests::hold_line(host.app());
        host.app().command(Command::Close);
        host.app().host = Some(HostRequest::Open(first));
        host.settle();
        assert!(host.slots[1].app.stopping());
        assert_eq!(host.app().peers.len(), 1);
        host.app().host = Some(HostRequest::Activate(closing));
        host.settle();
        assert_eq!(host.app().session_id(), Some(first));
        // Still locked, it is listed as such; choosing it waits.
        choose_locked(&mut host, second).await;
        host.settle();
        assert_eq!(host.app().session_id(), Some(first));
        release.send(()).unwrap();

        let reopened = |host: &Host| host.slots[host.active].app.session_id() == Some(second);
        assert!(drive(&mut host, reopened).await);
        assert_ne!(host.key(), closing);
        assert_eq!(sessions(&host), [Some(first), Some(second)]);
        host.quit();
        assert!(host.quitting());
        crate::tests::bounded(host.wind_down()).await;
        host.close().await.unwrap();
    }

    /// Reopening waits the same when the closing slot sits before the active one, so
    /// removing it shifts the active slot's place.
    #[tokio::test]
    async fn a_closing_session_before_the_active_one_is_reopened() {
        let (_root, mut host) = host().await;
        let (first, second) = (saved(&mut host).await, saved(&mut host).await);
        open(&mut host, first).await;
        host.app().editor.set("unsent".into());
        open(&mut host, second).await;
        host.app().editor.set("unsent".into());
        host.app().host = Some(HostRequest::Activate(host.slots[0].key));
        host.settle();
        host.app().command(Command::Close);
        host.app().host = Some(HostRequest::Activate(host.slots[1].key));
        host.settle();
        assert!(host.slots[0].app.stopping() && host.active == 1);
        host.app().host = Some(HostRequest::Open(first));
        host.settle();

        let reopened = |host: &Host| host.slots[host.active].app.session_id() == Some(first);
        assert!(drive(&mut host, reopened).await);
        assert_eq!(sessions(&host), [Some(second), Some(first)]);
        host.quit();
        assert!(host.quitting());
        crate::tests::bounded(host.wind_down()).await;
        host.close().await.unwrap();
    }

    /// Switching away from a settled session leaves it to whoever else views it, who is
    /// told nothing, and switching back joins the instance they keep loaded. Quitting
    /// returns only once a session left with nobody viewing it has closed.
    #[tokio::test]
    async fn a_settled_session_switched_away_from_is_left_not_stopped() {
        let (_root, mut host) = host().await;
        let sessions_root = sessions_directory(host.app());
        let (first, second) = (saved(&mut host).await, saved(&mut host).await);
        open(&mut host, first).await;
        host.app().editor.set("unsent".into());
        open(&mut host, second).await;
        let guest = host.process.open(Opening::resume(second, Attended));
        let guest = crate::tests::bounded(guest).await.unwrap();
        let mut told = guest.observe().await.unwrap().updates;
        open(&mut host, first).await;
        assert_eq!(sessions(&host), [Some(first)]);
        open(&mut host, second).await;
        while let Some(update) = told.try_recv().unwrap() {
            drop(update);
        }
        crate::tests::bounded(guest.call(skyhook_display::Title))
            .await
            .unwrap();
        drop((guest, told));
        open(&mut host, first).await;
        host.app().editor.set(String::new());
        host.app().command(Command::New);
        host.settle();
        assert_eq!(sessions(&host), [None]);
        host.app().command(Command::Exit);
        assert!(!drive(&mut host, |_| false).await);
        host.close().await.unwrap();
        for left in [first, second] {
            assert!(!SessionStore::is_open(&sessions_root, left).await.unwrap());
        }
    }

    #[tokio::test]
    async fn closing_the_last_session_leaves_a_draft_and_quit_waits_for_an_open() {
        let (_root, mut host) = host().await;
        let id = saved(&mut host).await;
        open(&mut host, id).await;
        host.app().command(Command::Close);
        let drafted = |host: &Host| sessions(host) == [None];
        assert!(drive(&mut host, drafted).await);

        // A session that cannot be opened is reported on screen and changes nothing.
        let missing = SessionId::from_bytes([9; 16]);
        host.app().host = Some(HostRequest::Open(missing));
        let settled = |host: &Host| !host.opening.contains(&missing);
        assert!(drive(&mut host, settled).await);
        assert_eq!(sessions(&host), [None]);
        assert!(crate::tui::app::tests::draw(host.app()).contains("Status ·"));

        host.app().host = Some(HostRequest::Open(id));
        host.settle();
        host.app().host = Some(HostRequest::Open(id));
        host.settle();
        assert_eq!(host.opening, [id], "a repeated request opens nothing more");
        host.quit();
        assert!(host.quitting());
        crate::tests::bounded(host.wind_down()).await;
        host.close().await.unwrap();
    }

    /// A session another instance holds fails to open with a toast: the session
    /// on screen keeps its draft.
    #[tokio::test]
    async fn a_session_open_elsewhere_is_toasted() {
        let (_root, mut host) = host().await;
        let id = saved(&mut host).await;
        let sessions_root = sessions_directory(host.app());
        let product = skyhook::product::Product::profile(&skyhook::product::Skyhook).host;
        let elsewhere = SessionStore::open(
            &sessions_root,
            id,
            &product,
            skyhook::session::Schema::JOURNAL,
        );
        let _elsewhere = elsewhere.await.unwrap();
        host.app().editor.set("unsent".into());
        choose_locked(&mut host, id).await;
        assert!(drive(&mut host, |host| !host.opening.contains(&id)).await);
        assert_eq!(sessions(&host), [None]);
        assert_eq!(host.app().editor.text(), "unsent");
        let toast = host
            .app()
            .toast
            .as_ref()
            .map(|(message, _)| message.as_str());
        assert_eq!(toast, Some("Session is open in another Skyhook instance"));
        host.quit();
        assert!(host.quitting());
        crate::tests::bounded(host.wind_down()).await;
        host.close().await.unwrap();
    }

    /// A terminal that joined a session across a connection, as a second terminal of a
    /// tethered command line joins the first one's, leaves it as it quits, or as its input
    /// ends: the turn under way goes on to its answer, and the terminal running it is told
    /// nothing.
    #[tokio::test]
    async fn quitting_leaves_a_session_the_terminal_joined_running() {
        use crate::tui::app::tests::{answered, ask, observe_record, played_fixture};
        for quits in [true, false] {
            let (_root, mut running, mut model, session) = played_fixture().await;
            let asked = ask(running.viewer().unwrap(), "question");
            let turn = model.turn().await;
            let served = crate::tui::app::tests::served(&running.sessions, std::future::pending());
            let sessions = served.await;
            let opening = Opening::resume(session.id(), Attended);
            let joined = PreparedObservation::open(&sessions, opening, None);
            let joined = crate::tests::bounded(joined).await.unwrap();
            let (tx, work) = mpsc::unbounded_channel();
            let mut joining = Host::new(running.sibling(Some(joined), sessions, tx), work);
            if quits {
                joining.quit();
                crate::tests::bounded(joining.wind_down()).await;
            }
            crate::tests::bounded(joining.close()).await.unwrap();
            turn.answer("answer");
            let answer = crate::tests::bounded(asked).await.unwrap();
            assert_eq!(answer.unwrap(), "answer");
            observe_record(&mut running, answered).await;
            session.shutdown().await.unwrap();
        }
    }

    /// A session closed under the terminal, by another of its viewers here, is no
    /// failure of the terminal's own leaving.
    #[tokio::test]
    async fn closing_after_a_session_was_closed_under_the_terminal_succeeds() {
        let (_root, mut host) = host().await;
        let id = saved(&mut host).await;
        open(&mut host, id).await;
        let guest = host.process.open(Opening::resume(id, Attended));
        let guest = crate::tests::bounded(guest).await.unwrap();
        shutdown(&guest).await;
        crate::tests::bounded(host.close()).await.unwrap();
    }

    /// A session another viewer stopped while it asked is opened afresh when it is chosen
    /// again, not brought back as the slot it closed under: that slot lets go of what the
    /// session asked, reads what it left going as interrupted, and has nothing to come
    /// back for.
    #[tokio::test]
    async fn a_session_closed_under_its_slot_is_opened_afresh() {
        let (_root, mut host) = host().await;
        let id = saved(&mut host).await;
        open(&mut host, id).await;
        let viewer = host.app().viewer().unwrap().clone();
        let script = tokio::spawn(async move {
            let script = "return await tool.exec({command:['true']});";
            crate::tui::app::tests::execute(&viewer, script).await
        });
        let asked = |host: &Host| !host.slots[host.active].app.prompts.is_empty();
        assert!(drive(&mut host, asked).await);
        let guest = host.process.open(Opening::resume(id, Attended));
        let guest = crate::tests::bounded(guest).await.unwrap();
        shutdown(&guest).await;
        let held = move |host: &Host| host.slots[host.active].app.holds(id);
        assert!(drive(&mut host, |host| !held(host)).await);
        assert!(host.app().prompts.is_empty());
        assert!(host.app().settled());
        let _ = script.await.unwrap();
        host.app().host = Some(HostRequest::Open(id));
        assert!(drive(&mut host, held).await);
        assert_eq!(sessions(&host), [Some(id)]);
        let viewer = host.app().viewer().unwrap().clone();
        crate::tests::bounded(viewer.call(skyhook_display::Title))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_background_prompt_stays_with_its_session_and_is_announced() {
        let (_root, mut host) = host().await;
        let (first, second) = (saved(&mut host).await, saved(&mut host).await);
        open(&mut host, first).await;
        // A draft keeps the first session open once the second is on screen.
        host.app().editor.set("unsent".into());
        open(&mut host, second).await;
        let background = host.slots[0].app.viewer().unwrap().clone();
        let script = tokio::spawn(async move {
            let script = "return await tool.exec({command:['true']});";
            crate::tui::app::tests::execute(&background, script).await
        });
        let asked = |host: &Host| !host.slots[0].app.prompts.is_empty();
        assert!(drive(&mut host, asked).await);
        host.tick();
        host.settle();
        assert!(host.app().prompts.is_empty());
        let peers = &host.app().peers;
        assert_eq!(
            peers.iter().map(|p| p.attention).collect::<Vec<_>>(),
            [true, false]
        );
        let screen = crate::tui::app::tests::draw(host.app());
        assert!(screen.contains("1 other session(s) need attention"));

        host.quit();
        assert!(!drive(&mut host, |_| false).await);
        let _ = script.await.unwrap();
        host.close().await.unwrap();
    }

    /// Defaults follow the catalog in every draft. Explicitly picking even the
    /// original defaults pins them until they return or the person replaces them.
    #[tokio::test]
    async fn a_pushed_draft_catalog_redrafts_every_draft() {
        let (_root, mut host) = host().await;
        let (tx, work) = mpsc::unbounded_channel();
        let process = host.process.clone();
        let second = host.app().sibling(None, process.clone(), tx);
        host.push(second, work);
        let first = host.app().choice.clone().unwrap();
        let general = host.app().mode.clone();
        let original = crate::tui::app::tests::drafts(&process).await.catalog();
        let picked = crate::tui::app::StartOn::offered(
            &original.catalog,
            Some(first.clone()),
            Some(&general),
        )
        .unwrap();
        host.app().start_on(picked);
        let other = crate::tests::models(&["third"]).replace("first:", "other:")
            + "default_mode: look\nmodes:\n  look:\n    capabilities: [read]\n";
        let skyhook = skyhook::product::Skyhook;
        let workspace = host.app().workspace.clone();
        let sessions = crate::tests::sessions_of(&skyhook, &workspace, &other).await;
        let product = &sessions.offered()[0].profile.host;
        let blocked = &skyhook_display::tool::policy::ModeCapabilities::empty();
        let product = (product, skyhook_display::DraftPlace::Own);
        let drafted = crate::catalog(&sessions, product, Attendance::Attended, blocked).await;
        let drafted = drafted.unwrap();
        let other = drafted.choice.clone();
        let look = drafted.default_mode.clone();
        host.handle(HostEvent::Drafted(Box::new(Ok(drafted)))).await;
        let selections = |host: &Host| {
            host.slots
                .iter()
                .map(|slot| (slot.app.choice.clone().unwrap(), slot.app.mode.clone()))
                .collect::<Vec<_>>()
        };
        let picked = (first, general);
        let initial = (other, look);
        assert_eq!(selections(&host), [picked.clone(), initial.clone()]);
        assert!(!host.app().catalog().offers(&picked.0));
        // A saved selection follows the workspace. Neither typing nor an open
        // picker permits a change behind the person's back.
        let update = skyhook_display::Selection {
            choice: skyhook_display::config::delegation::ModelChoice::Model(
                "test/third".parse().unwrap(),
            ),
            mode: picked.1.clone(),
        };
        host.app()
            .prefs
            .saved
            .send_modify(|prefs| prefs.last = Some(update.clone()));
        let key = |code| Event::Key(KeyEvent::new(code, KeyModifiers::NONE));
        host.slots[1].app.event(key(KeyCode::Char('x')));
        host.handle(HostEvent::Preferences).await;
        assert_eq!(selections(&host), [picked.clone(), initial.clone()]);
        host.slots[1].app.event(key(KeyCode::Backspace));
        let updated = (update.choice, update.mode);
        assert_eq!(selections(&host), [picked.clone(), updated.clone()]);

        host.slots[1]
            .app
            .editor
            .attach(skyhook_media::Attachment::Text {
                file: None,
                content: "note".into(),
            });
        host.app()
            .prefs
            .saved
            .send_modify(|prefs| prefs.last = None);
        host.handle(HostEvent::Preferences).await;
        assert_eq!(selections(&host), [picked.clone(), updated.clone()]);
        host.slots[1].app.command(Command::Attachments);
        host.slots[1].app.event(key(KeyCode::Delete));
        assert_eq!(selections(&host), [picked.clone(), updated]);
        host.slots[1].app.event(key(KeyCode::Esc));
        assert_eq!(selections(&host), [picked.clone(), initial.clone()]);

        // The model returns but the newly picked mode disappears.
        assert!(host.app().select_mode(&initial.1));
        host.handle(HostEvent::Drafted(Box::new(Ok((*original).clone()))))
            .await;
        assert!(host.app().catalog().offers(&picked.0));
        assert_eq!(selections(&host), [(picked.0.clone(), initial.1), picked]);
        let screen = crate::tui::app::tests::draw_sized(host.app(), 100, 24);
        assert!(screen.contains("look · unavailable"), "{screen}");
        host.app().submit("keep this".into());
        assert_eq!(host.app().editor.text(), "keep this");
        host.close().await.unwrap();
    }
}
