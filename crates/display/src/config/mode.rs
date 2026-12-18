//! Modes: named permission presets, as configured and as an agent runs them.
use serde::{Deserialize, Serialize};
use skyhook_base::{
    decode::Decode,
    newtype::{Blank, Prose, nonblank},
    string_newtype,
};

use crate::tool::policy::{Capability, CapabilitySet, ModeCapabilities};

string_newtype! {
    /// The name a mode is declared under and selected by.
    #[derive(PartialOrd, Ord)]
    pub struct ModeName(Blank) = |name| nonblank("mode name", name);
}

/// A named permission preset as configured. Interaction is supplied by the runtime host,
/// never listed. Its instructions may be a host template; an agent runs its [`Edition`].
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Decode)]
#[serde(deny_unknown_fields, bound(deserialize = "I: Deserialize<'de>"))]
#[decode(bound = "I: Decode")]
pub struct Mode<I> {
    #[decode(label = "Capabilities")]
    pub capabilities: ModeCapabilities,
    /// Added to the system prompt of an agent running in the mode.
    #[decode(label = "Instructions", writing = Document)]
    pub instructions: Option<I>,
    /// Describes the mode to agents choosing one for a child; without it they cannot.
    #[decode(label = "Hint", writing = Words)]
    pub hint: Option<Prose>,
    /// Describes the mode to people choosing one; no model reads it.
    #[decode(label = "Description", writing = Words)]
    pub description: Option<Prose>,
}

/// A mode as an agent entering it runs it, and the journal keeps it: its instructions
/// as they rendered for that agent. It holds only what an agent is sent or offered, so a
/// configured mode differing in anything else enters as the same edition.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Edition {
    pub capabilities: ModeCapabilities,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<Prose>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<Prose>,
}

/// Instructions as they are written out.
pub trait Written {
    /// Their text; a host's template is not configuration, so it has none.
    fn written(&self) -> Option<&Prose>;
}

impl<I: Written> Serialize for Mode<I> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct Spelled<'a> {
            capabilities: &'a ModeCapabilities,
            #[serde(skip_serializing_if = "Option::is_none")]
            instructions: Option<&'a Prose>,
            #[serde(skip_serializing_if = "Option::is_none")]
            hint: Option<&'a Prose>,
            #[serde(skip_serializing_if = "Option::is_none")]
            description: Option<&'a Prose>,
        }
        let spelled = Spelled {
            capabilities: &self.capabilities,
            instructions: self.instructions.as_ref().and_then(I::written),
            hint: self.hint.as_ref(),
            description: self.description.as_ref(),
        };
        spelled.serialize(serializer)
    }
}

impl<I> Mode<I> {
    /// What people choosing the mode are shown of it: its description, else its hint.
    #[must_use]
    pub fn shown(&self) -> Option<&Prose> {
        self.description.as_ref().or(self.hint.as_ref())
    }

    /// The most any agent of a session whose root runs in `modes` can hold: every
    /// capability they grant, and interaction where someone can be `asked`.
    #[must_use]
    pub fn ceiling<'a>(modes: impl IntoIterator<Item = &'a Self>, asked: bool) -> CapabilitySet
    where
        I: 'a,
    {
        let listed = modes.into_iter().flat_map(|mode| mode.capabilities.iter());
        let mut ceiling: CapabilitySet = listed.cloned().collect();
        if asked {
            ceiling.insert(Capability::Interactive);
        }
        ceiling
    }

    /// What the mode grants an agent under `ceiling` that may delegate
    /// `available_depth` deep: its capabilities within the ceiling, interaction
    /// wherever the ceiling has it, and no agents without depth to give.
    #[must_use]
    pub fn grants(&self, ceiling: &CapabilitySet, available_depth: usize) -> CapabilitySet {
        let mut granted = self.capabilities.set() & ceiling;
        if ceiling.contains(&Capability::Interactive) {
            granted.insert(Capability::Interactive);
        }
        granted.for_agent(available_depth)
    }

    /// Whether an agent holding `held` may give a child this mode: it may start children,
    /// the mode carries a hint, and it grants nothing the agent lacks.
    #[must_use]
    pub fn offered_to(&self, held: &CapabilitySet) -> bool {
        let holds = |capability: &Capability| held.contains(capability);
        holds(&Capability::Agents) && self.hint.is_some() && self.capabilities.iter().all(holds)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A mode is offered to an agent that may start children when it carries a hint and
    /// grants nothing the agent lacks; an agent with no depth to give is offered none.
    #[test]
    fn a_hinted_mode_within_what_a_delegating_agent_holds_is_offered() {
        let reading: CapabilitySet = [Capability::Read].into_iter().collect();
        let mode = Mode::<Prose> {
            capabilities: reading.try_into().unwrap(),
            instructions: None,
            hint: Some("Reads".parse().unwrap()),
            description: None,
        };
        let delegating: CapabilitySet =
            [Capability::Read, Capability::Agents].into_iter().collect();
        assert!(mode.offered_to(&delegating));
        assert!(!mode.offered_to(&delegating.for_agent(0)));
        let unhinted = Mode {
            hint: None,
            ..mode.clone()
        };
        assert!(!unhinted.offered_to(&delegating));
        let only_delegating = [Capability::Agents].into_iter().collect();
        assert!(!mode.offered_to(&only_delegating));
    }

    #[test]
    fn a_mode_shows_people_its_description_else_its_hint() {
        let hinted = Mode::<Prose> {
            capabilities: CapabilitySet::empty().try_into().unwrap(),
            instructions: None,
            hint: Some("Reads".parse().unwrap()),
            description: None,
        };
        assert_eq!(hinted.shown(), hinted.hint.as_ref());
        let described = Mode {
            description: Some("Looks around".parse().unwrap()),
            ..hinted.clone()
        };
        assert_eq!(described.shown(), described.description.as_ref());
        let bare = Mode {
            hint: None,
            ..hinted
        };
        assert_eq!(bare.shown(), None);
    }
}
