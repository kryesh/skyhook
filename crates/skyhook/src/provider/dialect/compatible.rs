//! Standards-following servers, which need only an endpoint. Each placement
//! dimension may still be selected in the entry, and any codec is admitted.

use super::{Dialect, DialectConfig, Scheme, Wire};
use crate::provider::{
    codec::{Codec, SchemaConstraint, StateRole, chat_completions, messages, responses},
    http::Transport,
};
use skyhook_display::provider::CodecName;
use skyhook_media::ImageLimits;

/// What servers in general accept of an image: 4096 px and 3.5 MiB.
pub(super) const IMAGES: ImageLimits = ImageLimits::new::<4096, { 7 * 512 * 1024 }>();

/// Provider-only options; request settings are declared separately.
pub type Options = crate::provider::settings::Empty;

crate::provider::settings::settings! {
    #[derive(Default)]
    pub struct Config => Patch {
        /// The role runtime state takes: `user` (default) sends it as user content;
        /// `system` needs a server that accepts system messages mid-conversation.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub state_role: Option<StateRole> => optional(StateRole), label = "State role",
    }
}

impl DialectConfig for Config {
    const CODECS: &'static [CodecName] = &CodecName::ALL;

    /// A key travels as the codec's own.
    fn admit(&self, codec: CodecName) -> Wire {
        let mut wire = Wire {
            key: Scheme::standard(codec),
            ..Wire::new(base(codec), Transport::plain(), Dialect::Compatible, IMAGES)
        };
        wire.state_role(self.state_role, StateRole::User);
        wire
    }
}

/// The base conventions of a family, which `compatible` serves as they are.
pub(crate) fn base(codec: CodecName) -> Codec {
    match codec {
        CodecName::ChatCompletions => {
            Codec::ChatCompletions(chat_completions::Dialect::compatible())
        }
        CodecName::Responses => Codec::Responses(responses::Dialect {
            reasoning_summary: Some(responses::ReasoningSummary::Auto),
            schema: SchemaConstraint::Strict,
            ..responses::Dialect::stateless()
        }),
        CodecName::Messages => Codec::Messages(messages::Dialect::standard()),
    }
}
