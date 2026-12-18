//! What an account reads of the entries of a layer more trusted than its own: of each, what
//! its sessions run with, and of anything else its name alone.
use skyhook_display::config::delegation::DelegationName;
use skyhook_display::config::effective::{Shared, SharedModel, SharedTarget};
use skyhook_display::config::mode::ModeName;
use skyhook_display::config::row::Row;
use skyhook_display::provider::model::ProviderName;

use super::Config;
use crate::tool::builtins::targets::shown;

impl Config {
    /// What an account reads of `row`, an entry of the system's layer, as this
    /// configuration holds it: of a provider, its models; of a mode, its capabilities,
    /// hint and description; of a delegation it offers, its model and the children it
    /// offers with their hints; of an MCP server, what it requires and whether a new
    /// session gets it; of a target, its settings with every credential named as
    /// configured. Of anything else, and of what the configuration does not hold or
    /// offer, its name alone.
    pub fn shared(&self, row: &Row) -> Shared {
        let Row::Entry {
            machine: None,
            section,
            name,
        } = row
        else {
            return Shared::Named;
        };
        let name = name.as_str();
        let shared = match section.as_str() {
            "providers" => name.parse::<ProviderName>().ok().and_then(|name| {
                let models = self.providers.get(&name)?.settings.model_profiles();
                let models = models.map(|(alias, profile)| {
                    let model = SharedModel {
                        served: profile.model.clone(),
                        context: profile.max_context,
                        images: profile.supports_images,
                    };
                    (alias.clone(), model)
                });
                Some(Shared::Provider {
                    models: models.collect(),
                })
            }),
            "modes" => name.parse::<ModeName>().ok().and_then(|name| {
                let mode = self.modes.get(&name)?;
                Some(Shared::Mode {
                    capabilities: mode.capabilities.clone(),
                    hint: mode.hint.clone(),
                    description: mode.description.clone(),
                })
            }),
            "delegations" => name.parse::<DelegationName>().ok().and_then(|name| {
                let mut offered = self.offered_delegations().delegations;
                offered.swap_remove(&name).map(Shared::Delegation)
            }),
            "mcp" => (self.mcp.get(name)).map(|server| Shared::Mcp(server.catalogued())),
            "targets" => (self.targets.entries.get(name))
                .and_then(|target| target.definition(name.to_owned()).ok())
                .map(|target| Shared::Target(SharedTarget::shown(shown(target)))),
            _ => None,
        };
        shared.unwrap_or(Shared::Named)
    }
}
