//! The names of targets and machines, a machine's id, how text names a target or the
//! session's root, and the revisions of the targets something depends on.

use std::{fmt, str::FromStr};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use skyhook_base::string_newtype;

pub const MAX_TARGET_NAME_BYTES: usize = 128;

fn named(name: &str, max: usize) -> Result<(), TargetNameError> {
    if name == TargetName::RESERVED {
        return Err(TargetNameError::Reserved);
    }
    let valid = !name.is_empty() && name.len() <= max && name.bytes().all(allowed);
    valid.then_some(()).ok_or(TargetNameError::Invalid)
}

fn allowed(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.')
}

string_newtype! {
    #[derive(PartialOrd, Ord)]
    pub struct TargetName(TargetNameError) = |name| named(name, MAX_TARGET_NAME_BYTES),
    schema = schemars::json_schema!({
        "type": "string",
        "pattern": format!("^[A-Za-z0-9_.-]{{1,{MAX_TARGET_NAME_BYTES}}}$"),
    });
}

impl TargetName {
    /// The spelling of the session host wherever targets are named by text, which
    /// no target takes.
    pub const RESERVED: &'static str = "root";
}

/// The revision of each target something depends on, outermost first.
pub type Revisions = Vec<(TargetName, u64)>;

/// Why text names no target.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum TargetNameError {
    #[error("target name `root` is reserved for the session's root; choose a different name")]
    Reserved,
    #[error(
        "target name must contain 1 to {MAX_TARGET_NAME_BYTES} ASCII letters, digits, underscores, hyphens, or periods"
    )]
    Invalid,
}

string_newtype! {
    /// The name a machine or a registered command line is listed by: a target's name, so a
    /// machine is a target by its name, which a person who names one is told in words of
    /// its own. No two enrolled machines of one owner have the same.
    #[derive(PartialOrd, Ord)]
    pub struct MachineName(InvalidMachineName) = |name| {
        named(name, MAX_TARGET_NAME_BYTES).map_err(|error| match error {
            TargetNameError::Reserved => InvalidMachineName::Reserved,
            TargetNameError::Invalid => InvalidMachineName::Invalid,
        })
    };
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum InvalidMachineName {
    #[error("{}", TargetNameError::Reserved)]
    Reserved,
    #[error("a name is 1 to {MAX_TARGET_NAME_BYTES} of letters, digits and _ . -")]
    Invalid,
}

impl MachineName {
    /// The name nearest to what a machine calls itself, which is any text at all: the
    /// bytes a name may hold, as many as fit.
    pub fn reported(text: &str) -> Self {
        let kept = text.bytes().filter(|byte| allowed(*byte));
        let kept = String::from_utf8(kept.take(MAX_TARGET_NAME_BYTES).collect());
        let named = kept.ok().and_then(|kept| kept.parse().ok());
        named.unwrap_or_else(|| Self("unnamed".to_owned()))
    }
}

impl From<MachineName> for TargetName {
    fn from(name: MachineName) -> Self {
        Self(name.0)
    }
}

/// Names a machine among those its host links to. An id is never given twice.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct MachineId(pub i64);

impl fmt::Display for MachineId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(formatter)
    }
}

// An execution target: the session host running Skyhook, or a named target. A doc
// comment would describe it, where its schema is exactly a string's.
#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema, PartialEq, Eq, Hash)]
#[serde(try_from = "String", into = "String")]
#[schemars(with = "String")]
pub enum TargetRef {
    Root,
    Named(TargetName),
}

impl TargetRef {
    /// The `target` property through which a caller that can select targets
    /// chooses where an operation runs; omitted, it runs where the caller does.
    pub fn schema() -> serde_json::Value {
        serde_json::json!({
            "type": ["string", "null"],
            "description": "Execution target"
        })
    }

    pub fn as_str(&self) -> &str {
        match self {
            Self::Root => TargetName::RESERVED,
            Self::Named(name) => name.as_str(),
        }
    }

    pub fn name(&self) -> Option<&TargetName> {
        match self {
            Self::Root => None,
            Self::Named(name) => Some(name),
        }
    }
}

impl From<TargetName> for TargetRef {
    fn from(name: TargetName) -> Self {
        Self::Named(name)
    }
}

impl TryFrom<String> for TargetRef {
    type Error = TargetNameError;

    fn try_from(target: String) -> Result<Self, TargetNameError> {
        if target == TargetName::RESERVED {
            Ok(Self::Root)
        } else {
            TargetName::try_from(target).map(Self::Named)
        }
    }
}

impl FromStr for TargetRef {
    type Err = TargetNameError;

    fn from_str(target: &str) -> Result<Self, TargetNameError> {
        Self::try_from(target.to_owned())
    }
}

impl From<TargetRef> for String {
    fn from(target: TargetRef) -> Self {
        match target {
            TargetRef::Root => TargetName::RESERVED.to_owned(),
            TargetRef::Named(name) => name.into(),
        }
    }
}

impl fmt::Display for TargetRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_is_reserved_and_names_round_trip() {
        assert_eq!("root".parse::<TargetRef>().unwrap(), TargetRef::Root);
        let named = "build.host-1_a".parse::<TargetRef>().unwrap();
        assert_eq!(named.as_str(), "build.host-1_a");
        assert_eq!("root".parse::<TargetName>(), Err(TargetNameError::Reserved));
        for invalid in [
            "",
            "has space",
            "ünïcode",
            &"x".repeat(MAX_TARGET_NAME_BYTES + 1),
        ] {
            assert_eq!(
                invalid.parse::<TargetRef>(),
                Err(TargetNameError::Invalid),
                "{invalid:?}"
            );
        }
        assert!(serde_json::from_value::<TargetName>(serde_json::json!("root")).is_err());
        assert_eq!(
            serde_json::to_value([TargetRef::Root, named]).unwrap(),
            serde_json::json!(["root", "build.host-1_a"])
        );
        assert_eq!(
            serde_json::from_value::<TargetRef>(serde_json::json!("root")).unwrap(),
            TargetRef::Root
        );
    }

    /// What a machine calls itself is listed by as much of it as a name holds; a name
    /// given to a machine or a command line is taken as it is or not at all.
    #[test]
    fn a_machines_own_name_is_cut_to_a_name_and_a_given_name_is_one_or_refused() {
        let long = "m".repeat(MAX_TARGET_NAME_BYTES + 1);
        for (reported, listed) in [
            ("build-7", "build-7"),
            (" build 7\r\n", "build7"),
            ("bâtiment\u{202e}", "btiment"),
            (long.as_str(), &long[1..]),
            ("root", "unnamed"),
            ("\t \u{feff}", "unnamed"),
        ] {
            assert_eq!(MachineName::reported(reported).as_str(), listed);
        }
        let reserved = "root".parse::<MachineName>();
        assert_eq!(reserved, Err(InvalidMachineName::Reserved));
        for refused in ["", "build 7", "bâtiment", long.as_str()] {
            let given = refused.parse::<MachineName>();
            assert_eq!(given, Err(InvalidMachineName::Invalid), "{refused:?}");
        }
    }
}
