//! A session as its screen holds it while it is shown: the viewer it is joined by, what was
//! told of it as it opened, its observation and the transcript of the agent watched, each
//! agent's outline, and the scope it runs under. One task joins the session, begins and
//! observes it, reads the watched agent's last page, and then folds each update as it
//! arrives; once the observation's stream ends lagged, the session is observed again: the
//! observation is replaced, and the transcript held is kept, the records it missed read
//! forward from where it ends. The task ends with the screen, or with its connection, after
//! which the next connection joins the session again.

use std::collections::HashMap;
use std::pin::pin;

use futures_channel::mpsc;
use futures_util::{
    StreamExt as _,
    future::{self, AbortHandle, Either},
};
use leptos::prelude::*;
use skyhook_base::job::JobId;
use skyhook_display::identity::{AgentId, SessionId};
use skyhook_display::job::JobEnvelope;
use skyhook_display::product::form::ScopeForm;
use skyhook_display::remote::{Sessions, Updates, Viewer};
use skyhook_display::session::{
    Applied, EventRecord, ObservationSnapshot, Outlines, Page, RecordSeq, RequestSeq, RuntimeEvent,
    Turns,
};
use skyhook_display::wire::ViewerRequest;
use skyhook_display::{
    Attendance, Begin, Closure, JobViews, Load, Loaded, Missed, Opening, Operation, Outline, Read,
    Refusal, ViewerFacts, Want,
};

use crate::components::CallPages;
use crate::conversation::{Window, Windows};

/// Records a transcript page reads, and jobs or requests a list page reads.
const PAGE: usize = 64;
const LIST: usize = 128;

/// Where joining the session stands.
#[derive(Clone, Debug, PartialEq)]
pub enum Phase {
    Opening,
    Open,
    /// It could not be joined, for this reason.
    Refused(String),
    /// What was viewed of it closed, for this reason.
    Closed(Closure),
}

#[derive(Clone, Copy, PartialEq)]
enum CallRead {
    Reading,
    Failed,
}

/// What a pane folds of each record the session applies.
type Fold = std::rc::Rc<dyn Fn(&EventRecord, &Applied)>;

#[derive(Clone, Copy)]
pub struct Live {
    pub(super) draft: super::Draft,
    /// The viewer the session is joined by, while it is, which what follows the session
    /// follows on.
    viewer: RwSignal<Option<Viewer>, LocalStorage>,
    pub facts: RwSignal<Option<ViewerFacts>, LocalStorage>,
    /// Why this session cannot run while open, even on an online host.
    pub read_only: Memo<Option<String>>,
    pub snapshot: RwSignal<Option<ObservationSnapshot>, LocalStorage>,
    pub windows: RwSignal<Windows, LocalStorage>,
    /// Told of each event folded, never of a streamed delta: what reads only what events
    /// change follows this and reads the observation untracked.
    pub events: Trigger,
    /// Only the streaming ranges and the reader following their end need visible growth.
    pub responses: Trigger,
    pub outlines: RwSignal<Outlines, LocalStorage>,
    /// The jobs that run child agents, which name those agents, as the outlines' read left
    /// them and as the session let go of each: [`Live::owner`] reads one.
    pub(super) owners: RwSignal<HashMap<JobId, JobEnvelope>, LocalStorage>,
    /// Each agent's open and latest finished turn, as its records leave them.
    pub turns: RwSignal<Turns, LocalStorage>,
    /// What the panes that fold the session's records beside the observation are given of
    /// each, by the number each took, while each stands.
    folds: StoredValue<Vec<(u64, Fold)>, LocalStorage>,
    /// How many times the session has been observed: what a pane read beside the
    /// observation it reads again as this moves, as the updates it was extended by may
    /// have been missed.
    pub observed: RwSignal<u64>,
    pub scope: RwSignal<Option<ScopeForm>, LocalStorage>,
    pub phase: RwSignal<Phase, LocalStorage>,
    /// The agent watched, the root where none is named.
    pub watched: Memo<Option<AgentId>>,
    /// A page before the window is being read.
    pub reading: RwSignal<bool>,
    /// Why the agent last asked to be watched could not be, the window kept on the one
    /// it holds.
    pub unwatched: RwSignal<Option<String>>,
    /// The reply the pane wants to show and the request that committed it. This belongs
    /// to the current window, not to any one read or observation of it.
    pub revealing: RwSignal<Option<(RecordSeq, RequestSeq)>>,
    selections: StoredValue<Option<mpsc::UnboundedSender<AgentId>>, LocalStorage>,
    running: StoredValue<Option<AbortHandle>, LocalStorage>,
    /// A failure belongs to one page, not to later pages of the same script.
    asking: RwSignal<HashMap<(JobId, Option<JobId>), CallRead>>,
    /// Where the reads beside the fold run, dropped with the screen.
    tasks: crate::page::Tasks,
    /// Reads and reveals that belong only to the current window.
    pages: crate::page::Tasks,
    /// Why the machine or terminal the session is rooted on cannot be reached, in the
    /// server's words: none while it can, which its screen tells as the hosts it is pushed
    /// move.
    pub unreached: RwSignal<Option<String>>,
    /// Each time the session is joined again, counted, none while it is not: what the panes
    /// read of the session's own journal they read again as this moves to another count.
    pub joins: Memo<Option<u64>>,
    /// Each time the session's root can be read again, counted, none while it cannot: what
    /// the panes read of the root they read again as this moves to another count.
    pub readable: Memo<Option<u64>>,
    /// Why the session's root cannot be read now, in the server's words, where that is
    /// known: the session closed, could not be joined, or its host cannot be reached.
    pub unreadable: Memo<Option<String>>,
}

impl Live {
    pub fn new(initial: Option<AgentId>, draft: super::Draft) -> Self {
        let viewer = RwSignal::new_local(None::<Viewer>);
        let windows = RwSignal::new_local(Windows::default());
        let watched = Memo::new(move |_| {
            windows
                .with(|w| Some(w.current()?.agent().clone()))
                .or_else(|| initial.clone())
        });
        let phase = RwSignal::new_local(Phase::Opening);
        let unreached = RwSignal::new(None::<String>);
        let joins = counted(move || {
            phase.with(|phase| *phase == Phase::Open) && viewer.with(Option::is_some)
        });
        let facts = RwSignal::new_local(None::<ViewerFacts>);
        let read_only = Memo::new(move |_| facts.with(|facts| facts.as_ref()?.read_only.clone()));
        let unreadable = Memo::new(move |_| {
            phase.with(|phase| match phase {
                Phase::Closed(closure) => Some(closure.to_string()),
                Phase::Refused(refused) => Some(refused.clone()),
                Phase::Opening | Phase::Open => read_only.get().or_else(|| unreached.get()),
            })
        });
        let readable =
            counted(move || joins.with(Option::is_some) && unreadable.with(Option::is_none));
        Self {
            draft,
            viewer,
            facts,
            read_only,
            snapshot: RwSignal::new_local(None),
            windows,
            events: Trigger::new(),
            responses: Trigger::new(),
            outlines: RwSignal::new_local(Outlines::default()),
            owners: RwSignal::new_local(HashMap::new()),
            turns: RwSignal::new_local(Turns::default()),
            folds: StoredValue::new_local(Vec::new()),
            observed: RwSignal::new(0),
            scope: RwSignal::new_local(None),
            phase,
            watched,
            reading: RwSignal::new(false),
            unwatched: RwSignal::new(None),
            revealing: RwSignal::new(None),
            selections: StoredValue::new_local(None),
            running: StoredValue::new_local(None),
            asking: RwSignal::new(HashMap::new()),
            tasks: crate::page::Tasks::here(),
            pages: crate::page::Tasks::here(),
            unreached,
            joins,
            readable,
            unreadable,
        }
    }

    /// Stop holding the session, keeping what was shown of it.
    pub fn stop(&self) {
        self.draft.leave();
        if let Some(Some(running)) = self.running.try_update_value(Option::take) {
            running.abort();
        }
        self.selections.set_value(None);
        self.leave_window();
        self.viewer.set(None);
    }

    /// Hold `session` through `sessions`, joining it again, or taking the viewer `opened`
    /// it with where it was just opened here.
    pub fn hold(&self, sessions: Sessions, session: SessionId, opened: Option<Viewer>) {
        self.stop();
        let (selections, asked) = mpsc::unbounded();
        self.selections.set_value(Some(selections));
        let live = *self;
        let running = self.tasks.spawn(async move {
            if let Err(refusal) = live.run(sessions, session, opened, asked).await {
                live.viewer.set(None);
                live.refused(refusal);
            }
        });
        self.running.set_value(Some(running));
    }

    /// A selection is a request, not a change of identity. Selecting the current agent
    /// also supersedes a request in flight.
    pub fn watch(&self, agent: AgentId) {
        self.unwatched.set(None);
        let sent = self.selections.with_value(|selections| {
            selections
                .as_ref()
                .is_some_and(|sender| sender.unbounded_send(agent.clone()).is_ok())
        });
        if sent || self.watched.read_untracked().as_ref() == Some(&agent) {
            return;
        }
        // Disconnected, or the session ended and the receiver has gone away.
        if self.resume(&agent, None) {
            self.leave_window();
        } else {
            let name = untrack(|| self.name(&agent));
            self.unwatched
                .set(Some(format!("No transcript loaded for {name}.")));
        }
    }

    fn resume(&self, agent: &AgentId, entries: Option<u64>) -> bool {
        self.windows.try_maybe_update(|windows| {
            let resumed = windows.resume(agent, entries);
            (resumed, resumed)
        }) == Some(true)
    }

    fn leave_window(&self) {
        self.revealing.set(None);
        self.stop_pages();
    }

    fn stop_pages(&self) {
        self.pages.end();
        self.reading.set(false);
        self.asking.update(HashMap::clear);
    }

    /// Give `fold` each record and what it changed for the life of the calling owner.
    pub fn on_record(&self, fold: impl Fn(&EventRecord, &Applied) + 'static) {
        let folds = self.folds;
        let taken = folds.with_value(|folds| folds.last().map_or(0, |(at, _)| at + 1));
        folds.update_value(|folds| folds.push((taken, std::rc::Rc::new(fold))));
        on_cleanup(move || {
            folds.try_update_value(|folds| folds.retain(|(at, _)| *at != taken));
        });
    }

    /// Ask the pane to show `reply`, committed by the watched agent's `request`.
    pub fn reveal(&self, reply: RecordSeq, request: RequestSeq) {
        self.revealing.set(Some((reply, request)));
    }

    /// Whether this starts a read before the current window.
    pub fn earlier(&self) -> bool {
        if self.reading.get_untracked() {
            return false;
        }
        let wanted = self.windows.with_untracked(|windows| {
            let window = windows.current()?;
            Some((window.agent().clone(), window.earlier()?))
        });
        let Some((agent, before)) = wanted else {
            return false;
        };
        let Some(viewer) = self.viewer() else {
            return false;
        };
        self.reading.set(true);
        let live = *self;
        self.pages.spawn(async move {
            if let Ok(Loaded {
                read: Read::Conversation(_, page),
                jobs,
                children,
            }) = viewer.call(load(&agent, Page::Before(before))).await
            {
                live.windows.update(|windows| {
                    if let Some(window) = windows.current_mut() {
                        window.prepend(*page, jobs, children);
                    }
                });
            } else {
                live.revealing.set(None);
            }
            live.reading.set(false);
        });
        true
    }

    pub fn call_pages(self) -> CallPages {
        CallPages {
            observed: self.observed.read_only(),
            read: Callback::new(move |page| self.more_calls([page])),
            failed: Callback::new(move |page| {
                self.viewer.with(Option::is_none)
                    || self
                        .asking
                        .with(|asking| asking.get(&page) == Some(&CallRead::Failed))
            }),
        }
    }

    /// Read the scripts' next pages together. A second view of the same marker
    /// neither starts another read nor advances past the page it showed.
    pub fn more_calls(&self, pages: impl IntoIterator<Item = (JobId, Option<JobId>)>) {
        let Some(viewer) = self.viewer() else {
            return;
        };
        let wanted = self.windows.with_untracked(|windows| {
            let window = windows.current()?;
            let mut asking = self.asking.write();
            let pages: Vec<_> = pages
                .into_iter()
                .filter(|&(parent, after)| {
                    window.calls_after(parent) == Some(after)
                        && asking.insert((parent, after), CallRead::Reading)
                            != Some(CallRead::Reading)
                })
                .collect();
            (!pages.is_empty()).then(|| (window.agent().clone(), pages))
        });
        let Some((agent, pages)) = wanted else {
            return;
        };
        let read = Load {
            agent,
            want: Want::Children(pages.clone()),
            page: PAGE,
            list: LIST,
        };
        let live = *self;
        self.pages.spawn(async move {
            let result = viewer.call(read).await;
            live.asking.update(|asking| {
                for page in pages {
                    if result.is_err() {
                        asking.insert(page, CallRead::Failed);
                    } else {
                        asking.remove(&page);
                    }
                }
            });
            if let Ok(Loaded { children, .. }) = result {
                live.windows.try_update(|windows| {
                    if let Some(window) = windows.current_mut() {
                        window.read_calls(children);
                    }
                });
            }
        });
    }

    /// Ask the session `op`, telling `done` its reply, or none where it was refused, and
    /// `refused` why; not joined, nothing is asked, `refused` is told the connection is
    /// lost and `done` none.
    pub fn call<O>(
        &self,
        op: O,
        refused: impl Told + 'static,
        done: impl FnOnce(Option<O::Reply>) + 'static,
    ) where
        O: Operation + Into<ViewerRequest>,
    {
        self.call_in(self.tasks, op, refused, done);
    }

    /// Submissions and edit completions answer the draft even after leaving,
    /// always on the viewer that made the request.
    pub(super) fn call_in<O>(
        &self,
        tasks: crate::page::Tasks,
        op: O,
        refused: impl Told + 'static,
        done: impl FnOnce(Option<O::Reply>) + 'static,
    ) where
        O: Operation + Into<ViewerRequest>,
    {
        let Some(viewer) = self.viewer() else {
            refused.tell(Some(Refusal::Disconnected.to_string()));
            return done(None);
        };
        refused.tell(None);
        tasks.spawn(async move {
            match viewer.call(op).await {
                Ok(reply) => done(Some(reply)),
                Err(refusal) => {
                    refused.tell(Some(refusal.to_string()));
                    done(None)
                }
            }
        });
    }

    /// The child this job runs, once the session has started it.
    pub fn child(&self, job: JobId) -> Option<AgentId> {
        self.outlines.with(|outlines| {
            outlines
                .iter()
                .find(|(_, outline)| outline.owner_job == Some(job))
                .map(|(agent, _)| agent.clone())
        })
    }

    pub fn name(&self, agent: &AgentId) -> String {
        let owner = self
            .outlines
            .with(|outlines| outlines.get(agent)?.owner_job);
        owner
            .and_then(|job| self.owner(job, |job| agent.display_name(Some(job))))
            .unwrap_or_else(|| agent.default_name())
    }

    /// What `read` reads of the job `job`, which runs a child agent, as the session last
    /// moved it.
    pub fn owner<T>(&self, job: JobId, read: impl FnOnce(&JobEnvelope) -> T) -> Option<T> {
        self.owners.with(|owners| {
            self.snapshot.with(|snapshot| {
                let live = snapshot.as_ref()?;
                (self.outlines).with(|outlines| outlines.owner(live, owners, &job).map(read))
            })
        })
    }

    /// The viewer the session is joined by, while it is.
    pub fn viewer(&self) -> Option<Viewer> {
        self.viewer.with_untracked(Clone::clone)
    }

    /// The viewer the session is joined by, tracked: what reads through it reads again as
    /// the session is joined again.
    pub fn joined(&self) -> Option<Viewer> {
        self.viewer.get()
    }

    async fn run(
        self,
        sessions: Sessions,
        session: SessionId,
        opened: Option<Viewer>,
        mut asked: mpsc::UnboundedReceiver<AgentId>,
    ) -> Result<(), Refusal> {
        let viewer = match opened {
            Some(viewer) => viewer,
            None => {
                sessions
                    .open(Opening::resume(session, Attendance::Attended))
                    .await?
            }
        };
        self.viewer.set(Some(viewer.clone()));
        self.facts.set(Some(viewer.facts().clone()));
        let mut begin = Some(Begin { choice: None });
        loop {
            let watched = self
                .watched
                .get_untracked()
                .unwrap_or_else(|| viewer.facts().root.clone());
            let page = load(&watched, Page::Last);
            let (snapshot, mut updates, outline, page) = if let Some(begin) = begin.take() {
                let (scope, visit) = viewer.visit(begin, page).await?;
                self.scope.set(scope);
                let (snapshot, updates, outline, page) = visit.observe().await?;
                (snapshot, updates, Either::Left(outline), Either::Left(page))
            } else {
                let (snapshot, updates) = viewer.observe().await?;
                (
                    snapshot,
                    updates,
                    Either::Right(viewer.call(Outline)),
                    Either::Right(viewer.call(page)),
                )
            };
            updates.watch(Some(&watched));
            // Read only jobs the old observation lost. Refresh them alongside the
            // outline and last page, before accepting updates from this observation.
            let released = self.snapshot.with_untracked(|held| {
                let windows = self.windows.read_untracked();
                held.iter()
                    .flat_map(|old| old.jobs.values())
                    .filter(|job| !snapshot.jobs.contains_key(&job.id) && windows.has(&job.agent))
                    .map(|job| job.id)
                    .collect::<Vec<_>>()
            });
            let refresh = async {
                if released.is_empty() {
                    Ok(Vec::new())
                } else {
                    viewer.call(JobViews(released)).await
                }
            };
            let (outlined, loaded, jobs) = future::try_join3(outline, page, refresh).await?;
            self.turns.set(Turns::read(&outlined.agents));
            let outlines = Outlines::read(outlined.agents);
            let owners = (outlined.owners.into_iter())
                .map(|job| (job.id, job))
                .collect();
            self.outlines.set(outlines);
            self.owners.set(owners);
            self.stop_pages();
            self.windows.update(|windows| {
                windows.unheld(jobs);
                if let Some(fresh) = window(watched, loaded) {
                    windows.show(fresh);
                }
            });
            self.snapshot.set(Some(snapshot));
            self.observed.update(|observed| *observed += 1);
            self.phase.set(Phase::Open);
            self.read_missed(viewer.clone());
            if let Followed::Ended = self.follow(&viewer, &mut updates, &mut asked).await {
                return Ok(());
            }
        }
    }

    /// Fold what the session sends and do what the screen asks until the stream ends:
    /// whether to observe the session again.
    async fn follow(
        &self,
        viewer: &Viewer,
        updates: &mut Updates,
        asked: &mut mpsc::UnboundedReceiver<AgentId>,
    ) -> Followed {
        loop {
            let next = {
                let update = pin!(updates.recv());
                match future::select(asked.next(), update).await {
                    Either::Left((agent, _)) => Err(agent),
                    Either::Right((update, _)) => Ok(update),
                }
            };
            match next {
                Ok(Ok(update)) => {
                    // Every update already waiting is folded in the same turn, so what is
                    // drawn from them is drawn again once for the lot, not once for each; then
                    // the page draws and the updates that came meanwhile wait for the next lot.
                    let mut update = Some(update);
                    while let Some(taken) = update {
                        if let Some(followed) = self.take(taken) {
                            return followed;
                        }
                        update = match updates.try_recv() {
                            Ok(next) => next,
                            Err(Missed::Lagged) => return Followed::Again,
                            Err(Missed::Closed(closure)) => {
                                self.closed(closure);
                                return Followed::Ended;
                            }
                            Err(Missed::Disconnected) => return Followed::Ended,
                        };
                    }
                    crate::page::wait(0).await;
                }
                Ok(Err(Missed::Lagged)) => return Followed::Again,
                Ok(Err(Missed::Closed(closure))) => {
                    self.closed(closure);
                    return Followed::Ended;
                }
                // The next connection joins the session again.
                Ok(Err(Missed::Disconnected)) | Err(None) => return Followed::Ended,
                Err(Some(mut agent)) => loop {
                    while let Ok(newer) = asked.try_recv() {
                        agent = newer;
                    }
                    if self.watched.read_untracked().as_ref() == Some(&agent) {
                        break;
                    }
                    let entries = self.snapshot.with_untracked(|snapshot| {
                        snapshot.as_ref()?.views.entries.get(&agent).copied()
                    });
                    if !self.resume(&agent, entries) {
                        // Only a different pick drops this read. Enter on the same row
                        // opens the conversation without starting its page again.
                        let mut changed =
                            asked.by_ref().filter(|next| future::ready(next != &agent));
                        let page = pin!(viewer.call(load(&agent, Page::Last)));
                        match future::select(changed.next(), page).await {
                            Either::Left((Some(newer), _)) => {
                                agent = newer;
                                continue;
                            }
                            Either::Left((None, _)) => return Followed::Ended,
                            Either::Right((Ok(loaded), _)) => {
                                let Some(fresh) = window(agent.clone(), loaded) else {
                                    break;
                                };
                                self.windows.update(|windows| windows.show(fresh));
                            }
                            Either::Right((Err(_), _)) if !viewer.connected() => {
                                return Followed::Ended;
                            }
                            Either::Right((Err(refusal), _)) => {
                                self.unwatched.set(Some(refusal.to_string()));
                                break;
                            }
                        }
                    }
                    self.leave_window();
                    updates.watch(Some(&agent));
                    self.read_missed(viewer.clone());
                    break;
                },
            }
        }
    }

    /// Read the records the window missed into it, a page at a time from where it ends,
    /// until nothing is missing.
    fn read_missed(&self, viewer: Viewer) {
        if self
            .windows
            .with_untracked(|w| w.current().and_then(Window::missed).is_none())
        {
            return;
        }
        let live = *self;
        self.pages.spawn(async move {
            loop {
                let wanted = live.windows.try_with_untracked(|window| {
                    let window = window.current()?;
                    Some((window.agent().clone(), window.missed()?))
                });
                let Some(Some((agent, from))) = wanted else {
                    return;
                };
                let page = from.checked_sub(1).map_or(Page::First, Page::After);
                let Ok(Loaded {
                    read: Read::Conversation(_, page),
                    jobs,
                    children,
                }) = viewer.call(load(&agent, page)).await
                else {
                    return;
                };
                live.windows.try_update(|window| {
                    if let Some(window) = window.current_mut() {
                        window.fill(*page, jobs, children);
                    }
                });
            }
        });
    }

    /// Fold one of the session's updates, or say how following ends where it lags.
    fn take(&self, update: skyhook_display::Update) -> Option<Followed> {
        match update {
            skyhook_display::Update::Event(event) => self.fold(event),
            skyhook_display::Update::Response(streamed) => {
                let folded = self.snapshot.try_update_untracked(|snapshot| {
                    let snapshot = snapshot.as_mut()?;
                    self.windows
                        .try_update_untracked(|windows| windows.streamed(snapshot, streamed))
                });
                match folded.flatten() {
                    Some(Err(Missed::Lagged)) => return Some(Followed::Again),
                    Some(Ok(true)) => self.responses.notify(),
                    _ => {}
                }
            }
        }
        None
    }

    /// Fold one of the session's events into the observation, the window and the outlines.
    fn fold(&self, event: skyhook_display::session::ObservedEvent) {
        self.events.notify();
        let record = match &event.event {
            RuntimeEvent::Record(record) => Some(record.clone()),
            _ => None,
        };
        let applied = self.snapshot.try_update(|snapshot| {
            let snapshot = snapshot.as_mut()?;
            let applied = self
                .windows
                .try_update_untracked(|windows| windows.apply(snapshot, event))?;
            let turn = record.as_ref().and_then(|record| {
                let activity = snapshot.activity.get(&record.agent)?;
                activity.state.is_busy().then_some(activity.since)
            });
            Some((applied, turn))
        });
        let Some(Some((applied, turn))) = applied else {
            return;
        };
        if let Some(record) = &record {
            let folds = self.folds.with_value(|folds| {
                folds
                    .iter()
                    .map(|(_, fold)| fold.clone())
                    .collect::<Vec<_>>()
            });
            for fold in folds {
                fold(record, &applied);
            }
        }
        let Some(record) = record else {
            if !applied.unheld.is_empty() {
                // An owner the session let go of stays as it left it.
                let owners: Vec<_> = (applied.unheld.iter())
                    .filter(|job| job.spec.role == skyhook_display::job::JobRole::Agent)
                    .map(|job| (job.id, job.clone()))
                    .collect();
                if !owners.is_empty() {
                    self.owners.update(|held| held.extend(owners));
                }
                self.windows
                    .update(|windows| windows.unheld(applied.unheld));
            }
            return;
        };
        let later = (self.outlines).try_maybe_update(|outlines| {
            let later = outlines.fold(&record).is_some();
            (later, later)
        });
        if later == Some(true) {
            self.snapshot.with_untracked(|snapshot| {
                let ledger = &snapshot.as_ref()?.requests;
                self.turns.update(|turns| turns.observe(&record, ledger));
                Some(())
            });
        }
        self.windows
            .update(|windows| windows.observe(&record, applied, turn));
    }

    fn refused(&self, refusal: Refusal) {
        match refusal {
            Refusal::Closed(closure) => self.closed(closure),
            refusal => self.phase.set(Phase::Refused(refusal.to_string())),
        }
    }

    /// What was viewed of the session closed, for `closure`: what the observation held going
    /// reads as reopening the session reads it.
    fn closed(&self, closure: Closure) {
        let closing = self
            .snapshot
            .with_untracked(|snapshot| Some(snapshot.as_ref()?.closing()));
        if let Some(closing) = closing {
            self.fold(closing);
        }
        self.phase.set(Phase::Closed(closure));
    }
}

/// Where a call's refusal is said: told why, or that nothing is refused as it is asked again.
pub trait Told {
    fn tell(&self, refused: Option<String>);
}

impl Told for RwSignal<Option<String>> {
    fn tell(&self, refused: Option<String>) {
        self.try_set(refused);
    }
}

enum Followed {
    Again,
    Ended,
}

fn load(agent: &AgentId, page: Page<u64>) -> Load {
    Load {
        agent: agent.clone(),
        want: Want::Conversation(page),
        page: PAGE,
        list: LIST,
    }
}

/// Each time `holds` comes to hold, counted, none while it does not.
fn counted(holds: impl Fn() -> bool + Send + Sync + 'static) -> Memo<Option<u64>> {
    let count = Memo::new(move |before: Option<&(bool, u64)>| {
        let (was, count) = before.copied().unwrap_or((false, 0));
        let now = holds();
        (now, count + u64::from(now && !was))
    });
    Memo::new(move |_| {
        let (now, count) = count.get();
        now.then_some(count)
    })
}

/// The window `loaded`, a transcript page of `agent`'s, opens.
fn window(agent: AgentId, loaded: Loaded) -> Option<Window> {
    match loaded.read {
        Read::Conversation(_, page) => {
            Some(Window::opened(agent, *page, loaded.jobs, loaded.children))
        }
        _ => None,
    }
}
