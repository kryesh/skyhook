//! What a front end reads of a product: its identity, and the pages and forms its
//! sessions show.
pub mod form;
pub mod page;

use crate::config::mode::ModeName;
use crate::identity::HostName;
use crate::tool::policy::{Capability, HostCapabilityDeclaration, ModeCapabilities, Requires};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Profile {
    /// Tags the sessions this product creates.
    pub host: HostName,
    pub display_name: Cow<'static, str>,
    pub root_mode: RootMode,
    pub rooting: Rooting,
    /// The host capabilities this product's modes grant, declared on every session it
    /// opens.
    pub capabilities: Vec<HostCapabilityDeclaration>,
    /// What its root cannot run without, which no session of it may block.
    pub required: Requires,
}

impl Profile {
    /// The command name, as help and diagnostics print it.
    pub fn name(&self) -> &str {
        self.host.as_str()
    }

    /// Refuses a session of this product blocking `blocked` where its root cannot run
    /// without what that removes.
    pub fn blocks(&self, blocked: &ModeCapabilities) -> Result<(), Required> {
        self.runs_holding(|capability| !blocked.set().contains(capability))
    }

    /// Refuses a root of this product holding only what `holds` keeps, where it cannot run
    /// without what that leaves out.
    pub fn runs_holding(&self, holds: impl Fn(&Capability) -> bool) -> Result<(), Required> {
        let unmet = self.required.unmet(holds);
        match unmet.is_empty() {
            true => Ok(()),
            false => Err(Required {
                product: self.host.clone(),
                capabilities: unmet,
            }),
        }
    }
}

/// A product whose root cannot run without these capabilities.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[error("{product} cannot run without {capabilities}")]
pub struct Required {
    pub product: HostName,
    pub capabilities: Requires,
}

/// How a product's root agent takes its mode.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum RootMode {
    /// The remembered mode, an explicit `--mode`, or the configured default; the
    /// host can switch between every configured mode.
    #[default]
    Switchable,
    /// Always the configured default, the one mode the host offers it. Children still
    /// take modes from the agent tool.
    Fixed,
}

impl RootMode {
    /// Whether a root whose new sessions start in `default` runs in `mode`.
    pub fn runs_in(self, default: &ModeName, mode: &ModeName) -> bool {
        self == Self::Switchable || mode == default
    }

    /// Those of `modes` a root whose new sessions start in `default` runs in, in order.
    pub fn modes<'a, M>(
        self,
        default: &'a ModeName,
        modes: &'a indexmap::IndexMap<ModeName, M>,
    ) -> impl Iterator<Item = (&'a ModeName, &'a M)> {
        modes
            .iter()
            .filter(move |(name, _)| self.runs_in(default, name))
    }
}

/// Where a product's sessions may be rooted. A host offers a product only in a kind of
/// place it may be rooted in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Rooting {
    /// In a workspace: the directory a front end serves, or one on a machine its host
    /// links to.
    Workspace,
    /// In no workspace: the host's own scratch place. Its sessions run in the host's own
    /// process, so the product's modes hold no capability that starts a process or reaches
    /// a target; the capability type its settings decode into guarantees that.
    Scratch,
}
