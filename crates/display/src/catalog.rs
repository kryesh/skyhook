//! What a front end reads of a launch: the products it may open sessions of and where,
//! and what a configuration offers a session of one there, with none of its provider
//! settings.
use crate::config::mode::ModeName;
use crate::identity::HostName;
use crate::interaction::ApprovalMode;
use crate::mcp::McpDefault;
use crate::product::{Profile, form::ScopeForm};
use crate::provider::CodecName;
use crate::provider::model::ModelRef;
use crate::provider::protocol::WireModel;
use crate::tool::policy::{CapabilitySet, ModeCapabilities};
use crate::{Attendance, Operation, PlaceKind};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, num::NonZeroU64, sync::Arc};

/// A product whose sessions a front end may open, in the kind of place it opens them in,
/// whether or not its configuration launches it there now: its [`Draft`] says which.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Offered {
    pub profile: Profile,
    pub place: PlaceKind,
}

/// The catalog a new session of `product` in a place of the kind `place` would be
/// offered, opened as `attendance` says and blocking `blocked`, as its configuration is
/// now: prepared as such an opening is, so a mode lists none of what it blocks, and one
/// nobody attends is offered no approval mode. One the configuration cannot launch is
/// refused as that opening would be.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Draft {
    pub product: HostName,
    pub place: PlaceKind,
    pub attendance: Attendance,
    pub blocked: ModeCapabilities,
}

impl Operation for Draft {
    type Reply = DraftCatalog;
}

/// What a session is offered: a draft's, as configured when it was asked, or an open
/// session's own, as its configuration was when it was opened, fixed until it is opened
/// again.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Catalog {
    pub profile: Profile,
    pub place: PlaceKind,
    /// Every configured model, in declaration order.
    pub models: IndexMap<ModelRef, CatalogModel>,
    /// Every configured mode, in declaration order.
    pub modes: IndexMap<ModeName, ModeEntry>,
    /// The approval mode a new session starts in, which its opening may name another of
    /// and its viewers switch: none where its approvals are not a choice.
    pub approvals: Option<ApprovalMode>,
    pub mcp: IndexMap<String, CatalogMcp>,
}

/// A draft's catalog: what a new session is offered, and what it starts with unless its
/// opening names otherwise. An open session's root runs on what its outline says.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DraftCatalog {
    #[serde(flatten)]
    pub catalog: Arc<Catalog>,
    /// The model the launch selected for a new session's root.
    pub model: ModelRef,
    pub default_mode: ModeName,
    /// The scope a new session's draft is written with, if the product asks for one.
    pub form: Option<ScopeForm>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CatalogModel {
    /// The model its provider is asked for.
    pub served: WireModel,
    pub context: NonZeroU64,
    pub images: bool,
    /// Where its requests go, where the host discloses that.
    pub backend: Option<Backend>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CatalogMcp {
    pub requires: CapabilitySet,
    pub default: McpDefault,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Backend {
    pub root: String,
    pub codec: CodecName,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ModeEntry {
    pub capabilities: CapabilitySet,
    /// What a new session's root is granted in the mode.
    pub new_root: CapabilitySet,
}

impl DraftCatalog {
    /// The model a new session starts on: `chosen` where the catalog offers it, else the
    /// catalog's own.
    pub fn model_of<'a>(&'a self, chosen: Option<&'a ModelRef>) -> &'a ModelRef {
        chosen
            .filter(|chosen| self.catalog.models.contains_key(*chosen))
            .unwrap_or(&self.model)
    }
}

impl Catalog {
    /// The MCP servers a new session gets unless its opening names others.
    pub fn default_mcp(&self) -> BTreeSet<String> {
        let on = self
            .mcp
            .iter()
            .filter(|(_, server)| server.default == McpDefault::On);
        on.map(|(name, _)| name.clone()).collect()
    }
}
