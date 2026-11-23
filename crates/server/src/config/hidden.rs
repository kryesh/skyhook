//! What an account reads of the configuration its sessions launch with: all of it, but
//! for what the system's layer defines, which it reads by name alone.

use std::collections::HashSet;

use serde_json::Value;
use skyhook::config::Config;

use super::{Row, Rows};

/// The rows a launch composes, the system's and the account's of the shared configuration
/// and of the product's settings: the account reads by name alone each of the system's
/// that no row of the account's takes the place of, wherever the configuration holds it.
pub(crate) struct Hidden(pub(super) [(Rows, Rows); 2]);

impl Hidden {
    /// `config` as a YAML document, in the form a configuration file's dump takes, each
    /// entry and value of the system's the account reads by name alone written with no
    /// value.
    pub(crate) fn shown(&self, config: &Config) -> Result<String, skyhook_config::yaml::YamlError> {
        let mut shown = serde_json::to_value(config)?;
        let Value::Object(fields) = &mut shown else {
            unreachable!("a configuration serializes as a mapping");
        };
        for (system, user) in &self.0 {
            let replaced: HashSet<&Row> = user.0.iter().map(|(row, _)| row).collect();
            let hidden = system.0.iter().map(|(row, _)| row);
            for row in hidden.filter(|row| !replaced.contains(row)) {
                let held = match row {
                    Row::Entry { section, name } => match fields.get_mut(section.as_str()) {
                        Some(Value::Object(entries)) => entries.get_mut(name.as_str()),
                        _ => None,
                    },
                    Row::Value { key } => fields.get_mut(key.as_str()),
                };
                if let Some(held) = held {
                    *held = Value::Null;
                }
            }
        }
        skyhook_config::yaml::to_string(&shown)
    }
}
