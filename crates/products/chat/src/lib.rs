//! Skyhook Chat: a product that needs no workspace, rooted in its host's scratch place,
//! whose sessions run in its one mode, `chat`.

use std::collections::BTreeSet;

use skyhook::{
    config::{Config, mode::Instructions},
    product::{Configured, Error, Product, SessionContext, Settings},
};
use skyhook_base::{
    decode::{Decode, Layer},
    enums::NamedEnum,
    newtype::Prose,
};
use skyhook_display::config::mode::ModeName;
use skyhook_display::{
    config::mode::Mode,
    product::{Badge, BadgeTone, Presentation, Profile, RootMode, Rooting},
    tool::policy::{Capability, CapabilitySet, Requires},
};

pub struct Chat;

impl Product for Chat {
    type Settings = ChatSettings;
    type Launch = ();

    fn profile(&self) -> Profile {
        Profile {
            host: "skyhook-chat".parse().expect("the host name is nonblank"),
            display_name: "Skyhook Chat".into(),
            root_mode: RootMode::Fixed,
            rooting: Rooting::Scratch,
            capabilities: Vec::new(),
            required: Requires::none(),
            badge: Some(Badge {
                label: "CHAT".into(),
                tone: BadgeTone::Neutral,
            }),
            presentation: Presentation::Chat,
            delegation: None,
        }
    }

    async fn configure(
        &self,
        config: &mut Config,
        settings: ChatSettings,
        (): (),
        _: SessionContext<'_>,
    ) -> Result<Configured, Error> {
        settings.install(config);
        Ok(Configured::default())
    }
}

/// What the chat mode may let a session do, interaction aside, which attendance adds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, NamedEnum)]
#[serde(rename_all = "snake_case")]
enum ChatCapability {
    Read,
    Write,
    Network,
    Agents,
    Mcp,
}

impl From<ChatCapability> for Capability {
    fn from(capability: ChatCapability) -> Self {
        match capability {
            ChatCapability::Read => Self::Read,
            ChatCapability::Write => Self::Write,
            ChatCapability::Network => Self::Network,
            ChatCapability::Agents => Self::Agents,
            ChatCapability::Mcp => Self::Mcp,
        }
    }
}

/// The product's settings, which only a host's system layer writes.
#[derive(Debug, Decode)]
#[serde(default)]
pub struct ChatSettings {
    #[decode(label = "Capabilities")]
    capabilities: BTreeSet<ChatCapability>,
    /// Added to the system prompt of an agent in the chat mode.
    #[decode(label = "Instructions", writing = Document)]
    instructions: Option<Prose>,
    /// How deep a session's agents may delegate, in place of the configuration's own.
    #[decode(label = "Agents may delegate")]
    max_child_depth: usize,
}

impl Default for ChatSettings {
    fn default() -> Self {
        Self {
            capabilities: ChatCapability::ALL.into(),
            instructions: None,
            max_child_depth: 1,
        }
    }
}

impl Settings for ChatSettings {
    const WRITER: Layer = Layer::System;
}

impl ChatSettings {
    /// Make the chat mode `config`'s one mode, and its default, and the product's depth
    /// its agents': the configuration's own modes and depth are not the product's.
    fn install(self, config: &mut Config) {
        let name: ModeName = "chat".parse().expect("the chat mode's name is nonblank");
        let capabilities = self.capabilities.into_iter().map(Capability::from);
        let mode = Mode {
            capabilities: (capabilities.collect::<CapabilitySet>().try_into())
                .expect("the chat mode lists no interaction"),
            instructions: self.instructions.map(Instructions::Text),
            hint: None,
            description: None,
        };
        config.modes = [(name.clone(), mode)].into();
        config.default_mode = name;
        config.max_child_depth = self.max_child_depth;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chat(settings: &str) -> (Mode<skyhook::config::mode::Instructions>, usize) {
        let config = "max_child_depth: 3\nmodes:\n  ops: {capabilities: [read, exec]}\n";
        let config = Config::from_yaml(config);
        let mut config = config.unwrap();
        let settings = skyhook_config::yaml::parse::<ChatSettings>(settings).unwrap();
        settings.install(&mut config);
        let modes = Vec::from_iter(config.modes.keys().map(ModeName::as_str));
        assert_eq!(
            (modes, config.default_mode.as_str()),
            (vec!["chat"], "chat")
        );
        (
            config.modes.swap_remove("chat").unwrap(),
            config.max_child_depth,
        )
    }

    fn capabilities(capabilities: &[Capability]) -> CapabilitySet {
        capabilities.iter().cloned().collect()
    }

    /// The chat mode is the configuration's one mode, holding the capabilities the
    /// settings keep, all five where they name none, with their instructions; its agents
    /// delegate as deep as the settings say, one deep where they do not, whatever the
    /// configuration says.
    #[test]
    fn the_chat_mode_holds_the_capabilities_and_depth_its_settings_keep() {
        use Capability::{Agents, Mcp, Network, Read, Write};
        let (every, depth) = chat("{}\n");
        let five = capabilities(&[Read, Write, Network, Agents, Mcp]);
        assert_eq!((every.capabilities.set(), depth), (&five, 1));
        assert_eq!(every.instructions, None);
        let settings = "capabilities: [read, network]\ninstructions: Answer briefly.\n\
                        max_child_depth: 2\n";
        let (kept, depth) = chat(settings);
        let two = capabilities(&[Read, Network]);
        assert_eq!((kept.capabilities.set(), depth), (&two, 2));
        let instructions = "Answer briefly.".parse().unwrap();
        assert_eq!(kept.instructions, Some(instructions));
    }

    /// A capability the chat mode may not hold is refused where the settings name it.
    #[test]
    fn a_capability_outside_the_chat_modes_five_is_refused() {
        let refused = skyhook_config::yaml::parse::<ChatSettings>("capabilities: [read, exec]\n");
        let refused = refused.err().unwrap().to_string();
        let expected = "1:22: `capabilities[1]`: unknown variant `exec`, expected one of \
                        `read`, `write`, `network`, `agents`, `mcp`";
        assert_eq!(refused, expected);
    }
}
