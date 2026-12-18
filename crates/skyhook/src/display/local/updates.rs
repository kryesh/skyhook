//! A viewer's stream of its session's updates, taken in this process.
use super::Viewer;
use crate::display::subscription;
use crate::display::{Observation, Updates as Stream};
use crate::session::{self, Responses};
use skyhook_display::identity::AgentId;
use skyhook_display::session::{ObservedEvent, RequestSeq, RuntimeEvent, SessionPhase};
use skyhook_display::{Closure, Missed, Refusal, Streamed, Update};
use std::collections::{HashSet, VecDeque};
use tokio::sync::{
    broadcast::{
        self,
        error::{RecvError, TryRecvError},
    },
    watch,
};

/// One viewer's [stream](Stream) taken in this process, straight from its session: a
/// response of the agent watched is read as its notice is reached.
pub struct Updates {
    responses: Responses,
    published: Published,
    backlog: Backlog,
    watched: Option<AgentId>,
    /// The agents whose responses streamed while another was watched.
    unread: HashSet<AgentId>,
    /// What the viewer holds of each streaming response, until a record of its agent
    /// is yielded: what streams into it next is sent as it grew.
    sent: session::Sent,
    /// Why what the viewer viewed of its session closed, once it has, which ends the
    /// stream.
    ending: watch::Receiver<Option<Closure>>,
}

enum Published {
    Following(broadcast::Receiver<ObservedEvent>),
    /// Updates were lost, so what the session publishes no longer follows what the
    /// stream yielded.
    Lost,
}

#[derive(Default)]
struct Backlog {
    queue: VecDeque<ObservedEvent>,
    /// The responses a queued notice tells of, with no record of their agent behind it.
    told: HashSet<(AgentId, RequestSeq)>,
}

impl Backlog {
    fn push(&mut self, event: ObservedEvent) {
        match &event.event {
            // The read that answers the queued notice has what streamed until then.
            RuntimeEvent::ResponseChanged { agent, request } => {
                if !self.told.insert((agent.clone(), *request)) {
                    return;
                }
            }
            // A record can replace what its agent's responses fold to: a notice behind
            // it tells of news, read in its own place.
            RuntimeEvent::Record(record) if !self.told.is_empty() => {
                self.told.retain(|(agent, _)| agent != &record.agent);
            }
            _ => {}
        }
        self.queue.push_back(event);
    }
}

impl Viewer {
    /// The session's live part and the stream of what follows it. It copies only what
    /// the session holds live, so it costs the same however long the session is.
    pub async fn observe(&self) -> Result<Observation, Refusal> {
        self.ended()?;
        let store = self.session().store();
        let (session::Observation { snapshot, updates }, sent) = store.observe_streams();
        let updates = Stream::Local(Updates {
            responses: store.responses(),
            published: Published::Following(updates),
            backlog: Backlog::default(),
            watched: None,
            unread: HashSet::new(),
            sent,
            ending: self.open().ending.clone(),
        });
        Ok(Observation { snapshot, updates })
    }
}

impl Updates {
    /// The next update, once there is one. Cancelling it loses nothing.
    pub async fn recv(&mut self) -> Result<Update, Missed> {
        loop {
            if let Some(update) = self.try_recv()? {
                return Ok(update);
            }
            let Published::Following(published) = &mut self.published else {
                return Err(Missed::Lagged);
            };
            let published = tokio::select! {
                missed = subscription::ending(&mut self.ending) => return Err(missed),
                published = published.recv() => published,
            };
            match published {
                Ok(event) => self.backlog.push(event),
                Err(RecvError::Closed) => return Err(subscription::closed(&self.ending)),
                Err(RecvError::Lagged(_)) => return Err(self.lose()),
            }
        }
    }

    pub fn try_recv(&mut self) -> Result<Option<Update>, Missed> {
        if let Some(closure) = *self.ending.borrow() {
            return Err(Missed::Closed(closure));
        }
        loop {
            if self.backlog.queue.is_empty() {
                self.fill()?;
            }
            let Some(event) = self.backlog.queue.pop_front() else {
                return Ok(None);
            };
            // A failure replaces the session's state with what reopening shows, which no
            // update carries: what the viewer holds follows the session no more.
            if let RuntimeEvent::Phase(SessionPhase::Failed(_)) = event.event {
                return Err(self.lose());
            }
            if let Some(update) = self.present(event) {
                return Ok(Some(update));
            }
        }
    }

    /// Present `agent`'s responses, or none while no conversation is in view. Returns
    /// the responses of a newly watched agent if any streamed while it was not, read
    /// now, so the frame that first shows the agent is not behind.
    pub fn watch(&mut self, agent: Option<&AgentId>) -> Vec<Streamed> {
        if self.watched.as_ref() == agent {
            return Vec::new();
        }
        self.watched = agent.cloned();
        let Some(agent) = agent.filter(|agent| self.unread.remove(*agent)) else {
            return Vec::new();
        };
        let streamed = |(request, change)| Streamed {
            agent: agent.clone(),
            request,
            change,
        };
        (self.responses.of(agent, &mut self.sent).into_iter())
            .map(streamed)
            .collect()
    }

    fn fill(&mut self) -> Result<(), Missed> {
        let Published::Following(published) = &mut self.published else {
            return Err(Missed::Lagged);
        };
        loop {
            match published.try_recv() {
                Ok(event) => self.backlog.push(event),
                Err(TryRecvError::Empty) => return Ok(()),
                // What it published before closing is still yielded.
                Err(TryRecvError::Closed) if !self.backlog.queue.is_empty() => return Ok(()),
                Err(TryRecvError::Closed) => return Err(subscription::closed(&self.ending)),
                Err(TryRecvError::Lagged(_)) => return Err(self.lose()),
            }
        }
    }

    fn lose(&mut self) -> Missed {
        self.published = Published::Lost;
        self.backlog = Backlog::default();
        Missed::Lagged
    }

    /// What the viewer is told of `event`: a response in place of the notice that it
    /// changed, read as the notice is reached, and nothing for a response out of view
    /// or already gone, which updates of its own say.
    fn present(&mut self, event: ObservedEvent) -> Option<Update> {
        let ObservedEvent { revision, event } = event;
        let request = match event {
            RuntimeEvent::ResponseChanged { agent, request } => (agent, request),
            event => {
                // What the record folds to can replace what the viewer holds.
                if let RuntimeEvent::Record(record) = &event {
                    self.sent.retain(|(agent, _), _| agent != &record.agent);
                }
                return Some(Update::Event(ObservedEvent { revision, event }));
            }
        };
        self.backlog.told.remove(&request);
        if self.watched.as_ref() != Some(&request.0) {
            self.unread.insert(request.0);
            return None;
        }
        let change = self.responses.read(&request, &mut self.sent)?;
        let (agent, request) = request;
        Some(Update::Response(Streamed {
            agent,
            request,
            change,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::display::local::tests::{new, sessions};
    use crate::tests::bounded;
    use skyhook_display::Attendance::Attended;
    use skyhook_display::Change;
    use skyhook_display::Opening;
    use skyhook_display::provider::protocol::{BlockRef, ItemKind, ResponseEvent};
    use skyhook_display::session::{ObservationSnapshot, RecordSeq};

    const REQUEST: u64 = 7;

    /// Stream `text` into a response of `viewer`'s root.
    fn stream(viewer: &Viewer, text: &str) {
        stream_into(viewer, RecordSeq::new(REQUEST).request(), text);
    }

    fn stream_into(viewer: &Viewer, request: RequestSeq, text: &str) {
        let event = ResponseEvent::Delta {
            block: BlockRef::single("text"),
            kind: ItemKind::Text,
            text: text.into(),
        };
        let store = viewer.session().store();
        store.stream(&viewer.facts().root, request, event);
    }

    /// How a viewer read its response: the text it then holds, sent whole or as it grew.
    #[derive(Debug, PartialEq)]
    enum Read {
        Whole(String),
        Grew(String),
    }

    /// What a viewer holding `observed` takes of what its stream has to yield, folded
    /// into what it holds: each read of its response, and none for a record.
    fn taken(observed: &mut Observation) -> Vec<Option<Read>> {
        let mut taken = Vec::new();
        while let Some(update) = observed.updates.try_recv().unwrap() {
            taken.extend(fold(&mut observed.snapshot, update));
        }
        taken
    }

    fn fold(snapshot: &mut ObservationSnapshot, update: Update) -> Option<Option<Read>> {
        match update {
            Update::Event(event) => {
                let record = matches!(event.event, RuntimeEvent::Record(_));
                snapshot.apply(event);
                record.then_some(None)
            }
            Update::Response(Streamed {
                agent,
                request,
                change,
            }) => {
                let whole = matches!(change, Change::Whole(_));
                let key = (agent.clone(), request);
                snapshot.streamed(agent, request, change).unwrap();
                let text = snapshot.views.responses[&key].blocks()[0].text.clone();
                Some(Some(if whole {
                    Read::Whole(text)
                } else {
                    Read::Grew(text)
                }))
            }
        }
    }

    fn whole(text: &str) -> Option<Read> {
        Some(Read::Whole(text.into()))
    }

    fn grew(text: &str) -> Option<Read> {
        Some(Read::Grew(text.into()))
    }

    /// What `observed` holds of its response after each read its stream has to yield,
    /// however each was sent, and none for a record.
    fn held(observed: &mut Observation) -> Vec<Option<String>> {
        let read = |read: Read| match read {
            Read::Whole(text) | Read::Grew(text) => text,
        };
        taken(observed)
            .into_iter()
            .map(|taken| taken.map(read))
            .collect()
    }

    /// A response streaming for an agent out of view is never read, however much of
    /// it streams, so the session tells of it once; watching the agent reads it whole,
    /// and what streams from then on follows as it grew.
    #[tokio::test]
    async fn an_unwatched_agents_response_is_read_whole_once_it_is_watched() {
        let root = tempfile::tempdir().unwrap();
        let viewer = new(&sessions(root.path())).await;
        let agent = viewer.facts().root.clone();
        let mut told = viewer.session().store().observe().updates;
        let mut observed = viewer.observe().await.unwrap();
        for part in ["a", "b", "c"] {
            stream(&viewer, part);
            assert!(taken(&mut observed).is_empty());
        }
        let told = std::iter::from_fn(|| told.try_recv().ok());
        let notice =
            |update: &ObservedEvent| matches!(update.event, RuntimeEvent::ResponseChanged { .. });
        assert_eq!(told.filter(notice).count(), 1);
        let caught_up = observed.updates.watch(Some(&agent));
        let caught_up = caught_up.into_iter().map(Update::Response);
        let caught_up: Vec<_> =
            (caught_up.filter_map(|update| fold(&mut observed.snapshot, update))).collect();
        assert_eq!(caught_up, [whole("abc")]);
        stream(&viewer, "d");
        assert_eq!(taken(&mut observed), [grew("abcd")]);
        viewer.session().shutdown().await.unwrap();
    }

    /// One viewer's reads have the session tell every viewer of what streams next:
    /// another that gets to them later reads the response once. A notice behind a
    /// record of its agent is read again, in its own place, on both sides of the
    /// record, which can replace the response.
    #[tokio::test]
    async fn a_viewer_reads_a_response_once_however_often_the_session_tells_of_it() {
        let root = tempfile::tempdir().unwrap();
        let sessions = sessions(root.path());
        let first = new(&sessions).await;
        let agent = first.facts().root.clone();
        let session = first.facts().id;
        let second = bounded(sessions.open(Opening::resume(session, Attended)));
        let second = second.await.unwrap();
        let mut eager = first.observe().await.unwrap();
        let mut late = second.observe().await.unwrap();
        eager.updates.watch(Some(&agent));
        late.updates.watch(Some(&agent));
        let text = |text: &str| Some(text.to_owned());
        for grown in ["a", "ab", "abc"] {
            stream(&first, &grown[grown.len() - 1..]);
            assert_eq!(held(&mut eager), [text(grown)]);
        }
        assert_eq!(held(&mut late), [text("abc")]);
        stream(&first, "d");
        let noted = first.session().record_status(agent, "noted".into());
        noted.await.unwrap();
        stream(&first, "e");
        assert_eq!(held(&mut late), [text("abcde"), None, text("abcde")]);
        first.session().shutdown().await.unwrap();
    }

    /// A viewer that falls further behind than the session keeps for it is told so
    /// and yields nothing more; observed again, it goes on from the new snapshot, which
    /// holds its response whole, so what streams into it next follows as it grew.
    #[tokio::test]
    async fn a_lagged_viewer_observes_again_and_goes_on() {
        let root = tempfile::tempdir().unwrap();
        let viewer = new(&sessions(root.path())).await;
        let agent = viewer.facts().root.clone();
        let store = viewer.session().store();
        let publish = || {
            let agent = agent.clone();
            store.post(RuntimeEvent::TurnCompleted { agent });
        };
        let mut observed = viewer.observe().await.unwrap();
        observed.updates.watch(Some(&agent));
        stream(&viewer, "a");
        // More than the session keeps for a viewer that takes none of it.
        (0..4096).for_each(|_| publish());
        stream(&viewer, "b");
        let updates = &mut observed.updates;
        assert_eq!(bounded(updates.recv()).await.err(), Some(Missed::Lagged));
        assert_eq!(updates.try_recv().err(), Some(Missed::Lagged));
        let mut observed = viewer.observe().await.unwrap();
        observed.updates.watch(Some(&agent));
        let revision = observed.snapshot.revision;
        assert_eq!(revision, store.revision());
        publish();
        let Update::Event(next) = bounded(observed.updates.recv()).await.unwrap() else {
            panic!("the session published an event");
        };
        assert_eq!(next.revision, revision + 1);
        stream(&viewer, "c");
        assert_eq!(taken(&mut observed), [grew("abc")]);
        viewer.session().shutdown().await.unwrap();
    }

    /// A response replaced by a new attempt or by a journal failure, which no record
    /// the viewer has taken yet says, reaches the viewer as the session holds it from
    /// the first read after, though the replacement outgrew what it was sent.
    #[tokio::test]
    async fn a_replaced_response_reaches_a_viewer_as_the_session_holds_it() {
        use crate::session::tests::{attempt, profile, requested};
        use skyhook_display::session::{ModelPurpose, SessionEvent};
        for failure in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let viewer = new(&sessions(root.path())).await;
            let agent = viewer.facts().root.clone();
            let (session, store) = (viewer.session(), viewer.session().store());
            let journal = async |event| store.append(agent.clone(), event).await.unwrap();
            let context = crate::tests::model_context(ModelPurpose::Agent, profile());
            let context = journal(SessionEvent::ModelContext { context }).await;
            let request = journal(requested(context.sequence))
                .await
                .sequence
                .request();
            journal(attempt(request, 1)).await;
            let key = (agent.clone(), request);
            let mut observed = viewer.observe().await.unwrap();
            observed.updates.watch(Some(&agent));
            stream_into(&viewer, request, "abc");
            assert_eq!(held(&mut observed), [Some("abc".to_owned())]);
            // Its notice is read once the response was replaced.
            stream_into(&viewer, request, "d");
            if failure {
                let _refused = crate::session::tests::refuse(store, "BEFORE INSERT ON entry");
                let noted = session.record_status(agent.clone(), "noted".into());
                assert!(noted.await.is_err());
            } else {
                journal(attempt(request, 2)).await;
            }
            stream_into(&viewer, request, "wxyz1");
            let fresh = viewer.observe().await.unwrap().snapshot.views.responses;
            let blocks = |responses: &skyhook_display::session::Views| {
                (responses.responses.get(&key)).map(|response| response.blocks().to_vec())
            };
            let read = observed.updates.try_recv().unwrap().unwrap();
            fold(&mut observed.snapshot, read);
            let fresh = fresh.get(&key).map(|response| response.blocks().to_vec());
            assert_eq!(blocks(&observed.snapshot.views), fresh, "failure {failure}");
            // What a failed session's viewer holds past its failure is
            // `a_viewer_of_a_failed_session_holds_what_observing_it_afresh_does`'s.
            if !failure {
                taken(&mut observed);
                assert_eq!(blocks(&observed.snapshot.views), fresh);
            }
        }
    }

    /// A journal failure replaces the session's state with what reopening shows, which
    /// no update carries, here a record its failing commit made durable and none of the
    /// response the viewer read before it: a viewer that applies what its stream yields, observing
    /// again where it is told it lagged, holds what observing the session afresh does.
    #[tokio::test]
    async fn a_viewer_of_a_failed_session_holds_what_observing_it_afresh_does() {
        use crate::session::tests::{attempt, profile, requested};
        use skyhook_display::session::{ModelPurpose, SessionEvent};
        let root = tempfile::tempdir().unwrap();
        let viewer = new(&sessions(root.path())).await;
        let agent = viewer.facts().root.clone();
        let (session, store) = (viewer.session(), viewer.session().store());
        let journal = async |event| store.append(agent.clone(), event).await.unwrap();
        let context = crate::tests::model_context(ModelPurpose::Agent, profile());
        let context = journal(SessionEvent::ModelContext { context }).await;
        let request = journal(requested(context.sequence))
            .await
            .sequence
            .request();
        journal(attempt(request, 1)).await;
        let mut observed = viewer.observe().await.unwrap();
        observed.updates.watch(Some(&agent));
        stream_into(&viewer, request, "abc");
        assert_eq!(held(&mut observed), [Some("abc".to_owned())]);
        let refused = crate::session::tests::refuse(store, "BEFORE INSERT ON entry");
        let noted = session.record_status(agent.clone(), "noted".into());
        assert!(noted.await.is_err());
        drop(refused);
        loop {
            match observed.updates.try_recv() {
                Ok(Some(update)) => drop(fold(&mut observed.snapshot, update)),
                Ok(None) => break,
                Err(Missed::Lagged) => {
                    observed = viewer.observe().await.unwrap();
                    observed.updates.watch(Some(&agent));
                }
                Err(missed) => panic!("the stream ended: {missed:?}"),
            }
        }
        let shown = |snapshot: &ObservationSnapshot| {
            let ObservationSnapshot {
                phase,
                revision,
                applied,
                last_activity,
                requests,
                views,
                ..
            } = snapshot.clone();
            (
                phase,
                revision,
                applied,
                last_activity,
                requests,
                views.entries,
                views.responses,
            )
        };
        let fresh = viewer.observe().await.unwrap().snapshot;
        assert!(fresh.phase.failure().is_some());
        assert_eq!(shown(&observed.snapshot), shown(&fresh));
    }

    /// What a long response costs a viewer that reads every delta of it grows with
    /// what streamed, not with what streamed times how often it was read: each read
    /// crosses as the same few bytes beside its own text, but for the offset it
    /// starts at, which is a few bytes wide at most.
    #[tokio::test]
    async fn each_read_of_a_growing_response_costs_only_what_grew() {
        use skyhook_display::wire::{Message, ServerMessage, StreamId};
        let root = tempfile::tempdir().unwrap();
        let viewer = new(&sessions(root.path())).await;
        let agent = viewer.facts().root.clone();
        let mut updates = viewer.observe().await.unwrap().updates;
        updates.watch(Some(&agent));
        let mut sizes = Vec::new();
        for _ in 0..256 {
            stream(&viewer, &"x".repeat(64));
            let update = updates.try_recv().unwrap().unwrap();
            let message = ServerMessage::Update {
                stream: StreamId(1),
                update,
            };
            sizes.push(Message::of(&message).unwrap().whole().len());
        }
        assert!(
            sizes[1..].iter().all(|size| size - sizes[1] <= 4),
            "{sizes:?}"
        );
        viewer.session().shutdown().await.unwrap();
    }
}
