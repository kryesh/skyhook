//! What a front end reads of a launch: the products it may open sessions of and where,
//! and what a configuration offers a session of one there, with none of its provider
//! settings.
use crate::config::delegation::{Delegation, DelegationName, ModelChoice};
use crate::config::mode::ModeName;
use crate::identity::HostName;
use crate::interaction::ApprovalMode;
use crate::mcp::McpDefault;
use crate::product::{
    Profile,
    form::{ScopeForm, ScopeReply},
};
use crate::provider::CodecName;
use crate::provider::model::{ModelRef, ProviderName};
use crate::provider::protocol::WireModel;
use crate::tool::policy::{CapabilitySet, ModeCapabilities};
use crate::{Attendance, FirstMessage, MachineId, Opening, Place, PlaceKind};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use skyhook_base::newtype::Prose;
use skyhook_base::path::TargetPath;
use std::{collections::BTreeSet, num::NonZeroU64, sync::Arc};

/// A product whose sessions a front end may open, in the kind of place it opens them in,
/// whether or not its configuration launches it there now: its [`Draft`] says which.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Offered {
    pub profile: Profile,
    pub place: PlaceKind,
}

/// The catalog a new session of `product` in `place` would be offered, opened as
/// `attendance` says and blocking `blocked`, as its configuration is now: prepared as such
/// an opening is, so a mode lists none of what it blocks, and one nobody attends is
/// offered no approval mode. One the configuration cannot launch is refused as that
/// opening would be.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Draft {
    pub product: HostName,
    pub place: DraftPlace,
    pub attendance: Attendance,
    pub blocked: ModeCapabilities,
}

/// Where a draft's session would be opened: a [`Place`](crate::Place), its workspace on a
/// machine once it is named, since a workspace's configuration file sets the modes of the
/// sessions opened in it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DraftPlace {
    Own,
    Scratch,
    Machine {
        machine: MachineId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        workspace: Option<TargetPath>,
    },
}

impl DraftPlace {
    pub fn kind(&self) -> PlaceKind {
        match self {
            Self::Own => PlaceKind::Own,
            Self::Scratch => PlaceKind::Scratch,
            Self::Machine { .. } => PlaceKind::Machine,
        }
    }

    pub fn machine(&self) -> Option<MachineId> {
        match self {
            Self::Machine { machine, .. } => Some(*machine),
            Self::Own | Self::Scratch => None,
        }
    }
}

impl From<&crate::Place> for DraftPlace {
    fn from(place: &crate::Place) -> Self {
        match place {
            crate::Place::Own => Self::Own,
            crate::Place::Scratch => Self::Scratch,
            crate::Place::Machine { machine, workspace } => Self::Machine {
                machine: *machine,
                workspace: Some(workspace.clone()),
            },
        }
    }
}

/// What a session is offered: a draft's, as configured when it was asked, or an open
/// session's own, as its configuration was when it was opened, fixed until it is opened
/// again. A picker reads what it lists through [`listed_delegations`](Self::listed_delegations)
/// and [`listed_models`](Self::listed_models); what a session may start on is what it
/// [`offers`](Self::offers).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Catalog {
    pub profile: Profile,
    pub place: PlaceKind,
    /// Every configured model, in declaration order.
    models: IndexMap<ModelRef, CatalogModel>,
    /// Every delegation the configuration offers, in declaration order, as it offers it.
    delegations: IndexMap<DelegationName, Delegation>,
    /// Those of them the product offers of its own rather than of the shared
    /// configuration, which wear its badge.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    own_delegations: BTreeSet<DelegationName>,
    /// Every configured mode, in declaration order.
    pub modes: IndexMap<ModeName, ModeEntry>,
    /// The approval mode a new session starts in, which its opening may name another of
    /// and its viewers switch: none where its approvals are not a choice.
    pub approvals: Option<ApprovalMode>,
    pub mcp: IndexMap<String, CatalogMcp>,
    /// The providers that sign in and keep no login, where the host follows which are
    /// signed in: a picker [lists](Self::lists) none of their models, nor a delegation that
    /// runs on one, which an opening may still name.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    signed_out: BTreeSet<ProviderName>,
}

/// What a [`Catalog`] is made of: its product's profile and place, every model and
/// delegation offered, every mode, the approval mode and the MCP servers.
pub struct Offering {
    pub profile: Profile,
    pub place: PlaceKind,
    pub models: IndexMap<ModelRef, CatalogModel>,
    pub delegations: IndexMap<DelegationName, Delegation>,
    pub modes: IndexMap<ModeName, ModeEntry>,
    pub approvals: Option<ApprovalMode>,
    pub mcp: IndexMap<String, CatalogMcp>,
}

/// A draft's catalog: what a new session is offered, and what it starts with unless its
/// opening names otherwise. An open session's root runs on what its outline says.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DraftCatalog {
    #[serde(flatten)]
    pub catalog: Arc<Catalog>,
    /// The configured default delegation or model for a new session's root.
    pub choice: ModelChoice,
    /// What a form preselects for a new session to start on: the launch's choice where the
    /// catalog [lists](Catalog::lists) it, else the default model, else the first choice
    /// it lists; none where it lists none.
    pub preselected: Option<ModelChoice>,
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

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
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
    /// What this root would be granted in the mode, or a new root for a draft.
    pub root_grants: CapabilitySet,
    /// What people choosing the mode are shown of it.
    pub description: Option<Prose>,
}

/// Whether a message can name the displayed mode. Only a recorded mode can
/// require reselection: an explicit pick accepts the current grants.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModeStatus {
    Ready,
    Unavailable,
    Reselect,
}

/// One entry of the list a picker offers what a session may run on from: a delegation, or
/// a model, each as the catalog offers it.
#[derive(Clone, Copy, Debug)]
pub enum Listed<'a> {
    Delegation(&'a DelegationName, &'a Delegation),
    Model(&'a ModelRef, &'a CatalogModel),
}

impl Listed<'_> {
    pub fn choice(&self) -> ModelChoice {
        match self {
            Self::Delegation(name, _) => ModelChoice::Delegation((*name).clone()),
            Self::Model(model, _) => ModelChoice::Model((*model).clone()),
        }
    }
}

/// What a person picked of a draft's catalog for the session it opens: what it runs on,
/// its mode, its approval mode where approvals are a choice, its MCP servers and its
/// answers to the catalog's scope form where it has one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Picked {
    pub choice: ModelChoice,
    pub mode: ModeName,
    pub approvals: Option<ApprovalMode>,
    pub mcp: BTreeSet<String>,
    pub scope: Option<ScopeReply>,
}

impl DraftCatalog {
    /// The defaults for a new interactive draft, never a resume or a batch job.
    /// A saved mode can still apply when its model is unavailable, and vice versa.
    pub fn defaults(&self, last: Option<&crate::Selection>) -> (Option<ModelChoice>, ModeName) {
        let choice = last
            .map(|last| &last.choice)
            .filter(|choice| self.catalog.lists(choice))
            .or(self.preselected.as_ref());
        let mode = last
            .and_then(|last| self.catalog.held_mode(&last.mode))
            .unwrap_or(&self.default_mode);
        (choice.cloned(), mode.clone())
    }

    /// The opening of a new session of the catalog's product in `place`, attended as
    /// `attendance` says, blocking `blocked`, on, in and with what was `picked`, carrying
    /// `message` as its first. It names its mode whether or not the person chose it,
    /// so the session starts in the mode the draft showed.
    pub fn opening(
        &self,
        attendance: Attendance,
        place: Place,
        blocked: ModeCapabilities,
        picked: Picked,
        message: Option<FirstMessage>,
    ) -> Opening {
        let Picked {
            choice,
            mode,
            approvals,
            mcp,
            scope,
        } = picked;
        Opening::New {
            product: self.catalog.profile.host.clone(),
            place,
            scope,
            choice,
            mode: Some(mode),
            approvals,
            mcp,
            attendance,
            blocked,
            message,
        }
    }
}

impl Catalog {
    /// What `offering` offers, of which a picker lists all.
    pub fn new(offering: Offering) -> Self {
        let Offering {
            profile,
            place,
            models,
            delegations,
            modes,
            approvals,
            mcp,
        } = offering;
        Self {
            profile,
            place,
            models,
            delegations,
            modes,
            approvals,
            mcp,
            own_delegations: BTreeSet::new(),
            signed_out: BTreeSet::new(),
        }
    }

    /// The catalog, `own` the delegations its product offers of its own.
    pub fn owning(self, own_delegations: BTreeSet<DelegationName>) -> Self {
        Self {
            own_delegations,
            ..self
        }
    }

    /// Whether its product offers delegation `name` of its own, which then wears its badge.
    pub fn owns(&self, name: &DelegationName) -> bool {
        self.own_delegations.contains(name)
    }

    /// The catalog, a picker listing none of the models of `signed_out`'s providers.
    pub fn signing_out(self, signed_out: BTreeSet<ProviderName>) -> Self {
        Self { signed_out, ..self }
    }

    /// The providers whose models a picker lists none of.
    pub fn signed_out(&self) -> &BTreeSet<ProviderName> {
        &self.signed_out
    }

    /// What a picker lists a session may run on, as one list: every delegation it
    /// [lists](Self::listed_delegations), in their order, then every model it
    /// [lists](Self::listed_models).
    pub fn listed(&self) -> impl Iterator<Item = Listed<'_>> {
        let delegations = (self.listed_delegations())
            .map(|(name, delegation)| Listed::Delegation(name, delegation));
        delegations
            .chain((self.listed_models()).map(|(model, offered)| Listed::Model(model, offered)))
    }

    /// The [listed](Self::listed) entries, those in `recent` first in that order, then
    /// the rest in catalog order. Each entry appears once, even if repeated in `recent`.
    pub fn by_recency(&self, recent: &[ModelChoice]) -> Vec<Listed<'_>> {
        if recent.is_empty() {
            return self.listed().collect();
        }
        let mut first: IndexMap<_, _> = recent.iter().map(|choice| (choice, None)).collect();
        let mut rest = Vec::new();
        for listed in self.listed() {
            match first.get_mut(&listed.choice()) {
                Some(entry) => *entry = Some(listed),
                None => rest.push(listed),
            }
        }
        first.into_values().flatten().chain(rest).collect()
    }

    /// The delegations a picker lists, in declaration order: each offered one that runs on
    /// a model it lists.
    pub fn listed_delegations(&self) -> impl Iterator<Item = (&DelegationName, &Delegation)> {
        (self.delegations.iter()).filter(|(_, delegation)| self.signed_in(&delegation.model))
    }

    /// The models a picker lists, in declaration order: each offered one of a provider not
    /// signed out.
    pub fn listed_models(&self) -> impl Iterator<Item = (&ModelRef, &CatalogModel)> {
        self.models
            .iter()
            .filter(|(model, _)| self.signed_in(model))
    }

    /// Every model offered, by name, in declaration order, which a start may name.
    pub fn offered_models(&self) -> impl Iterator<Item = &ModelRef> {
        self.models.keys()
    }

    /// Every delegation offered, by name, in declaration order, which a start may name.
    pub fn offered_delegations(&self) -> impl Iterator<Item = &DelegationName> {
        self.delegations.keys()
    }

    /// The model `model` as the catalog offers it.
    pub fn model(&self, model: &ModelRef) -> Option<&CatalogModel> {
        self.models.get(model)
    }

    /// The delegation `name` as the catalog offers it.
    pub fn delegation(&self, name: &DelegationName) -> Option<&Delegation> {
        self.delegations.get(name)
    }

    /// Whether a session may be selected to run on `choice`.
    pub fn offers(&self, choice: &ModelChoice) -> bool {
        match choice {
            ModelChoice::Delegation(name) => self.delegations.contains_key(name),
            ModelChoice::Model(model) => self.models.contains_key(model),
        }
    }

    pub fn mode_status(&self, mode: &ModeName, recorded: Option<&CapabilitySet>) -> ModeStatus {
        let Some(entry) = self.modes.get(mode) else {
            return ModeStatus::Unavailable;
        };
        if recorded.is_some_and(|grants| entry.root_grants.mode_additions(grants).is_some()) {
            ModeStatus::Reselect
        } else {
            ModeStatus::Ready
        }
    }

    /// What a draft picked to start in, `picked`, as the catalog now leaves it: held while
    /// the catalog offers it; none once it does not.
    pub fn held_mode<'a>(&self, picked: &'a ModeName) -> Option<&'a ModeName> {
        (self.mode_status(picked, None) == ModeStatus::Ready).then_some(picked)
    }

    /// Whether a picker lists `choice`: one the catalog offers, whose model's provider is
    /// not [signed out](Self::signed_out).
    pub fn lists(&self, choice: &ModelChoice) -> bool {
        self.runs_on(choice)
            .is_some_and(|model| self.signed_in(model))
    }

    /// Whether `model`'s provider is not [signed out](Self::signed_out): the one rule a
    /// picker lists by.
    fn signed_in(&self, model: &ModelRef) -> bool {
        !self.signed_out.contains(&model.provider)
    }

    /// The model `choice` runs on, where the catalog offers it.
    pub fn runs_on<'a>(&'a self, choice: &'a ModelChoice) -> Option<&'a ModelRef> {
        match choice {
            ModelChoice::Delegation(name) => Some(&self.delegations.get(name)?.model),
            ModelChoice::Model(model) => self.models.contains_key(model).then_some(model),
        }
    }

    /// The MCP servers a new session gets unless its opening names others.
    pub fn default_mcp(&self) -> BTreeSet<String> {
        let on = self
            .mcp
            .iter()
            .filter(|(_, server)| server.default == McpDefault::On);
        on.map(|(name, _)| name.clone()).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::delegation::Delegates;
    use crate::product::{Presentation, RootMode, Rooting};
    use crate::tool::policy::Requires;

    fn catalog() -> Catalog {
        let model = |name: &str| {
            let offered = CatalogModel {
                served: name.parse().unwrap(),
                context: NonZeroU64::new(1000).unwrap(),
                images: true,
                backend: None,
            };
            (name.parse().unwrap(), offered)
        };
        let delegation = |name: &str, model: &str| {
            let model = model.parse().unwrap();
            let children = Delegates::default();
            (name.parse().unwrap(), Delegation { model, children })
        };
        let mode = |name: &str| {
            let entry = ModeEntry {
                capabilities: CapabilitySet::default(),
                root_grants: CapabilitySet::default(),
                description: None,
            };
            (name.parse().unwrap(), entry)
        };
        Catalog::new(Offering {
            profile: Profile {
                host: "skyhook".parse().unwrap(),
                display_name: "Skyhook".into(),
                root_mode: RootMode::Switchable,
                rooting: Rooting::Workspace,
                capabilities: Vec::new(),
                required: Requires::none(),
                badge: None,
                presentation: Presentation::Workbench,
                delegation: None,
            },
            place: PlaceKind::Machine,
            models: IndexMap::from([model("anthropic/deep"), model("local/qwen")]),
            delegations: IndexMap::from([
                delegation("on-qwen", "local/qwen"),
                delegation("deep-work", "anthropic/deep"),
            ]),
            modes: IndexMap::from([mode("general"), mode("readonly")]),
            approvals: None,
            mcp: IndexMap::new(),
        })
    }

    /// A picker lists every delegation, then every model, each in its order, leaving out
    /// the models of a provider signed out and the delegations that run on one.
    #[test]
    fn a_picker_lists_delegations_then_models_of_providers_signed_in() {
        let names = |catalog: &Catalog| {
            let listed = catalog.listed().map(|listed| listed.choice().to_string());
            listed.collect::<Vec<_>>()
        };
        let catalog = catalog();
        let every = ["on-qwen", "deep-work", "anthropic/deep", "local/qwen"];
        assert_eq!(names(&catalog), every);
        let signed_out = catalog.signing_out(BTreeSet::from(["local".parse().unwrap()]));
        assert_eq!(names(&signed_out), ["deep-work", "anthropic/deep"]);
    }

    #[test]
    fn a_picker_moves_only_listed_recent_choices_ahead_of_catalog_order() {
        let recent = [
            ModelChoice::Model("local/qwen".parse().unwrap()),
            ModelChoice::Delegation("gone".parse().unwrap()),
            ModelChoice::Delegation("deep-work".parse().unwrap()),
            ModelChoice::Model("local/qwen".parse().unwrap()),
        ];
        let names = |catalog: &Catalog| {
            catalog
                .by_recency(&recent)
                .into_iter()
                .map(|listed| listed.choice().to_string())
                .collect::<Vec<_>>()
        };
        let catalog = catalog();
        assert_eq!(
            names(&catalog),
            ["local/qwen", "deep-work", "on-qwen", "anthropic/deep"]
        );
        let signed_out = catalog.signing_out(BTreeSet::from(["local".parse().unwrap()]));
        assert_eq!(names(&signed_out), ["deep-work", "anthropic/deep"]);
    }

    #[test]
    fn a_draft_checks_the_last_choice_and_mode_independently() {
        use crate::{RecentPush, Selection};

        let catalog = catalog().signing_out(BTreeSet::from(["local".parse().unwrap()]));
        let signed_out = Selection {
            choice: ModelChoice::Delegation("on-qwen".parse().unwrap()),
            mode: "readonly".parse().unwrap(),
        };
        let missing_mode = Selection {
            choice: ModelChoice::Model("anthropic/deep".parse().unwrap()),
            mode: "gone".parse().unwrap(),
        };
        let draft = DraftCatalog {
            catalog: Arc::new(catalog),
            choice: signed_out.choice.clone(),
            preselected: None,
            default_mode: "default".parse().unwrap(),
            form: None,
        };
        assert_eq!(
            draft.defaults(Some(&missing_mode)),
            (
                Some(missing_mode.choice.clone()),
                draft.default_mode.clone()
            )
        );
        assert_eq!(draft.defaults(Some(&signed_out)), (None, signed_out.mode));
        let mut recent = vec![signed_out.choice.clone(), missing_mode.choice.clone()];
        RecentPush::apply(&mut recent, RecentPush::Used(missing_mode.choice.clone()));
        assert_eq!(recent, [missing_mode.choice, signed_out.choice]);
    }

    /// A delegation, model or mode a draft picked is held while the catalog offers it,
    /// whether or not a picker lists it, and none once the catalog does not.
    #[test]
    fn a_pick_is_held_while_the_catalog_offers_it() {
        let catalog = catalog().signing_out(BTreeSet::from(["local".parse().unwrap()]));
        let model = |name: &str| ModelChoice::Model(name.parse().unwrap());
        let delegation = |name: &str| ModelChoice::Delegation(name.parse().unwrap());
        for picked in [
            model("local/qwen"),
            delegation("on-qwen"),
            model("anthropic/deep"),
        ] {
            assert!(catalog.offers(&picked), "{picked}");
        }
        for gone in [model("local/gone"), delegation("gone")] {
            assert!(!catalog.offers(&gone), "{gone}");
        }
        let (readonly, gone): (ModeName, ModeName) =
            ("readonly".parse().unwrap(), "gone".parse().unwrap());
        let recorded = CapabilitySet::empty();
        assert_eq!(
            catalog.mode_status(&readonly, Some(&recorded)),
            ModeStatus::Reselect
        );
        assert_eq!(catalog.held_mode(&readonly), Some(&readonly));
        assert_eq!(
            catalog.mode_status(&gone, Some(&recorded)),
            ModeStatus::Unavailable
        );
        assert_eq!(catalog.held_mode(&gone), None);
    }
}
