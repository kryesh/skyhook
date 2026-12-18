//! What an account reads of the configuration its sessions launch with: all of it, but
//! for what the system's layer defines, which it reads as [`Config::shared`] projects it,
//! and the value of any secret, which it reads as set.

use serde_json::Value;
use skyhook::config::Config;
use skyhook_base::decode::{self, Decode, Map, Reach};
use skyhook_config::target::FileTargets;
use skyhook_display::config::effective::Shared;

use super::{Row, Rows};

/// The rows a launch composes, the system's and the account's of the shared configuration
/// and of the product's settings, and what the workspace's file laid over the shared one:
/// the account reads each of the system's that neither a row of the account's nor the
/// workspace's file takes the place of as its projection, wherever the configuration
/// holds it, and of the product's settings by name alone.
pub(crate) struct Hidden {
    pub(super) rows: [(Rows, Rows); 2],
    /// The entries of the workspace's file laid over the shared configuration: none where
    /// nothing of it was.
    pub(super) laid: Map,
}

impl Hidden {
    /// `config` as a YAML document, in the form a configuration file's dump takes, with
    /// `workspace`, the targets a workspace's file gives, each in place of the target of
    /// its name, as a session there gets them: each entry of the system's shared
    /// configuration the account reads written as it reads it, each other entry and value
    /// of the system's with no value, and each secret written as its value read as set, as
    /// a row reads it.
    pub(crate) fn shown(
        &self,
        config: &Config,
        workspace: &FileTargets,
    ) -> Result<String, skyhook_config::yaml::YamlError> {
        let mut shown = serde_json::to_value(config)?;
        let Value::Object(fields) = &mut shown else {
            unreachable!("a configuration serializes as a mapping");
        };
        let [shared, settings] = &self.rows;
        for (pair, projected) in [(shared, true), (settings, false)] {
            let (system, user) = pair;
            let shown = |row: &Row| user.holds(row) || (projected && self.lays(row));
            for row in system.keys().filter(|row| !shown(row)) {
                // A machine's rows are no part of the configuration a launch composes but
                // where it is rooted on the machine, and are shown with none.
                let held = match row {
                    Row::Entry {
                        machine: None,
                        section,
                        name,
                    } => match fields.get_mut(section.as_str()) {
                        Some(Value::Object(entries)) => entries.get_mut(name.as_str()),
                        _ => None,
                    },
                    Row::Value { machine: None, key } => fields.get_mut(key.as_str()),
                    Row::Entry {
                        machine: Some(_), ..
                    }
                    | Row::Value {
                        machine: Some(_), ..
                    } => None,
                };
                if let Some(held) = held {
                    *held = match (projected, config.shared(row)) {
                        (true, Shared::Named) | (false, _) => Value::Null,
                        (true, shared) => serde_json::to_value(shared)?,
                    };
                }
            }
        }
        if let (Some(Value::Object(targets)), Value::Object(given)) =
            (fields.get_mut("targets"), serde_json::to_value(workspace)?)
        {
            targets.extend(given);
        }
        Config::describe(Reach::Process).conceal(&mut shown);
        skyhook_config::yaml::to_string(&shown)
    }

    /// Whether the workspace's file laid `row` of the shared configuration.
    fn lays(&self, row: &Row) -> bool {
        match row {
            Row::Entry {
                machine: None,
                section,
                name,
            } => match self.laid.get(section.as_str()).map(|node| &node.value) {
                Some(decode::Value::Map(entries)) => entries.contains(name.as_str()),
                _ => false,
            },
            Row::Value { machine: None, key } => self.laid.contains(key.as_str()),
            Row::Entry {
                machine: Some(_), ..
            }
            | Row::Value {
                machine: Some(_), ..
            } => false,
        }
    }
}
