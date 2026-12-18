//! What an agent running a configured mode is told.
use skyhook_base::{
    decode::Decode,
    newtype::{Blank, Prose},
};
use skyhook_display::config::mode::Written;

/// What an agent running in a mode is told.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Instructions {
    /// Configured text, used as written.
    Text(Prose),
    /// A template of the host's prompts, rendered for each agent that enters the mode.
    Template(crate::prompts::TemplateName),
}

impl std::str::FromStr for Instructions {
    type Err = Blank;

    fn from_str(text: &str) -> Result<Self, Blank> {
        text.parse().map(Self::Text)
    }
}

/// Configuration spells only text.
impl Decode for Instructions {
    fn decode(
        node: &skyhook_base::decode::Node,
        cx: &mut skyhook_base::decode::Context,
    ) -> Option<Self> {
        Prose::decode(node, cx).map(Self::Text)
    }

    fn describe(reach: skyhook_base::decode::Reach) -> skyhook_base::decode::Shape {
        Prose::describe(reach)
    }
}

impl Written for Instructions {
    fn written(&self) -> Option<&Prose> {
        match self {
            Self::Text(text) => Some(text),
            Self::Template(_) => None,
        }
    }
}
