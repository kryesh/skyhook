//! One agent's context window and independently owned provider conversation.

use crate::{
    agent::HarnessError,
    provider::{ProviderContext, ResponseStream},
    session::{OpenedHistory, Projection, Requested, SessionError, SessionStore},
};
use skyhook_display::identity::AgentId;
use skyhook_display::{
    provider::{
        model::{ModelProfile, StateMode},
        protocol::{ModelRequest, SystemSegment, Usage},
    },
    session::{
        CompactionTrigger, EventRecord, Message, ModelContext, ModelPurpose, ProfileSnapshot,
        RecordSeq, SessionEvent,
    },
};
use std::sync::{Arc, mpsc::Receiver};

/// The part of the context a selection replaces. The history and its feed
/// follow the agent, not the provider.
pub(super) struct Conversation {
    pub(super) profile: ProfileSnapshot,
    pub(super) provider: Option<Box<dyn ProviderContext>>,
}

/// Rendered for this opening, never taken from a past request.
pub(super) struct Surface {
    pub(super) system: Vec<SystemSegment>,
    pub(super) tools: Vec<Arc<skyhook_display::tool::ToolDefinition>>,
}

pub(super) struct AgentContext {
    pub profile: ProfileSnapshot,
    /// A reopened root can activate for writes without reaching its workspace.
    /// Its first selection prepares the surface before any request or compaction.
    pub(super) surface: Option<Surface>,
    pub projected: Projection,
    /// What serves its requests: none while the configuration no longer has its
    /// model, as only a reopened root's can be, until a selection replaces it.
    provider: Option<Box<dyn ProviderContext>>,
    /// The last request's blobs, which the next request reuses.
    pub blobs: skyhook_media::LoadedBlobs,
    /// What the agent's last completed response reported, which the next request
    /// compacts for, as of the last refresh.
    reported: Option<Usage>,
    /// The agent's latest request and the state ending its tail, which its response
    /// carries.
    requested: Requested,
    /// The last journal sequence reflected in `projected`.
    through: RecordSeq,
    /// The agent's records its history folds, applied after `through`.
    feed: Receiver<Arc<EventRecord>>,
}

impl AgentContext {
    pub async fn open(
        agent: &AgentId,
        conversation: Conversation,
        surface: Option<Surface>,
        store: &SessionStore,
    ) -> Result<(Self, bool), SessionError> {
        let OpenedHistory {
            projection,
            images,
            through,
            feed,
        } = store.open_history(agent).await?;
        let context = Self {
            profile: conversation.profile,
            surface,
            projected: projection,
            provider: conversation.provider,
            blobs: Default::default(),
            reported: None,
            requested: None,
            through,
            feed,
        };
        Ok((context, images))
    }

    pub(super) fn install(&mut self, conversation: Conversation) {
        self.profile = conversation.profile;
        self.provider = conversation.provider;
    }

    /// The provider context serving the agent's model, unless the configuration
    /// no longer has that model.
    pub fn provider(&mut self) -> Result<&mut dyn ProviderContext, HarnessError> {
        match &mut self.provider {
            Some(provider) => Ok(provider.as_mut()),
            None => Err(HarnessError::UnknownModel(self.profile.name.clone())),
        }
    }

    /// No refresh or selection runs between attempts. The projection and surface
    /// still build the same request, and the cache holds exactly its loaded blobs.
    pub(super) fn retry(
        &mut self,
        mut request: ModelRequest,
    ) -> Result<ResponseStream, HarnessError> {
        request.blobs = self.blobs.clone();
        Ok(self.provider()?.invoke(request))
    }

    /// The last journal sequence the history reflects.
    pub fn through(&self) -> RecordSeq {
        self.through
    }

    /// Fold what the journal committed for the agent since the last refresh, from any
    /// producer. A compaction replaces the history. Returns whether it needs images.
    pub async fn refresh(
        &mut self,
        store: &SessionStore,
        agent: &AgentId,
    ) -> Result<bool, SessionError> {
        // Read first: the feed then holds every record it takes through `applied`, and
        // the agent's other records change nothing the context folds.
        let applied = store.applied();
        let mut compacted = false;
        for record in self.feed.try_iter() {
            self.through = record.sequence;
            match &record.event {
                SessionEvent::Compaction { .. } => compacted = true,
                _ => self.projected.apply(&mut self.requested, &record),
            }
        }
        self.through = self.through.max(applied);
        if compacted {
            (self.projected, _) = store.history(agent, self.through).await?;
        }
        Ok(store.read(|state| {
            self.reported = state
                .agent_states
                .get(agent)
                .and_then(|row| row.reported)
                .map(|(_, usage)| usage);
            state
                .agents
                .get(agent)
                .is_some_and(|facts| facts.last_image.is_some())
        }))
    }

    /// Whether the profile sends the runtime state. A persisting profile commits it to
    /// history instead, before the request.
    pub fn sends_state(&self) -> bool {
        !matches!(self.profile.profile.state_mode, StateMode::None)
    }

    pub(super) fn surface(&self) -> &Surface {
        self.surface
            .as_ref()
            .expect("a selection precedes a request")
    }

    /// The next request as the provider receives it, with the context to journal.
    pub fn request(&mut self, tail: Option<&Message>) -> (ModelContext, ModelRequest) {
        let surface = self.surface();
        let model = ModelContext {
            purpose: ModelPurpose::Agent,
            profile: self.profile.clone(),
            system: surface.system.clone(),
            tools: surface.tools.clone(),
            response_schema: None,
        };
        let request = ModelRequest {
            context: self.projected.context(tail),
            ..model.template()
        };
        (model, request)
    }

    /// The reported occupancy the next request compacts for first, if over the threshold:
    /// the completed response's, including cached input and generated output.
    pub fn compaction_due(&self) -> Option<CompactionTrigger> {
        let tokens = self.reported?.occupancy()?;
        needs_compaction(&self.profile.profile, tokens)
            .then_some(CompactionTrigger::Occupancy(tokens))
    }
}

/// The share of the input budget (the context window less the output reserve), as a
/// fraction, whose reported use compacts it.
const COMPACTION_THRESHOLD: (u128, u128) = (9, 10);

fn needs_compaction(profile: &ModelProfile, tokens: u64) -> bool {
    let (numerator, denominator) = COMPACTION_THRESHOLD;
    let budget = profile.max_context.get() - profile.max_output.get();
    u128::from(tokens) * denominator >= u128::from(budget) * numerator
}

#[cfg(test)]
mod tests {
    use super::super::*;
    use crate::agent::tests::*;
    use crate::agent::tests::{Requests, Script, Step, answer, open_session, send, test_harness};
    use skyhook_display::provider::{ProviderErrorKind, protocol::ContextId};

    #[test]
    fn completed_usage_compacts_at_ninety_percent_after_reserving_configured_output() {
        // Leave at most a tenth of the budget unused, rounding the spare tokens down.
        for budget in (1..=100).chain([111_616, 128_000, 128_001, u64::MAX - 1]) {
            let threshold = budget - budget / 10;
            let max_output = (u64::MAX - budget).min(16_384);
            let capacity = budget + max_output;
            let profile = ModelProfile {
                max_context: crate::tests::limit(capacity),
                max_output: crate::tests::limit(max_output),
                ..crate::tests::profile("test", false)
            };
            // Cache writes are already included in input and must not count twice.
            let total = |tokens: u64| {
                let third = tokens / 3;
                let usage = Usage::prompted(third, third, third, tokens - 2 * third);
                usage.occupancy().unwrap()
            };
            for tokens in [threshold - 1, threshold, threshold + 1] {
                assert_eq!(
                    super::needs_compaction(&profile, total(tokens)),
                    tokens >= threshold,
                    "{capacity} {max_output:?} {tokens}"
                );
            }
        }
        // Each partial sum overflows a u64; a wrapped total would be tiny.
        for overflow in [tests::usage(u64::MAX, 1, 0), tests::usage(u64::MAX, 0, 1)] {
            assert_eq!(overflow.occupancy(), Some(u64::MAX));
        }
    }

    #[tokio::test]
    async fn cancelled_and_failed_children_release_their_context() {
        let root = tempfile::tempdir().unwrap();
        let steps = [
            Step::new(answer("done")).gated(),
            Step::new(answer("done")),
            Step::fail(ProviderErrorKind::Protocol.error("not retried")),
            Step::new(answer("done")),
        ];
        let script = Script::new(steps, &Requests::default());
        let sessions = root.path().join("sessions");
        let harness = test_harness(root.path(), &sessions, script.clone()).await;
        let session = open_session(&harness).await;
        let root_context = ContextId::from(&session.root);
        let jobs = &session.runtime.jobs;
        for (index, fail) in [(1, false), (2, true)] {
            let child = session.root.child(index);
            let spec = skyhook_display::job::JobSpec {
                role: skyhook_display::job::JobRole::Agent,
                ..crate::tests::job_spec("agent")
            };
            let owner_job = jobs
                .create(&session.root, spec)
                .await
                .unwrap()
                .into_test_id();
            crate::agent::tests::spawn_child(&session, &child, owner_job).await;
            let (done, received) = oneshot::channel();
            let input = crate::agent::tests::input("work", Default::default(), Some(done));
            send(&session, &child, input).await;
            if !fail {
                script.request(0).await;
                session.runtime.interrupt_tree(&child).await;
            }
            assert!(received.await.unwrap().is_err());
            // A cancelled child's loop ends; a failed one parks, and its retry
            // opens a context again from its history.
            script.released(&ContextId::from(&child)).await;
            session.prompt("root still usable").await.unwrap();
        }
        assert_eq!(script.opened.load(Ordering::SeqCst), 3);
        session.shutdown().await.unwrap();
        script.released(&root_context).await;
    }
}
