use super::events::Work;
use super::lifecycle::Claim;
use super::{App, Phase};
use crate::tui::model;
use crate::tui::model::{Projection, Tab, Ticket};
use skyhook::display::{Observation, Sessions, Updates, Viewer, Visit};
use skyhook_display::config::delegation::ModelChoice;
use skyhook_display::identity::AgentId;
use skyhook_display::session::ObservationSnapshot;
use skyhook_display::{Begin, Missed, Opening, Outline, Outlined, Refusal, Update, ViewerFacts};

/// The attached viewer remains authoritative even after its update stream closes.
pub(super) struct ActiveObservation {
    pub(super) viewer: Viewer,
    link: Link,
}

impl ActiveObservation {
    pub(super) fn new(viewer: Viewer) -> Self {
        Self {
            viewer,
            link: Link::New,
        }
    }
}

/// How the app receives the session's updates.
enum Link {
    /// A viewer handed off by the opening, not yet observed.
    New,
    Live(Box<Updates>),
    /// The session is being observed as `attempt`, after a read that `failed` if
    /// one did: nothing arrives until what it read does.
    Observing {
        attempt: Ticket,
        failed: bool,
    },
    /// Observing or reading it failed: the next tick observes again.
    Failed,
    /// The session sends no more: it closed under the app, which shows what it showed.
    Closed,
}

impl Link {
    fn updates(&mut self) -> Option<&mut Updates> {
        match self {
            Self::Live(updates) => Some(updates.as_mut()),
            Self::New | Self::Observing { .. } | Self::Failed | Self::Closed => None,
        }
    }
}

/// A snapshot and the stream of what follows it, with what the app shows of the
/// session read after it. Neither half can be installed separately by the event loop.
pub struct PreparedObservation {
    pub(super) active: ActiveObservation,
    /// The scope its extension says it runs under, shown frozen when the app opens it.
    pub(crate) scope: Option<skyhook_display::product::form::ScopeForm>,
    /// What its windows read and keep.
    pub(super) budget: model::Budget,
    pub(super) shown: Shown,
}

/// A snapshot of a session, with what the app shows of it read after it.
pub struct Shown {
    pub(super) snapshot: Box<ObservationSnapshot>,
    pub(super) projection: Box<Projection>,
    /// The viewed agent's tab, its first page loaded around the view's top.
    pub(super) window: Option<Box<model::Window>>,
}
impl PreparedObservation {
    /// Join a saved session, switch it to `choice` if named and read its scope and
    /// first view before showing it. A failed join leaves other viewers alone.
    pub async fn open(
        sessions: &Sessions,
        opening: Opening,
        choice: Option<ModelChoice>,
    ) -> Result<Self, Refusal> {
        let viewer = sessions.open(opening).await?;
        Self::load(viewer, model::Budget::DEFAULT, choice).await
    }

    /// Read what the app shows first: every agent's summary and the root's conversation.
    pub(super) async fn load(
        viewer: Viewer,
        budget: model::Budget,
        choice: Option<ModelChoice>,
    ) -> Result<Self, Refusal> {
        let root = viewer.facts().root.clone();
        let (window, load) = First::new(root, Tab::Conversation, model::Edge::End, budget);
        let Visit {
            scope,
            observation: Observation { snapshot, updates },
            outlined,
            loaded,
        } = viewer.visit(Begin { choice }, load).await?;
        let shown = Shown::new(&viewer, snapshot, outlined, Some((window, loaded)));
        let active = ActiveObservation {
            viewer,
            link: Link::Live(Box::new(updates)),
        };
        Ok(Self {
            active,
            scope,
            budget,
            shown,
        })
    }

    pub fn viewer(&self) -> &Viewer {
        &self.active.viewer
    }
}

/// A newly opened window takes one page, from its focus.
struct First {
    window: Box<model::Window>,
    direction: model::Direction,
}

impl First {
    fn new(
        agent: AgentId,
        tab: Tab,
        focus: model::Edge,
        budget: model::Budget,
    ) -> (Self, skyhook_display::Load) {
        let id = super::pages::window_id();
        let mut window = Box::new(model::Window::new(agent, tab, id, focus, budget));
        let (direction, want) = window.plan(&[], focus..=focus).pop().expect("first page");
        let load = super::pages::load(&window.agent, want, budget);
        (Self { window, direction }, load)
    }
}

impl Shown {
    /// What the app shows of `viewer`'s session after `snapshot`, viewing `agent`'s
    /// `tab` around `focus` if a view is shown.
    async fn read(
        viewer: &Viewer,
        snapshot: ObservationSnapshot,
        view: Option<(AgentId, Tab, model::Edge)>,
        budget: model::Budget,
    ) -> Result<Self, Refusal> {
        let page = async {
            let Some((agent, tab, focus)) = view else {
                return Ok::<_, Refusal>(None);
            };
            let (window, load) = First::new(agent, tab, focus, budget);
            Ok(Some((window, viewer.call(load).await?)))
        };
        let (outlined, loaded) = futures_util::join!(viewer.call(Outline), page);
        Ok(Self::new(viewer, snapshot, outlined?, loaded?))
    }

    fn new(
        viewer: &Viewer,
        snapshot: ObservationSnapshot,
        outlined: Outlined,
        page: Option<(First, skyhook_display::Loaded)>,
    ) -> Self {
        let Outlined { agents, owners } = outlined;
        let host = &viewer.facts().catalog.profile.host;
        let mut projection = Projection::new(agents, owners, &snapshot, host);
        let window = page.map(|(mut first, loaded)| {
            projection.read(first.window.loaded(first.direction, loaded));
            first.window
        });
        Self {
            snapshot: Box::new(snapshot),
            projection: Box::new(projection),
            window,
        }
    }
}

/// What an observation read: what the app shows after the session's snapshot, the
/// stream of what follows it, and what that stream yielded while the rest was read.
pub type Reobserved = Result<Box<(Shown, Updates, Vec<Update>)>, Unread>;

pub enum Unread {
    /// The viewer views no more, for the reason its stream would have ended with:
    /// every read of it is refused alike.
    Ended(Missed),
    /// This read failed: the next tick observes again.
    Failed(Refusal),
}

impl Unread {
    /// What `refusal` of a read of `viewer` means: the viewer views no more once its
    /// session closed or its connection ended, and otherwise the read alone failed.
    fn of(refusal: Refusal, viewer: &Viewer) -> Self {
        match refusal {
            Refusal::Closed(closure) => Self::Ended(Missed::Closed(closure)),
            _ if !viewer.connected() => Self::Ended(Missed::Disconnected),
            refusal => Self::Failed(refusal),
        }
    }
}

impl App {
    pub fn viewer(&self) -> Option<&Viewer> {
        match &self.phase {
            Phase::Open { observation, .. } => Some(&observation.viewer),
            Phase::Draft { .. } => None,
        }
    }

    /// What the session said of itself when it was opened.
    pub fn facts(&self) -> Option<&ViewerFacts> {
        self.viewer().map(Viewer::facts)
    }

    fn updates_mut(&mut self) -> Option<&mut Updates> {
        match &mut self.phase {
            Phase::Open { observation, .. } => observation.link.updates(),
            Phase::Draft { .. } => None,
        }
    }

    /// Have the session's stream present the conversation in view, or none, and fold
    /// what streamed for it while it was not presented.
    pub(crate) fn watch_presented(&mut self) {
        let presented = self.presents().then_some(&self.selected);
        let Phase::Open { observation, .. } = &mut self.phase else {
            return;
        };
        let Some(updates) = observation.link.updates() else {
            return;
        };
        for streamed in updates.watch(presented) {
            self.streamed(streamed);
        }
    }

    pub async fn recv_observation(&mut self) -> Result<Update, Missed> {
        self.watch_presented();
        match self.updates_mut() {
            Some(updates) => updates.recv().await,
            None => std::future::pending().await,
        }
    }

    pub fn try_recv_observation(&mut self) -> Result<Option<Update>, Missed> {
        self.updates_mut().map_or(Ok(None), Updates::try_recv)
    }

    /// The session's stream yields no more: observe the session again if updates
    /// were lost. What closed under a session this app is not stopping says why.
    pub fn missed(&mut self, missed: Missed) {
        match missed {
            Missed::Lagged => self.resubscribe(),
            Missed::Closed(closure) => {
                self.close_observation();
                if !self.stopping() {
                    self.local_notice(closure.to_string());
                }
            }
            Missed::Disconnected => self.close_observation(),
        }
    }

    fn close_observation(&mut self) {
        if let Phase::Open { observation, .. } = &mut self.phase {
            observation.link = Link::Closed;
        }
        self.claim_root(Claim::Free);
        self.remove_prompts(|prompt| prompt.asked().is_some());
        let records = self.observe(Update::Event(self.snapshot.closing()));
        self.observed(records);
    }

    /// Whether the session closed under this app.
    pub(super) fn closed(&self) -> bool {
        let Phase::Open { observation, .. } = &self.phase else {
            return false;
        };
        matches!(observation.link, Link::Closed)
    }

    /// Observe the session again, once its last read failed.
    pub(super) fn retry_observation(&mut self) {
        if let Phase::Open { observation, .. } = &self.phase
            && matches!(observation.link, Link::Failed)
        {
            self.resubscribe();
        }
    }

    /// Observe a new session or one whose updates were lost, off the event loop, and read
    /// what the app shows of it after that snapshot, its agents and the viewed pages,
    /// keeping what the new stream yields meanwhile, so none is lost again: all of it
    /// lands at once.
    pub fn resubscribe(&mut self) {
        let Phase::Open { observation, .. } = &mut self.phase else {
            return;
        };
        let failed = matches!(observation.link, Link::Failed);
        let attempt = Ticket::default();
        observation.link = Link::Observing {
            attempt: attempt.clone(),
            failed,
        };
        let (viewer, tx, budget) = (observation.viewer.clone(), self.tx.clone(), self.budget);
        // A session out of view reads no view again; one in view reads it around its top.
        let view = (self.window.as_ref())
            .map(|window| (window.agent.clone(), window.tab, self.focus_of_view()));
        tokio::spawn(async move {
            let read = async {
                let Observation {
                    snapshot,
                    mut updates,
                } = viewer.observe().await?;
                let mut read = std::pin::pin!(Shown::read(&viewer, snapshot, view, budget));
                let mut streamed = Vec::new();
                let shown = loop {
                    tokio::select! {
                        shown = &mut read => break shown?,
                        // A stream that ends says why again once the app follows it.
                        Ok(update) = updates.recv() => streamed.push(update),
                    }
                };
                Ok(Box::new((shown, updates, streamed)))
            };
            let result = read.await.map_err(|refusal| Unread::of(refusal, &viewer));
            let _ = tx.send(Work::Observed { attempt, result });
        });
    }

    /// Install what the observation `attempt` read, if this session still waits for
    /// it, then fold what streamed meanwhile.
    pub(super) fn observed_again(&mut self, attempt: &Ticket, result: Reobserved) {
        let Phase::Open {
            observation, claim, ..
        } = &mut self.phase
        else {
            return;
        };
        let Link::Observing {
            attempt: awaited,
            failed,
        } = &observation.link
        else {
            return;
        };
        // What a superseded attempt read, or failed to, is not what the app waits for.
        if !attempt.matches(awaited) {
            return;
        }
        let (shown, updates, streamed) = match result {
            Ok(read) => *read,
            Err(Unread::Ended(missed)) => return self.missed(missed),
            Err(Unread::Failed(error)) => {
                // A failure repeated as it is observed again is reported once.
                let failed = *failed;
                observation.link = Link::Failed;
                if !failed {
                    self.local_notice(error.to_string());
                }
                return;
            }
        };
        observation.link = Link::Live(Box::new(updates));
        if matches!(claim, Claim::First) {
            *claim = Claim::Free;
        }
        let Shown {
            snapshot,
            projection,
            window,
        } = shown;
        let warnings = std::mem::take(&mut self.snapshot.warnings);
        self.snapshot = *snapshot;
        self.projection = *projection;
        self.show_warnings(&warnings);
        self.sync_prompts();
        // A view read for what is still shown replaces it. One shown since, or kept
        // through the loss, missed updates: it is read again.
        let same = |read: &model::Window, shown: &model::Window| {
            (&read.agent, read.tab) == (&shown.agent, shown.tab)
        };
        self.window = match (window, self.window.take()) {
            (Some(read), Some(shown)) if same(&read, &shown) => Some(*read),
            (_, Some(shown)) => {
                let focus = self.focus_of_view();
                let id = super::pages::window_id();
                Some(model::Window::new(
                    shown.agent,
                    shown.tab,
                    id,
                    focus,
                    self.budget,
                ))
            }
            (_, None) => None,
        };
        self.refresh();
        self.load_title();
        let mut records = false;
        for update in streamed {
            records |= self.observe(update);
        }
        self.observed(records);
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::*;
    use super::*;
    use skyhook_display::Attendance::Attended;
    use skyhook_display::session::RuntimeEvent;
    use skyhook_display::session::SessionEvent;
    use std::assert_matches;

    /// Whether `app` waits for what a resubscription reads.
    fn observing(app: &App) -> bool {
        let Phase::Open { observation, .. } = &app.phase else {
            return false;
        };
        matches!(observation.link, Link::Observing { .. })
    }

    /// Whether the app's conversation shows the status `text`.
    fn has_status(app: &mut App, text: &str) -> bool {
        app.content_dirty = true;
        app.rebuild_content();
        let status = format!("Status · {text}");
        app.entries().iter().any(|entry| entry.text() == status)
    }

    #[tokio::test]
    async fn a_closed_stream_retains_session_and_resubscribe_installs_snapshot_with_updates() {
        let (_root, mut app) = fixture().await;
        let viewer = app.viewer().unwrap().clone();
        let root = viewer.facts().root.clone();
        app.missed(Missed::Disconnected);
        assert_eq!(app.session_id(), Some(viewer.facts().id));
        assert!(futures_util::poll!(std::pin::pin!(app.recv_observation())).is_pending());
        record_status(&viewer, root.clone(), "while closed".into())
            .await
            .unwrap();
        resubscribed(&mut app).await;
        assert!(has_status(&mut app, "while closed"));
        record_status(&viewer, root.clone(), "after subscription".into())
            .await
            .unwrap();
        let update = crate::tests::bounded(app.recv_observation()).await.unwrap();
        assert_matches!(&update, Update::Event(event)
            if matches!(&event.event, RuntimeEvent::Record(record)
                if matches!(&record.event, SessionEvent::Status { message } if message == "after subscription")));
        // Observed again in place of folding it, as after a lag, the app shows it too.
        resubscribed(&mut app).await;
        assert!(has_status(&mut app, "after subscription"));
        assert_matches!(app.try_recv_observation(), Ok(None));
        shutdown(&viewer).await;
    }

    /// A session that closes under the app, here as another viewer stops it, says why
    /// once in its conversation, and the app reads no more of it.
    #[tokio::test]
    async fn a_view_closed_under_the_app_says_why_once() {
        let (_root, mut app) = draft_fixture().await;
        let holder = app.create().await;
        let guest = app.resume(holder.facts().id).await;
        attach(&mut app, guest).await;
        shutdown(&holder).await;
        let missed = crate::tests::bounded(async {
            loop {
                match app.recv_observation().await {
                    Ok(update) => drop(app.observe(update)),
                    Err(missed) => break missed,
                }
            }
        });
        let missed = missed.await;
        app.missed(missed);
        assert!(futures_util::poll!(std::pin::pin!(app.recv_observation())).is_pending());
        app.content_dirty = true;
        app.rebuild_content();
        let told = format!("Status · {}", skyhook_display::Closure::Stopped);
        let entries = app.entries().iter();
        assert_eq!(entries.filter(|entry| entry.text() == told).count(), 1);
    }

    /// Closure between opening and observing ends the view, not the opening.
    #[tokio::test]
    async fn a_view_closed_before_the_first_read_keeps_its_committed_input() {
        let (_root, mut app) = draft_fixture().await;
        let mut work = capture_work(&mut app);
        app.submit("first".into());
        let started = next_lifecycle(&mut work).await;
        let Work::Started { result: Ok(viewer) } = &started else {
            panic!("the first input opened a session");
        };
        let session = viewer.facts().id;
        shutdown(viewer).await;
        app.work(started);
        reobserved(&mut app, &mut work).await;
        app.tick();
        assert_eq!(app.session_id(), Some(session));
        assert_eq!(app.history, ["first"]);
        assert!(app.queue.is_empty() && app.closed() && !app.busy());
        let told = skyhook_display::Closure::Stopped.to_string();
        assert_eq!(unsaved(&app, app.root_agent()), [told]);
    }

    /// A viewer that joins a session and fails to begin it leaves it, whether it joins in
    /// the session's process or across a connection: the turn under way goes on to its
    /// answer, and the session's other viewer is told nothing.
    #[tokio::test]
    async fn a_viewer_that_fails_to_begin_a_session_leaves_it_running() {
        for across in [false, true] {
            let (_root, mut app, mut model, session) = played_fixture().await;
            let sessions = match across {
                false => app.sessions.clone(),
                true => served(&app.sessions, std::future::pending()).await,
            };
            let asked = ask(app.viewer().unwrap(), "question");
            let turn = model.turn().await;
            let opening = Opening::resume(session.id(), Attended);
            let unknown = "test/unknown"
                .parse::<skyhook_display::provider::model::ModelRef>()
                .unwrap()
                .into();
            let joined = PreparedObservation::open(&sessions, opening, Some(unknown));
            let refused = crate::tests::bounded(joined).await.err().unwrap();
            assert_matches!(refused, skyhook_display::Refusal::UnknownModel(_));
            turn.answer("answer");
            assert_eq!(
                crate::tests::bounded(asked).await.unwrap().unwrap(),
                "answer"
            );
            observe_record(&mut app, answered).await;
            session.shutdown().await.unwrap();
        }
    }

    /// A failed first read is retried on the same viewer, unless another read has
    /// already taken its place. The session runs even if it cannot report its scope.
    #[tokio::test]
    async fn a_failed_first_read_recovers_on_the_committed_viewer() {
        use skyhook::agent::SessionHandle;
        use skyhook::product::{HookFuture, SessionExtension};
        use skyhook_display::product::form::ScopeForm;
        struct UnreadableScope;
        impl SessionExtension for UnreadableScope {
            fn scope<'a>(&'a self, _: &'a SessionHandle) -> HookFuture<'a, Option<ScopeForm>> {
                Box::pin(async { Err("scope unavailable".into()) })
            }
        }
        for superseded in [false, true] {
            let extension = std::sync::Arc::new(UnreadableScope);
            let (_root, mut app, _model, _kept) =
                played_draft(crate::tests::CONFIG, None, extension).await;
            let mut work = capture_work(&mut app);
            app.submit("first".into());
            app.work(next_lifecycle(&mut work).await);
            let viewer = app.viewer().unwrap().clone();
            let root = viewer.facts().root.clone();
            let Work::Observed { attempt, .. } = recv(&mut work).await else {
                panic!("the first observation reads its view");
            };
            record_status(&viewer, root, "between".into())
                .await
                .unwrap();
            if superseded {
                app.resubscribe();
            }
            let result = Err(Unread::Failed(Refusal::Interrupted));
            app.work(Work::Observed { attempt, result });
            assert_eq!(observing(&app), superseded);
            assert!(app.busy() && app.queue.is_empty());
            app.tick();
            reobserved(&mut app, &mut work).await;
            assert_eq!(app.session_id(), Some(viewer.facts().id));
            assert_eq!(app.history, ["first"]);
            assert!(!observing(&app) && has_status(&mut app, "between"));
            shut_down(&app).await;
        }
    }

    /// A lagged app, once its one read lands, shows what an app that never lagged
    /// shows, what streamed and committed while it read included.
    #[tokio::test]
    async fn a_lagged_app_shows_what_an_unlagged_one_does_once_its_read_lands() {
        use skyhook_display::provider::protocol::{AssistantItem, ItemKind};
        let (_root, mut lagged, mut model, _session) = played_fixture().await;
        let viewer = lagged.viewer().unwrap().clone();
        let mut steady = viewing(&lagged, Tab::Conversation).await;
        let asked = ask(&viewer, "question");
        let turn = model.turn().await;
        turn.delta("text", ItemKind::Text, "before");
        observe_until(&mut lagged, |app| streamed(&app.snapshot, "before")).await;
        let mut work = capture_work(&mut lagged);
        lagged.missed(Missed::Lagged);
        // The provider's next steps reach the session while the lagged app reads again.
        turn.delta("text", ItemKind::Text, " during");
        turn.end(vec![AssistantItem::text("text", 0, "before during")]);
        crate::tests::bounded(async {
            while observing(&lagged) {
                let work = recv(&mut work).await;
                lagged.work(work);
            }
        })
        .await;
        crate::tests::bounded(asked).await.unwrap().unwrap();
        let newest = journal(&viewer).await.last().map(|record| record.sequence);
        for app in [&mut lagged, &mut steady] {
            observe_until(app, |app| Some(app.snapshot.applied) >= newest).await;
        }
        assert_eq!(draw(&mut lagged), draw(&mut steady));
    }

    /// A response that streams for an agent out of view is not read until its
    /// conversation is presented, by the frame that first shows it.
    #[tokio::test]
    async fn a_response_out_of_view_is_read_by_the_frame_that_presents_it() {
        use skyhook_display::provider::protocol::ItemKind;
        let (_root, mut app, mut model, session) = played_fixture().await;
        let (children, turns) = spawn_children(&mut app, &mut model, 1).await;
        let child = &children[0];
        let streamed = |response: &skyhook_display::session::ObservedResponse| {
            let mut blocks = response.blocks().iter();
            blocks.any(|block| block.text == "child text")
        };
        // Another viewer, which watches the child, says when the session holds its text.
        let Observation {
            mut snapshot,
            updates: mut watching,
        } = app.viewer().unwrap().observe().await.unwrap();
        watching.watch(Some(child));
        turns[0].delta("text", ItemKind::Text, "child text");
        crate::tests::bounded(async {
            while !snapshot.views.responses.values().any(streamed) {
                match watching.recv().await.unwrap() {
                    Update::Response(read) => {
                        snapshot
                            .streamed(read.agent, read.request, read.change)
                            .unwrap();
                    }
                    Update::Event(event) => drop(snapshot.apply(event)),
                }
            }
        })
        .await;
        // The app has taken in what the session told of it once it folds what follows.
        let root = session.root_agent().clone();
        session.record_status(root, "after".into()).await.unwrap();
        let after = |event: &SessionEvent| matches!(event, SessionEvent::Status { message } if message == "after");
        observe_record(&mut app, after).await;
        let read = |app: &App| app.snapshot.views.responses.values().any(streamed);
        assert!(!read(&app));
        app.select(child.clone());
        draw(&mut app);
        assert!(read(&app));
    }

    /// A read refused while its viewer's connection stands is read again at the next
    /// tick, whatever the reason; once the connection ended, its server having departed,
    /// a refused read ends the observation instead, as nothing more is answered on it.
    #[tokio::test]
    async fn a_refused_read_ends_the_observation_once_its_connection_ended() {
        let (_root, app) = fixture().await;
        let (depart, departure) = tokio::sync::oneshot::channel();
        let across = served(&app.sessions, async { departure.await.unwrap() }).await;
        let session = app.facts().unwrap().id;
        let viewer = crate::tests::bounded(across.open(Opening::resume(session, Attended))).await;
        let viewer = viewer.unwrap();
        let unread = |viewer: &Viewer| Unread::of(Refusal::StoreFailed, viewer);
        assert!(matches!(
            unread(&viewer),
            Unread::Failed(Refusal::StoreFailed)
        ));
        depart.send(Refusal::SignedOut).unwrap();
        let refused = crate::tests::bounded(viewer.call(skyhook_display::Title)).await;
        assert_eq!(refused, Err(Refusal::SignedOut));
        assert!(matches!(
            unread(&viewer),
            Unread::Ended(Missed::Disconnected)
        ));
        shut_down(&app).await;
    }
}
