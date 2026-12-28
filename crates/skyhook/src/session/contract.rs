//! What the journal leaves of each agent's contract: its profile, mode, the delegation it
//! is offered, location and latest agent model context, and each mode's and delegation's
//! latest edition. The root's is held from the session's opening and a child's only
//! while its loop runs; a parked child's is read again from the records its state names.
use std::{collections::HashMap, hash::Hash, sync::Arc};

use crate::session::{CoreState, SessionError, SessionStore};
use crate::tool::catalog::ChildOffer;
use skyhook_display::config::delegation::{Delegates, DelegationName, ModelChoice};
use skyhook_display::config::mode::ModeName;
use skyhook_display::identity::AgentId;
use skyhook_display::session::{
    Edited, EventRecord, ModelContext, ModelPurpose, ProfileSnapshot, RecordSeq, SessionEvent,
    TurnFailure,
};
use skyhook_display::{config::mode::Edition, tool::policy::CapabilitySet};
use skyhook_tools::target::ExecutionLocation;

/// The contracts the session holds, and the latest journaled editions.
#[derive(Default)]
pub(crate) struct Contracts {
    held: HashMap<AgentId, Journaled>,
    pub(crate) editions: Editions,
}

/// Each mode's and each delegation's latest journaled edition.
#[derive(Default)]
pub(crate) struct Editions {
    pub(crate) modes: Latest<ModeName, Edition>,
    pub(crate) delegations: Latest<DelegationName, Delegates>,
}

/// What an agent's journal leaves of its contract that its loop, its owner and the
/// host read.
#[derive(Clone)]
pub(crate) struct Journaled {
    pub(crate) contract: Contract,
    /// The highest child index it has started or reserved. A launch the session
    /// refuses leaves its index unused.
    children: u32,
}

/// The contract an agent runs under. A journaled one is its start, latest applied
/// profile, and its latest agent model context; its grants are its state's.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Contract {
    pub(crate) profile: ProfileSnapshot,
    pub(crate) mode: Option<AppliedMode>,
    /// What it is offered for its children: none on a model alone.
    pub(crate) delegation: Option<AppliedDelegation>,
    pub(crate) location: ExecutionLocation,
    /// The last context for request record deduplication, never an input to a launch.
    pub(crate) context: Option<Arc<(RecordSeq, ModelContext)>>,
}

impl Contract {
    /// What it runs on, as a person selects it: its delegation, or its model alone.
    pub(crate) fn choice(&self) -> ModelChoice {
        match &self.delegation {
            Some(delegation) => ModelChoice::Delegation(delegation.name.clone()),
            None => ModelChoice::Model(self.profile.name.clone()),
        }
    }
}

/// Something named as an agent runs it: the edition it was applied under, which the
/// configuration may since have changed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Applied<N, E> {
    pub(crate) name: N,
    pub(crate) definition: Arc<E>,
}

/// A mode as an agent runs it.
pub(crate) type AppliedMode = Applied<ModeName, Edition>;

/// A delegation as an agent is offered it.
pub(crate) type AppliedDelegation = Applied<DelegationName, Delegates>;

impl<N: Clone, E: Clone> Applied<N, E> {
    /// The journal form of applying it, which records its definition only when
    /// that is a new edition.
    pub(crate) fn selection(&self) -> Edited<N, E> {
        Edited {
            name: self.name.clone(),
            definition: Some(E::clone(&self.definition)),
        }
    }
}

/// Each name's latest journaled edition.
pub(crate) struct Latest<N, E>(HashMap<N, Arc<E>>);

impl<N, E> Default for Latest<N, E> {
    fn default() -> Self {
        Self(HashMap::new())
    }
}

impl<N: Clone + Eq + Hash, E: Clone + PartialEq> Latest<N, E> {
    /// The edition `selection` applies: the one it records, or its name's latest.
    fn apply(&mut self, selection: Option<&Edited<N, E>>) -> Option<Applied<N, E>> {
        let selection = selection?;
        if let Some(definition) = &selection.definition {
            (self.0).insert(selection.name.clone(), definition.clone().into());
        }
        Some(Applied {
            name: selection.name.clone(),
            definition: self.0.get(&selection.name)?.clone(),
        })
    }

    /// The latest journaled edition of `name`.
    pub(crate) fn edition(&self, name: &N) -> Option<&E> {
        self.0.get(name).map(|edition| &**edition)
    }

    /// Have `edited` name its latest edition where it defines that edition, the latest
    /// as of the editions `pending` records before it in the same append; else it records
    /// the next, which `pending` then holds.
    pub(crate) fn deduplicate(&self, pending: &mut HashMap<N, E>, edited: &mut Edited<N, E>) {
        let Some(definition) = &edited.definition else {
            return;
        };
        let latest = (pending.get(&edited.name)).or_else(|| self.edition(&edited.name));
        if latest == Some(definition) {
            edited.definition = None;
        } else {
            pending.insert(edited.name.clone(), definition.clone());
        }
    }
}

/// An agent's journaled contract, the grants its state holds, and why its last turn
/// stopped short of an answer, if it did.
pub(crate) struct Recorded {
    pub(crate) journaled: Journaled,
    pub(crate) available_depth: usize,
    pub(crate) capabilities: CapabilitySet,
    pub(crate) stopped: Option<TurnFailure>,
}

impl Contracts {
    /// Read every edition but hold only the contract whose loop is opening.
    fn read(records: &[Arc<EventRecord>], children: u32, opens: impl Fn(&AgentId) -> bool) -> Self {
        let mut contracts = Self::default();
        for record in records {
            contracts.fold(record, opens(&record.agent).then_some(children));
        }
        contracts
    }

    /// What the session opens to: the root's contract and the latest editions.
    pub(crate) fn opened(records: &[Arc<EventRecord>], children: u32) -> Self {
        Self::read(records, children, |agent| agent.depth() == 0)
    }

    pub(crate) fn observe(&mut self, record: &EventRecord) {
        self.fold(record, Some(0));
    }

    /// Every start counts in its parent's children. Only one whose loop starts
    /// now needs its own contract held.
    fn fold(&mut self, record: &EventRecord, children: Option<u32>) {
        let agent = &record.agent;
        match &record.event {
            SessionEvent::AgentStarted {
                profile,
                location,
                mode,
                delegation,
                ..
            } => {
                let mode = self.editions.modes.apply(mode.as_ref());
                let delegation = self.editions.delegations.apply(delegation.as_ref());
                if let (Some(parent), Some(index)) = (agent.parent(), agent.path().last())
                    && let Some(parent) = self.held.get_mut(&parent)
                {
                    parent.children = parent.children.max(*index);
                }
                if let Some(children) = children {
                    let contract = Contract {
                        profile: profile.clone(),
                        mode,
                        delegation,
                        location: location.clone(),
                        context: None,
                    };
                    self.held
                        .insert(agent.clone(), Journaled { contract, children });
                }
            }
            SessionEvent::ModeChanged { mode, .. } => {
                let mode = self.editions.modes.apply(Some(mode));
                if let Some(held) = self.held.get_mut(agent) {
                    held.contract.mode = mode;
                    held.contract.context = None;
                }
            }
            SessionEvent::ModelChanged {
                profile,
                delegation,
            } => {
                let delegation = self.editions.delegations.apply(delegation.as_ref());
                if let Some(held) = self.held.get_mut(agent) {
                    held.contract.profile.clone_from(profile);
                    held.contract.delegation = delegation;
                }
            }
            SessionEvent::ModelContext { context }
                if context.purpose == ModelPurpose::Agent
                    && let Some(held) = self.held.get_mut(agent) =>
            {
                held.contract.context = Some(Arc::new((record.sequence, context.clone())));
            }
            _ => {}
        }
    }

    /// `agent`'s contract, while it is held.
    pub(crate) fn get(&self, agent: &AgentId) -> Option<&Contract> {
        self.held.get(agent).map(|held| &held.contract)
    }

    /// The agents whose contracts are held.
    pub(crate) fn agents(&self) -> impl Iterator<Item = &AgentId> {
        self.held.keys()
    }

    /// Reserve `parent`'s next child id, while its contract is held.
    pub(crate) fn next_child(&mut self, parent: &AgentId) -> Option<AgentId> {
        let held = self.held.get_mut(parent)?;
        held.children = held.children.saturating_add(1);
        Some(parent.child(held.children))
    }

    /// Hold `agent`'s contract as its loop starts: `read` for one that resumes, unless
    /// that is held, as the root's always is.
    pub(crate) fn hold(&mut self, agent: &AgentId, read: Option<Journaled>) {
        if let Some(read) = read {
            self.held.entry(agent.clone()).or_insert(read);
        }
    }

    /// Let go of a child's contract once its loop is gone.
    pub(crate) fn release(&mut self, agent: &AgentId) {
        if agent.parent().is_some() {
            self.held.remove(agent);
        }
    }
}

impl SessionStore {
    /// What `agent` may give its children: the models its held contract offers it, and
    /// the depth its running loop has.
    pub(crate) fn offered(&self, agent: &AgentId) -> ChildOffer {
        self.read(|state: &CoreState| {
            let contract = state.contracts.get(agent);
            let delegation = contract.and_then(|contract| contract.delegation.as_ref());
            let running = state.agents.get(agent);
            ChildOffer {
                delegates: delegation.map(|delegation| delegation.definition.clone()),
                available_depth: running.map_or(0, |facts| facts.available_depth),
            }
        })
    }

    /// What `agent`'s journal leaves of its contract and grants, and why its last turn
    /// stopped short of an answer, if it did; none for an agent it never started. A
    /// contract that is not held is read from the records the agent's state names.
    pub(crate) async fn contract(&self, agent: &AgentId) -> Result<Option<Recorded>, SessionError> {
        let read = self.read(|state| {
            let started = state.agent_states.get(agent)?;
            let held = state.contracts.held.get(agent).cloned().ok_or_else(|| {
                let context = state.requests.context(agent, ModelPurpose::Agent);
                ([started.profiled, started.granted], context)
            });
            let stopped = started.stopped(agent, &state.requests);
            Some((
                held,
                started.available_depth,
                started.capabilities.clone(),
                stopped,
            ))
        });
        let Some((held, available_depth, capabilities, stopped)) = read else {
            return Ok(None);
        };
        let journaled = match held {
            Ok(held) => held,
            Err((entries, context)) => {
                let (journal, id) = (self.journal(), agent.clone());
                let read = move || {
                    let records = journal.agent(&id, entries, context)?;
                    Ok::<_, SessionError>(records.and_then(|read| {
                        let mut contracts =
                            Contracts::read(&read.records, read.children, |agent| *agent == id);
                        contracts.held.remove(&id)
                    }))
                };
                let Some(held) = self.reads().hold(read).await? else {
                    return Ok(None);
                };
                held
            }
        };
        Ok(Some(Recorded {
            journaled,
            available_depth,
            capabilities,
            stopped,
        }))
    }
}
