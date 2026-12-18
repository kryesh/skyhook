//! A row of a layer's configuration: an entry of a section of named entries, or a value
//! set whole, of the document's top level or of the rows it holds for one machine; which
//! document it is of; and why a layer's entry cannot be used now.
use serde::{Deserialize, Serialize};
use skyhook_base::decode::{Path, Record, Segment, Shape};
use skyhook_base::label;
use skyhook_config::target::MachineName;

use crate::identity::HostName;

/// The section of the shared configuration that holds the rows of each machine, by its
/// name.
pub const MACHINES: &str = "machines";

/// The document a layer's rows are of: the shared configuration, or a hosted product's
/// settings.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Named {
    Config,
    Product(HostName),
}

skyhook_base::string_newtype! {
    /// A row's section, entry name or key, as a request or a seed names it: a
    /// [label](skyhook_base::label) of up to 200 characters, so a log line or a listing shows it
    /// as it is.
    #[derive(PartialOrd, Ord)]
    pub struct Name(InvalidName) = |text| {
        label::is_label(text, 200).then_some(()).ok_or(InvalidName)
    };
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error(
    "a section, an entry's name or a key is 1 to 200 printable characters, with no space at \
     either end"
)]
pub struct InvalidName;

/// An entry of a section of named entries, or a value set whole: of the document's top
/// level, or of the rows it holds for one machine. Rows order entries before values, each
/// kind by its machine, the top level's first, then by section and name or by key.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(untagged, try_from = "Spelled")]
pub enum Row {
    Entry {
        #[serde(skip_serializing_if = "Option::is_none")]
        machine: Option<MachineName>,
        section: Name,
        name: Name,
    },
    Value {
        #[serde(skip_serializing_if = "Option::is_none")]
        machine: Option<MachineName>,
        key: Name,
    },
}

/// A row as a request writes it.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Spelled {
    machine: Option<MachineName>,
    section: Option<Name>,
    name: Option<Name>,
    key: Option<Name>,
}

#[derive(Clone, Copy, Debug, thiserror::Error)]
#[error("a row names a section and an entry's name, or a key, and may name a machine")]
pub struct Unspelled;

impl TryFrom<Spelled> for Row {
    type Error = Unspelled;

    fn try_from(spelled: Spelled) -> Result<Self, Unspelled> {
        let Spelled {
            machine,
            section,
            name,
            key,
        } = spelled;
        match (section, name, key) {
            (Some(section), Some(name), None) => Ok(Self::Entry {
                machine,
                section,
                name,
            }),
            (None, None, Some(key)) => Ok(Self::Value { machine, key }),
            _ => Err(Unspelled),
        }
    }
}

impl Row {
    pub fn machine(&self) -> Option<&MachineName> {
        match self {
            Self::Entry { machine, .. } | Self::Value { machine, .. } => machine.as_ref(),
        }
    }

    /// The entry in this one's section, and of its machine, named `to`; a value has no
    /// name to give it, and stays as it is.
    pub fn renamed(&self, to: Name) -> Self {
        match self {
            Self::Entry {
                machine, section, ..
            } => Self::Entry {
                machine: machine.clone(),
                section: section.clone(),
                name: to,
            },
            value @ Self::Value { .. } => value.clone(),
        }
    }

    /// The keys that lead from the document's root to the row's value.
    pub fn path(&self) -> Vec<Segment> {
        let key = |name: &str| Segment::Key(name.to_owned());
        let mut path = Vec::new();
        if let Some(machine) = self.machine() {
            path.extend([key(MACHINES), key(machine.as_str())]);
        }
        match self {
            Self::Entry { section, name, .. } => {
                path.extend([key(section.as_str()), key(name.as_str())])
            }
            Self::Value { key: written, .. } => path.push(key(written.as_str())),
        }
        path
    }

    /// What `document`, which describes the document the row is of, says the row's value
    /// may be, where it describes the row.
    pub fn shape<'a>(&self, document: &'a Shape) -> Option<&'a Shape> {
        fn record(shape: &Shape) -> Option<&Record> {
            match shape {
                Shape::Record(record) => Some(record),
                _ => None,
            }
        }
        fn entries(shape: &Shape) -> Option<&Shape> {
            match shape {
                Shape::Map { value, .. } => Some(value),
                _ => None,
            }
        }
        let mut within = record(document)?;
        if self.machine().is_some() {
            within = record(entries(&within.field(MACHINES)?.shape)?)?;
        }
        match self {
            Self::Entry { section, .. } => entries(&within.field(section.as_str())?.shape),
            Self::Value { key, .. } => Some(&within.field(key.as_str())?.shape),
        }
    }
}

/// `providers.local`, `default_model`, `machines.build-1.mcp.postgres`.
impl std::fmt::Display for Row {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        Path(self.path()).fmt(formatter)
    }
}

/// Why a layer's entry cannot be used now: what a target's `origin` or `via` names is no
/// target or machine the layer may route through, or is one that cannot be used itself;
/// or a credential of an account's entry names a source while no machine of the
/// account's own reads it, so that sessions leave the entry out.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Fault {
    /// A target's, whose `origin` names no machine the account owns, or one a target of
    /// the layers has the name of.
    UnownedOrigin(String),
    /// A row of a machine of a name no machine the account owns has.
    UnownedMachine(MachineName),
    UnknownOrigin(String),
    UnknownVia(String),
    /// Its jump names what no jump is: a machine, or a target of another transport.
    UnjumpableVia(String),
    /// Its route through the link is broken another way: a cycle, a jump that starts from
    /// another origin, or two secrets in one SSH connection.
    UnroutableOrigin(String),
    UnroutableVia(String),
    UnusableOrigin(String),
    UnusableVia(String),
}
