//! What a person chooses of a new session before opening it: what it runs on, from the one
//! list of delegations and models a catalog offers, its mode, approvals, MCP servers and
//! scope, the directory it works in and its first message, kept as the catalog changes
//! under it. An unavailable choice waits for replacement or restoration.
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use skyhook_base::hex::Sha256;
use skyhook_base::path::TargetPath;
use skyhook_display::agent::RowId;
use skyhook_display::config::delegation::ModelChoice;
use skyhook_display::config::mode::ModeName;
use skyhook_display::identity::HostName;
use skyhook_display::interaction::ApprovalMode;
use skyhook_display::product::Badge;
use skyhook_display::product::Presentation;
use skyhook_display::product::form::{FieldKind, FieldValue};
use skyhook_display::session::AgentOutline;
use skyhook_display::tool::policy::ModeCapabilities;
use skyhook_display::words::count;
use skyhook_display::{
    Attendance, Catalog, DraftCatalog, FirstMessage, Listed, MachineId, Offered, Opening, Picked,
    Place, PlaceKind,
};
use skyhook_display::{Continue, FinishEdit, Queued};
use skyhook_media::Attachment;

/// The selection for one message. Only an absent choice follows the root.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Next {
    pub choice: Option<ModelChoice>,
    pub changed: bool,
    pub gone: Option<ModelChoice>,
    pub mode: Option<ModeName>,
    pub mode_ready: bool,
}

impl Next {
    pub fn of(
        root: &AgentOutline,
        catalog: &Catalog,
        choice: Option<ModelChoice>,
        mode: Option<ModeName>,
    ) -> Self {
        let running = root.choice();
        let offered = catalog.offers(&running) && catalog.model(&root.model).is_some();
        let mode_ready = match &mode {
            Some(name) => catalog.modes.contains_key(name),
            None => root.keeps_mode(catalog),
        };
        Self {
            changed: choice.as_ref().is_some_and(|chosen| *chosen != running),
            choice: choice.or_else(|| offered.then(|| running.clone())),
            gone: (!offered).then_some(running),
            mode: mode.or_else(|| root.mode.clone()),
            mode_ready,
        }
    }

    /// Even a chat's single mode needs a picker when its grants have widened.
    pub fn pick_mode(&self, chat: bool) -> bool {
        !chat || !self.mode_ready
    }

    pub fn continuing(self) -> Option<Continue> {
        self.mode_ready.then_some(Continue {
            choice: self.choice?,
            mode: self.mode?,
        })
    }
}

/// One entry of the list a person chooses what a session runs on from: a delegation, by
/// its name and the model it runs on, or a model, by its name and what it can hold.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Choice {
    pub choice: ModelChoice,
    pub title: String,
    pub detail: String,
    /// The product's badge, on a delegation of the product's own.
    pub badge: Option<Badge>,
}

impl Choice {
    pub fn delegation(&self) -> bool {
        matches!(self.choice, ModelChoice::Delegation(_))
    }

    /// The one of `choices` that is `chosen`, as listed.
    pub fn of<'a>(choices: &'a [Self], chosen: &ModelChoice) -> Option<&'a Self> {
        choices.iter().find(|choice| choice.choice == *chosen)
    }
}

/// What a session `catalog` offers may run on, as the one list it
/// [lists](Catalog::listed): a delegation by the model it runs on, a product's own with
/// its badge; a model by what it is served as where that is another name, its context and
/// whether it takes images.
pub fn choices(catalog: &Catalog) -> Vec<Choice> {
    let choice = |listed: Listed| match listed {
        Listed::Delegation(name, delegation) => Choice {
            choice: listed.choice(),
            title: name.to_string(),
            detail: delegation.model.to_string(),
            badge: (catalog.owns(name))
                .then(|| catalog.profile.badge.clone())
                .flatten(),
        },
        Listed::Model(model, offered) => {
            let mut detail = Vec::new();
            if offered.served.as_str() != model.model.as_str() {
                detail.push(offered.served.to_string());
            }
            detail.push(format!("{} context", count(offered.context.get())));
            if !offered.images {
                detail.push("no images".to_owned());
            }
            Choice {
                choice: listed.choice(),
                title: model.to_string(),
                detail: detail.join(" · "),
                badge: None,
            }
        }
    };
    catalog.listed().map(choice).collect()
}

/// Each offered mode and its description, as both composers list them.
pub fn modes(catalog: &Catalog) -> Vec<(String, String)> {
    catalog
        .modes
        .iter()
        .map(|(name, entry)| {
            let detail = entry
                .description
                .as_ref()
                .map(ToString::to_string)
                .unwrap_or_default();
            (name.to_string(), detail)
        })
        .collect()
}

/// How a field names `value`, a choice held: by its entry among `choices`, else, held though
/// the list leaves it out, by its name alone.
pub fn named(choices: &[Choice], value: &ModelChoice) -> Choice {
    let listed = Choice::of(choices, value).cloned();
    listed.unwrap_or_else(|| Choice {
        choice: value.clone(),
        title: value.to_string(),
        detail: String::new(),
        badge: None,
    })
}

/// What a new session is started from: a form of a session on a machine, or of a chat.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Starter {
    /// Of any product offered on a machine.
    Session,
    /// Of the product offered as a chat in the server's own scratch place.
    Chat,
}

impl Starter {
    /// The products it may start a session of, of those `offered`, in their order.
    pub fn products(self, offered: &[Offered]) -> impl Iterator<Item = &Offered> {
        (offered.iter()).filter(move |offered| match self {
            Self::Session => offered.place == PlaceKind::Machine,
            Self::Chat => {
                offered.place == PlaceKind::Scratch
                    && offered.profile.presentation == Presentation::Chat
            }
        })
    }
}

/// What a person chose of a new session's options; anything not chosen is the catalog's.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Chosen {
    /// The product picked, by its name.
    pub product: Option<HostName>,
    /// Typing a directory picks its machine too, even when it was the default.
    pub destination: Option<(MachineId, Option<String>)>,
    pub choice: Option<ModelChoice>,
    pub mode: Option<ModeName>,
    pub approvals: Option<ApprovalMode>,
    /// Each MCP server turned on or off, by its name.
    pub mcp: BTreeMap<String, bool>,
    /// Each scope field answered, at its place in the form.
    pub scope: BTreeMap<usize, Answer>,
    /// The first message, as typed.
    pub message: String,
}

/// A scope field's answer: one of a choice's options, or a number as it was typed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Answer {
    Choice(usize),
    Number(String),
}

/// What the form shows and sends for one field. A number stays as typed even when
/// it cannot be sent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ScopeValue {
    Choice(usize),
    Number {
        text: String,
        value: Result<u16, String>,
    },
}

impl ScopeValue {
    fn reply(&self) -> Option<FieldValue> {
        match self {
            Self::Choice(index) => Some(FieldValue::Choice(*index)),
            Self::Number { value, .. } => Some(FieldValue::Integer(*value.as_ref().ok()?)),
        }
    }
}

impl Chosen {
    /// The product the session is of: the one picked while `starter` may start it, else
    /// the first it may; none where it may start none.
    pub fn product<'a>(&self, starter: Starter, offered: &'a [Offered]) -> Option<&'a Offered> {
        let picked = (starter.products(offered))
            .find(|offered| Some(&offered.profile.host) == self.product.as_ref());
        picked.or_else(|| starter.products(offered).next())
    }

    /// A picked machine or one named by the link stays selected even offline.
    pub fn machine(
        &self,
        asked: Option<MachineId>,
        default: Option<MachineId>,
    ) -> Option<MachineId> {
        self.destination
            .as_ref()
            .map(|(machine, _)| *machine)
            .or(asked)
            .or(default)
    }

    /// The same choices for another product: what was typed and where it starts, kept;
    /// what the product offers, the product's own again.
    pub fn of_product(&self, product: HostName) -> Self {
        Self {
            product: Some(product),
            destination: self.destination.clone(),
            message: self.message.clone(),
            ..Self::default()
        }
    }

    /// Keep the choice visible even when the catalog stops listing it.
    pub fn choice<'a>(&'a self, catalog: &'a DraftCatalog) -> Option<&'a ModelChoice> {
        self.choice.as_ref().or(catalog.preselected.as_ref())
    }

    pub fn mode<'a>(&'a self, catalog: &'a DraftCatalog) -> &'a ModeName {
        self.mode.as_ref().unwrap_or(&catalog.default_mode)
    }

    /// Unlike a named command-line choice, a web choice needs a signed-in provider.
    pub fn unavailable(&self, catalog: &DraftCatalog) -> Option<String> {
        let choice = self.choice(catalog)?;
        if !catalog.catalog.lists(choice) {
            return Some(format!(
                "{choice} is unavailable. Choose another model or delegation, or wait for it to return."
            ));
        }
        let mode = self.mode(catalog);
        if !catalog.catalog.modes.contains_key(mode) {
            return Some(format!(
                "Mode {mode} is unavailable. Choose another mode or wait for it to return."
            ));
        }
        None
    }

    /// The approval mode the session starts in, where approvals are a choice: the one
    /// chosen, else the catalog's.
    pub fn approvals(&self, catalog: &DraftCatalog) -> Option<ApprovalMode> {
        let offered = catalog.catalog.approvals;
        self.approvals.filter(|_| offered.is_some()).or(offered)
    }

    /// The MCP servers the session gets: each offered, on as chosen or by default.
    pub fn mcp(&self, catalog: &DraftCatalog) -> BTreeSet<String> {
        let defaults = catalog.catalog.default_mcp();
        let on = |name: &String| self.mcp.get(name).copied();
        let servers = catalog.catalog.mcp.keys();
        servers
            .filter(|name| on(name).unwrap_or_else(|| defaults.contains(*name)))
            .cloned()
            .collect()
    }

    /// Each field in order, holding what was chosen while offered, else its default.
    pub fn fields(&self, catalog: &DraftCatalog) -> Vec<ScopeValue> {
        let Some(form) = &catalog.form else {
            return Vec::new();
        };
        (form.fields.iter().enumerate())
            .map(|(at, field)| match (&field.kind, self.scope.get(&at)) {
                (FieldKind::Choice(_), Some(Answer::Choice(index)))
                    if field.kind.admits(FieldValue::Choice(*index)) =>
                {
                    ScopeValue::Choice(*index)
                }
                (FieldKind::Choice(choice), _) => ScopeValue::Choice(choice.selected()),
                (FieldKind::Integer { range, .. }, Some(Answer::Number(text))) => {
                    let value = text
                        .trim()
                        .parse()
                        .ok()
                        .filter(|n| field.kind.admits(FieldValue::Integer(*n)))
                        .ok_or_else(|| {
                            format!("A whole number from {} to {}.", range.start(), range.end())
                        });
                    ScopeValue::Number {
                        text: text.clone(),
                        value,
                    }
                }
                (FieldKind::Integer { value, .. }, _) => ScopeValue::Number {
                    text: value.to_string(),
                    value: Ok(*value),
                },
            })
            .collect()
    }

    /// The directory the session works in: the one typed, else the one `asked` for, else
    /// the newest `used` there before, else the machine's own, else none.
    pub fn workspace(
        &self,
        asked: Option<&str>,
        used: &[TargetPath],
        machine: Option<&TargetPath>,
    ) -> String {
        let used = || {
            used.first()
                .or(machine)
                .map(|path| path.as_str().to_owned())
        };
        let typed = match &self.destination {
            Some((_, workspace)) => workspace.as_deref(),
            None => asked,
        };
        typed.map(str::to_owned).or_else(used).unwrap_or_default()
    }

    /// The session's first message, carrying `attached`: what was typed, else what the
    /// scope form sends when nothing is, else nothing but what is attached; none where
    /// there is nothing to send.
    pub fn first_message(
        &self,
        catalog: &DraftCatalog,
        attached: &[Attachment],
    ) -> Option<FirstMessage> {
        let typed = (!self.message.trim().is_empty()).then(|| self.message.clone());
        let form = || catalog.form.as_ref().map(|form| form.message.clone());
        let attachments = || (!attached.is_empty()).then(String::new);
        Some(FirstMessage {
            text: typed.or_else(form).or_else(attachments)?,
            attachments: attached.iter().cloned().map(unnamed).collect(),
        })
    }

    /// The opening of a new session of `product`, the one the form shows, in `place` from
    /// `catalog`, with its first message carrying `attached`: none while the catalog is
    /// another product's (the form's own not yet arrived), there is nothing to send or to
    /// run on, a scope number is refused, or a machine's directory is empty.
    pub fn start(
        &self,
        catalog: &DraftCatalog,
        product: &HostName,
        place: Place,
        attached: &[Attachment],
    ) -> Option<Opening> {
        self.start_with(catalog, product, place, attached, &self.fields(catalog))
    }

    /// Start with the same scope values the form is showing from this catalog.
    pub(crate) fn start_with(
        &self,
        catalog: &DraftCatalog,
        product: &HostName,
        place: Place,
        attached: &[Attachment],
        fields: &[ScopeValue],
    ) -> Option<Opening> {
        if catalog.catalog.profile.host != *product || self.unavailable(catalog).is_some() {
            return None;
        }
        if let Place::Machine { workspace, .. } = &place
            && workspace.as_str().trim().is_empty()
        {
            return None;
        }
        let scope = match &catalog.form {
            Some(_) => Some(
                fields
                    .iter()
                    .map(ScopeValue::reply)
                    .collect::<Option<_>>()?,
            ),
            None => None,
        };
        let picked = Picked {
            choice: self.choice(catalog)?.clone(),
            mode: self.mode(catalog).clone(),
            approvals: self.approvals(catalog),
            mcp: self.mcp(catalog),
            scope,
        };
        let first = self.first_message(catalog, attached)?;
        let blocked = ModeCapabilities::empty();
        Some(catalog.opening(Attendance::Attended, place, blocked, picked, Some(first)))
    }
}

/// `attachment` sent as its contents alone, as a paste is: a browser's file names no place
/// the session can read, so its name is the box's alone.
pub fn unnamed(attachment: Attachment) -> Attachment {
    match attachment {
        Attachment::Text { content, .. } => Attachment::Text {
            file: None,
            content,
        },
        Attachment::Image { image, .. } => Attachment::Image { file: None, image },
    }
}

/// Browser file names belong to the tab and the row, not the prompt sent to
/// the session. The content check avoids renaming a different viewer's edit.
#[derive(Default)]
pub struct Names(BTreeMap<(RowId, usize), (Sha256, PathBuf)>);

impl Names {
    fn key(attachment: &Attachment) -> Sha256 {
        match attachment {
            Attachment::Text { content, .. } => Sha256::of(content),
            Attachment::Image { image, .. } => Sha256::of(image.bytes()),
        }
    }

    pub fn remember(&mut self, row: RowId, attachments: &[Attachment]) {
        for (at, attachment) in attachments.iter().enumerate() {
            if let Some(name) = attachment.file() {
                self.0
                    .insert((row, at), (Self::key(attachment), name.to_owned()));
            }
        }
    }

    pub fn restore(&self, row: RowId, attachments: &mut [Attachment]) {
        for (at, attachment) in attachments.iter_mut().enumerate() {
            if attachment.file().is_none()
                && let Some((key, name)) = self.0.get(&(row, at))
                && *key == Self::key(attachment)
            {
                match attachment {
                    Attachment::Text { file, .. } | Attachment::Image { file, .. } => {
                        *file = Some(name.clone())
                    }
                }
            }
        }
    }
}

/// A held row as read, before restoring any browser-local names. A save
/// retains names the session already knew, never a browser's new file name.
pub struct Edit {
    pub row: RowId,
    pub original: Queued,
}

impl Edit {
    pub fn replacement(&self, mut message: Queued) -> Queued {
        for attachment in &mut message.attachments {
            if !self.original.attachments.contains(attachment) {
                match attachment {
                    Attachment::Text { file, .. } | Attachment::Image { file, .. } => *file = None,
                }
            }
        }
        message
    }
}

/// A claim or active edit belongs to the viewer. Once submitted, a finish
/// belongs to the draft until that viewer answers, even across visits.
#[derive(Default)]
pub enum Editing {
    #[default]
    Idle,
    Claiming,
    Active(Edit),
    /// No longer held on the server. Wait for local file reads before
    /// returning the replacement to unsent messages.
    Recovering(Edit),
    Finishing {
        save: Option<(Edit, Queued)>,
        left: bool,
    },
}

impl Editing {
    pub fn pending(&self) -> bool {
        !matches!(self, Self::Idle | Self::Active(_))
    }

    pub fn leave(&mut self) {
        *self = match std::mem::take(self) {
            Self::Claiming => Self::Idle,
            Self::Active(edit) => Self::Recovering(edit),
            Self::Finishing { save, .. } => Self::Finishing { save, left: true },
            other => other,
        };
    }

    /// On departure the session keeps the original. Only a change is local
    /// input, not a file name restored for display.
    pub fn recover(&mut self, message: Queued, unsent: &mut Unsent) {
        let Self::Recovering(edit) = std::mem::take(self) else {
            unreachable!("only an edit left behind can be recovered");
        };
        if message.text != edit.original.text
            || message.choice != edit.original.choice
            || message.mode != edit.original.mode
            || edit.replacement(message.clone()).attachments != edit.original.attachments
        {
            unsent.keep(message);
        }
    }

    pub fn finish(&mut self, replacement: Option<Queued>) -> FinishEdit {
        let Self::Active(edit) = std::mem::take(self) else {
            unreachable!("only an active edit can be submitted");
        };
        let request = FinishEdit {
            row: edit.row,
            replacement: replacement
                .as_ref()
                .map(|message| edit.replacement(message.clone())),
        };
        *self = Self::Finishing {
            save: replacement.map(|message| (edit, message)),
            left: false,
        };
        request
    }

    /// Only a refusal on the original visit can reopen the edit.
    pub fn complete(
        &mut self,
        accepted: bool,
        names: &mut Names,
        unsent: &mut Unsent,
    ) -> Option<Queued> {
        let Self::Finishing {
            save: Some((edit, message)),
            left,
        } = std::mem::take(self)
        else {
            return None;
        };
        if accepted {
            names.remember(edit.row, &message.attachments);
        } else if left {
            unsent.keep(message);
        } else {
            *self = Self::Active(edit);
            return Some(message);
        }
        None
    }
}

/// A rejected message or a draft put aside to recover it. Switching to one
/// never combines it with the current contents or their selections.
#[derive(Default)]
pub struct Unsent(Vec<Queued>);

impl Unsent {
    pub fn keep(&mut self, message: Queued) {
        if !message.text.is_empty()
            || !message.attachments.is_empty()
            || message.choice.is_some()
            || message.mode.is_some()
        {
            self.0.push(message);
        }
    }

    pub fn messages(&self) -> &[Queued] {
        &self.0
    }

    pub fn take(&mut self, at: usize) -> Queued {
        self.0.remove(at)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use indexmap::IndexMap;
    use skyhook_display::config::delegation::{Delegates, Delegation};
    use skyhook_display::mcp::McpDefault;
    use skyhook_display::product::form::{Choice as Options, Field, ScopeForm};
    use skyhook_display::product::{Presentation, Profile, RootMode, Rooting};
    use skyhook_display::provider::model::ModelRef;
    use skyhook_display::tool::policy::{CapabilitySet, Requires};
    use skyhook_display::{CatalogMcp, CatalogModel, MachineId, ModeEntry, Offering, PlaceKind};
    use std::sync::Arc;

    fn model(
        name: &str,
        served: &str,
        context: u64,
        images: bool,
    ) -> (skyhook_display::provider::model::ModelRef, CatalogModel) {
        let offered = CatalogModel {
            served: served.parse().unwrap(),
            context: std::num::NonZeroU64::new(context).unwrap(),
            images,
            backend: None,
        };
        (name.parse().unwrap(), offered)
    }

    fn offering() -> Offering {
        let mode = |name: &str| {
            let entry = ModeEntry {
                capabilities: CapabilitySet::default(),
                root_grants: CapabilitySet::default(),
                description: None,
            };
            (name.parse().unwrap(), entry)
        };
        let delegation = Delegation {
            model: "anthropic/deep".parse().unwrap(),
            children: Delegates::default(),
        };
        let mcp = |default| CatalogMcp {
            requires: CapabilitySet::empty(),
            default,
        };
        Offering {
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
            models: IndexMap::from([
                model("anthropic/deep", "deep", 200_000, true),
                model("openai/fast", "gpt-5-mini", 128_000, true),
                model("local/qwen", "qwen", 262_144, false),
            ]),
            delegations: IndexMap::from([("deep-work".parse().unwrap(), delegation)]),
            modes: IndexMap::from([mode("general"), mode("readonly")]),
            approvals: Some(ApprovalMode::Ask),
            mcp: IndexMap::from([
                ("postgres".to_owned(), mcp(McpDefault::On)),
                ("sentry".to_owned(), mcp(McpDefault::Off)),
            ]),
        }
    }

    /// The draft's catalog of `catalog`, which preselects its delegation.
    fn drafted(catalog: Catalog) -> DraftCatalog {
        let delegation = ModelChoice::Delegation("deep-work".parse().unwrap());
        DraftCatalog {
            catalog: Arc::new(catalog),
            choice: delegation.clone(),
            preselected: Some(delegation),
            default_mode: "general".parse().unwrap(),
            form: None,
        }
    }

    fn catalog() -> DraftCatalog {
        drafted(Catalog::new(offering()))
    }

    fn running(mode: ModeName) -> AgentOutline {
        AgentOutline {
            model: "anthropic/deep".parse().unwrap(),
            delegation: None,
            mode: Some(mode),
            capabilities: CapabilitySet::from_iter([
                skyhook_display::tool::policy::Capability::Read,
            ]),
            location: skyhook_tools::target::ExecutionLocation::root("/w".into()),
            owner_job: None,
            brief: None,
            todos: Vec::new(),
        }
    }

    #[test]
    fn continue_keeps_the_draft_picks_and_save_keeps_the_queued_picks() {
        let catalog = Catalog::new(offering());
        let root = running("general".parse().unwrap());
        let choice = ModelChoice::Delegation("deep-work".parse().unwrap());
        let mode: ModeName = "readonly".parse().unwrap();
        let draft = Next::of(&root, &catalog, Some(choice.clone()), Some(mode.clone()));
        let edited = Queued {
            text: "edited".into(),
            choice: Some(ModelChoice::Model("openai/fast".parse().unwrap())),
            mode: root.mode.clone(),
            attachments: Vec::new(),
        };
        let mut editing = Editing::Active(Edit {
            row: RowId(1),
            original: edited.clone(),
        });
        let request = draft.continuing().unwrap();
        assert_eq!((request.choice, request.mode), (choice, mode));
        let saved = editing.finish(Some(edited.clone())).replacement.unwrap();
        assert_eq!((saved.choice, saved.mode), (edited.choice, edited.mode));
    }

    #[test]
    fn chat_offers_its_single_mode_until_the_draft_accepts_the_new_grant() {
        use skyhook_display::tool::policy::Capability::{Network, Read};

        let chat: ModeName = "chat".parse().unwrap();
        let mut offered = offering();
        offered.profile.presentation = Presentation::Chat;
        offered.profile.root_mode = RootMode::Fixed;
        let grants = CapabilitySet::from_iter([Read, Network]);
        offered.modes = IndexMap::from([(
            chat.clone(),
            ModeEntry {
                capabilities: grants.clone(),
                root_grants: grants.clone(),
                description: None,
            },
        )]);
        let catalog = Catalog::new(offered);
        let mut root = running(chat.clone());
        let implicit = Next::of(&root, &catalog, None, None);
        assert!(implicit.pick_mode(true));
        assert!(implicit.continuing().is_none());

        let picked = Next::of(&root, &catalog, None, Some(chat.clone()));
        assert!(!picked.pick_mode(true));
        let request = picked.continuing().unwrap();
        assert_eq!((request.choice, request.mode), (root.choice(), chat));

        root.capabilities = grants;
        let accepted = Next::of(&root, &catalog, None, None);
        assert!(!accepted.pick_mode(true));
        assert!(accepted.continuing().is_some());
    }

    #[test]
    fn attachments_taken_back_recover_their_individual_local_names() {
        let shown = ["first.txt", "second.txt"].map(|name| Attachment::Text {
            file: Some(name.into()),
            content: "same text".into(),
        });
        let mut names = Names::default();
        names.remember(RowId(1), &shown);
        let mut back = shown.clone().map(unnamed);
        names.restore(RowId(1), &mut back);
        assert_eq!(back, shown);
    }

    #[test]
    fn edits_and_rejected_messages_keep_their_own_files_and_choices() {
        let message = |name: &str| Queued {
            text: name.to_owned(),
            choice: Some(ModelChoice::Delegation(name.parse().unwrap())),
            mode: Some(name.parse().unwrap()),
            attachments: vec![Attachment::Text {
                file: Some(name.into()),
                content: "same".into(),
            }],
        };
        let mut names = Names::default();
        let mut unsent = Unsent::default();
        unsent.keep(message("draft"));
        for (id, name) in [(1, "first"), (2, "second")] {
            let mut original = message(name);
            names.remember(RowId(id), &original.attachments);
            original.attachments = original.attachments.into_iter().map(unnamed).collect();
            let edit = Edit {
                row: RowId(id),
                original,
            };
            let mut shown = edit.original.clone();
            names.restore(edit.row, &mut shown.attachments);
            assert_eq!(shown.attachments, message(name).attachments);
            assert_eq!(
                edit.replacement(shown.clone()).attachments,
                edit.original.attachments
            );
            unsent.keep(shown);
        }
        for name in ["draft", "first", "second"] {
            let received = unsent.take(0);
            let expected = message(name);
            assert_eq!(received.text, expected.text);
            assert_eq!(received.attachments, expected.attachments);
            assert_eq!(received.choice, expected.choice);
            assert_eq!(received.mode, expected.mode);
        }
        let edit = Edit {
            row: RowId(3),
            original: message("terminal"),
        };
        let saved = edit.replacement(message("terminal"));
        assert_eq!(saved.attachments, edit.original.attachments);
    }

    #[test]
    fn leaving_an_editor_recovers_only_the_changes_not_local_file_names() {
        let original = Queued {
            text: "waiting".into(),
            attachments: vec![Attachment::Text {
                file: None,
                content: "notes".into(),
            }],
            ..Queued::default()
        };
        let edit = || Edit {
            row: RowId(1),
            original: original.clone(),
        };
        let mut shown = original.clone();
        shown.attachments = vec![Attachment::Text {
            file: Some("draft.txt".into()),
            content: "notes".into(),
        }];
        let mut unsent = Unsent::default();
        let mut editing = Editing::Active(edit());
        editing.leave();
        editing.recover(shown.clone(), &mut unsent);
        assert!(unsent.messages().is_empty());
        shown.mode = Some("changed".parse().unwrap());
        let mut editing = Editing::Active(edit());
        editing.leave();
        editing.recover(shown.clone(), &mut unsent);
        let recovered = unsent.take(0);
        assert_eq!(recovered.mode, shown.mode);
        assert_eq!(recovered.attachments, shown.attachments);

        // Leaving again before a read finishes must not drop the original
        // or turn the incoming attachment into part of the next edit.
        let mut editing = Editing::Active(edit());
        editing.leave();
        editing.leave();
        assert!(editing.pending());
        let mut message = original;
        message.attachments.push(Attachment::Text {
            file: Some("later.txt".into()),
            content: "later".into(),
        });
        editing.recover(message.clone(), &mut unsent);
        assert!(!editing.pending());
        assert_eq!(unsent.take(0).attachments, message.attachments);
    }

    #[test]
    fn leaving_during_finish_recovers_only_a_refused_save() {
        let message = Queued {
            text: "replacement".into(),
            attachments: vec![Attachment::Text {
                file: Some("notes.txt".into()),
                content: "notes".into(),
            }],
            ..Queued::default()
        };
        let row = RowId(1);
        let active = || {
            Editing::Active(Edit {
                row,
                original: Queued::default(),
            })
        };
        for (save, accepted) in [(false, true), (false, false), (true, true), (true, false)] {
            let mut editing = active();
            let mut unsent = Unsent::default();
            let mut names = Names::default();
            let request = editing.finish(save.then(|| message.clone()));
            editing.leave();
            let retry = editing.complete(accepted, &mut names, &mut unsent);
            assert!(retry.is_none());
            if save && !accepted {
                let recovered = unsent.take(0);
                assert_eq!(recovered.text, message.text);
                assert_eq!(recovered.attachments, message.attachments);
            }
            assert!(unsent.messages().is_empty());
            if save && accepted {
                let mut saved = request.replacement.unwrap();
                names.restore(row, &mut saved.attachments);
                assert_eq!(saved.attachments, message.attachments);
            }
        }

        // Without leaving, a refused save still has its hold and can be corrected.
        let mut editing = active();
        editing.finish(Some(message));
        let retry = editing
            .complete(false, &mut Names::default(), &mut Unsent::default())
            .unwrap();
        assert_eq!(retry.text, "replacement");
        assert_eq!(editing.finish(None).row, row);
    }

    /// A delegation shows the model it runs on, a product's own with its badge; a model,
    /// what it is served as where that is another name, its context and whether it takes
    /// images.
    #[test]
    fn a_choice_shows_what_it_runs_on_and_what_it_holds() {
        let badge = skyhook_display::product::Badge {
            label: "SEC".into(),
            tone: skyhook_display::product::BadgeTone::Pink,
        };
        let mut offering = offering();
        offering.profile.badge = Some(badge.clone());
        offering.modes["readonly"].description = Some("Read only".parse().unwrap());
        let catalog = Catalog::new(offering);
        assert_eq!(
            modes(&catalog),
            [
                ("general".into(), String::new()),
                ("readonly".into(), "Read only".into()),
            ]
        );
        let unmarked = choices(&catalog);
        assert!(unmarked.iter().all(|choice| choice.badge.is_none()));
        let catalog = catalog.owning(BTreeSet::from(["deep-work".parse().unwrap()]));
        let choices = choices(&catalog);
        let badges = Vec::from_iter(choices.iter().map(|choice| choice.badge.clone()));
        assert_eq!(badges, [Some(badge), None, None, None]);
        let shown: Vec<_> = (choices.iter())
            .map(|choice| {
                (
                    choice.delegation(),
                    choice.title.as_str(),
                    choice.detail.as_str(),
                )
            })
            .collect();
        assert_eq!(
            shown,
            [
                (true, "deep-work", "anthropic/deep"),
                (false, "anthropic/deep", "200k context"),
                (false, "openai/fast", "gpt-5-mini · 128k context"),
                (false, "local/qwen", "262.1k context · no images"),
            ]
        );
    }

    /// Only an absent choice takes a default. Losing an explicit selection stops
    /// the opening until the person replaces it or the catalog offers it again.
    #[test]
    fn an_opening_waits_for_the_choices_it_names() {
        let place = Place::Machine {
            machine: MachineId(1),
            workspace: skyhook_base::path::TargetPath::new("~/src"),
        };
        let typed = |chosen: Chosen| Chosen {
            message: "go".to_owned(),
            ..chosen
        };
        let product: HostName = "skyhook".parse().unwrap();
        let opened = |chosen: &Chosen, catalog: &DraftCatalog| match chosen.start(
            catalog,
            &product,
            place.clone(),
            &[],
        )? {
            Opening::New {
                choice,
                mode,
                approvals,
                mcp,
                ..
            } => Some((choice, mode.map(|mode| mode.to_string()), approvals, mcp)),
            Opening::Resume { .. } => unreachable!(),
        };
        let catalog = catalog();
        let names = |names: &[&str]| {
            names
                .iter()
                .map(|name| (*name).to_owned())
                .collect::<BTreeSet<_>>()
        };
        let general = Some("general".to_owned());
        let delegation = ModelChoice::Delegation("deep-work".parse().unwrap());
        let ask = Some(ApprovalMode::Ask);
        let unchosen = (
            delegation.clone(),
            general.clone(),
            ask,
            names(&["postgres"]),
        );
        assert_eq!(opened(&typed(Chosen::default()), &catalog), Some(unchosen));
        let qwen = ModelChoice::Model("local/qwen".parse().unwrap());
        let chosen = typed(Chosen {
            choice: Some(qwen.clone()),
            mode: Some("readonly".parse().unwrap()),
            approvals: Some(ApprovalMode::Allow),
            mcp: BTreeMap::from([
                ("postgres".to_owned(), false),
                ("sentry".to_owned(), true),
                ("gone".to_owned(), true),
            ]),
            ..Chosen::default()
        });
        let readonly = Some("readonly".to_owned());
        let allow = Some(ApprovalMode::Allow);
        let picked = (qwen.clone(), readonly, allow, names(&["sentry"]));
        assert_eq!(opened(&chosen, &catalog), Some(picked.clone()));
        // Its provider signed out, the choice is held: the catalog still offers it.
        let local = BTreeSet::from(["local".parse().unwrap()]);
        let signed_out = drafted(Catalog::new(offering()).signing_out(local));
        assert_eq!(opened(&chosen, &signed_out), None);
        // Held though the list leaves it out, the field names it by its name alone.
        let listed = choices(&signed_out.catalog);
        let shown = named(&listed, chosen.choice(&signed_out).unwrap());
        assert_eq!(
            (shown.title.as_str(), shown.detail.as_str()),
            ("local/qwen", "")
        );
        let mut narrowed = offering();
        narrowed
            .models
            .shift_remove(&"local/qwen".parse::<ModelRef>().unwrap());
        let lost_model = drafted(Catalog::new(narrowed));
        assert_eq!(chosen.choice(&lost_model), Some(&qwen));
        assert_eq!(opened(&chosen, &lost_model), None);
        let mut narrowed = offering();
        narrowed
            .modes
            .shift_remove(&"readonly".parse::<ModeName>().unwrap());
        let lost_mode = drafted(Catalog::new(narrowed));
        assert_eq!(chosen.mode(&lost_mode).as_str(), "readonly");
        assert_eq!(opened(&chosen, &lost_mode), None);
        assert_eq!(opened(&chosen, &catalog), Some(picked));
        let mut renamed = offering();
        renamed.delegations.clear();
        let mut lost = drafted(Catalog::new(renamed));
        lost.preselected = Some(qwen.clone());
        let mut selected = chosen.clone();
        selected.choice = Some(delegation.clone());
        assert_eq!(selected.choice(&lost), Some(&delegation));
        assert_eq!(opened(&selected, &lost), None);
        assert_eq!(opened(&selected, &catalog).unwrap().0, delegation);
        selected.choice = Some(qwen.clone());
        assert_eq!(opened(&selected, &lost).unwrap().0, qwen);
        // Nothing listed, nothing is shown chosen and nothing starts.
        let every = ["anthropic", "openai", "local"].map(|name| name.parse().unwrap());
        let nothing = DraftCatalog {
            preselected: None,
            ..drafted(Catalog::new(offering()).signing_out(BTreeSet::from(every)))
        };
        assert_eq!(typed(Chosen::default()).choice(&nothing), None);
        assert_eq!(opened(&typed(Chosen::default()), &nothing), None);
        // A product switched to while the catalog held is still the previous one's starts
        // nothing.
        let security: HostName = "skyhook-security".parse().unwrap();
        let switched = typed(Chosen::default()).of_product(security.clone());
        assert!(
            switched
                .start(&catalog, &security, place.clone(), &[])
                .is_none()
        );
    }

    /// A session works in the directory typed, else the one asked for, else the newest
    /// used there, else the machine's own, else in none; and it starts with what was
    /// typed, else the scope form's message, else what is attached alone, each attachment
    /// without its file's name, and not at all with nothing to send or in no directory of
    /// its machine.
    #[test]
    fn a_session_starts_in_the_directory_and_with_the_message_chosen() {
        let used = [TargetPath::new("/u1"), TargetPath::new("/u2")];
        let own = TargetPath::new("/home");
        let mut chosen = Chosen::default();
        let at =
            |chosen: &Chosen, asked, used: &[TargetPath], own| chosen.workspace(asked, used, own);
        assert_eq!(at(&chosen, None, &[], None), "");
        assert_eq!(at(&chosen, None, &[], Some(&own)), "/home");
        assert_eq!(at(&chosen, None, &used, Some(&own)), "/u1");
        assert_eq!(at(&chosen, Some("/a"), &used, Some(&own)), "/a");
        chosen.destination = Some((MachineId(1), Some("/t".to_owned())));
        assert_eq!(at(&chosen, Some("/a"), &used, Some(&own)), "/t");

        let on = |path: &str| Place::Machine {
            machine: MachineId(1),
            workspace: TargetPath::new(path),
        };
        let product: HostName = "skyhook".parse().unwrap();
        let mut catalog = catalog();
        let started =
            |chosen: &Chosen, catalog: &DraftCatalog, place, attached: &[Attachment]| match chosen
                .start(
                catalog, &product, place, attached,
            )? {
                Opening::New { message, .. } => {
                    let first = message.unwrap();
                    Some((first.text, first.attachments))
                }
                Opening::Resume { .. } => unreachable!(),
            };
        let said = |text: &str| Some((text.to_owned(), Vec::new()));
        let mut chosen = Chosen::default();
        assert_eq!(started(&chosen, &catalog, on("/w"), &[]), None);
        chosen.message = "  ".to_owned();
        assert_eq!(started(&chosen, &catalog, on("/w"), &[]), None);
        let note = Attachment::Text {
            file: Some("notes.txt".into()),
            content: "a note".to_owned(),
        };
        let pasted = vec![Attachment::Text {
            file: None,
            content: "a note".to_owned(),
        }];
        let attached = std::slice::from_ref(&note);
        let alone = Some((String::new(), pasted.clone()));
        assert_eq!(started(&chosen, &catalog, on("/w"), attached), alone);
        chosen.message = "Fix it".to_owned();
        assert_eq!(started(&chosen, &catalog, on(" "), &[]), None);
        assert_eq!(started(&chosen, &catalog, on("/w"), &[]), said("Fix it"));
        let scratch = started(&chosen, &catalog, Place::Scratch, &[]);
        assert_eq!(scratch, said("Fix it"));
        catalog.form = Some(form());
        chosen.message = String::new();
        let formed = Some(("Analyze the workspace.".to_owned(), pasted));
        assert_eq!(started(&chosen, &catalog, on("/w"), attached), formed);
    }

    fn form() -> ScopeForm {
        ScopeForm {
            title: "Scope".to_owned(),
            fields: vec![
                Field {
                    name: "Shortlist".to_owned(),
                    prompt: String::new(),
                    kind: FieldKind::Choice(
                        Options::new(vec!["low".into(), "high".into()], 1).unwrap(),
                    ),
                },
                Field {
                    name: "Workers".to_owned(),
                    prompt: String::new(),
                    kind: FieldKind::Integer {
                        value: 6,
                        range: 1..=16,
                    },
                },
            ],
            message: "Analyze the workspace.".to_owned(),
        }
    }

    /// A scope field holds what was chosen of it where the field offers that, else its own
    /// default; a number typed is one only as a whole number in the field's range.
    #[test]
    fn a_scope_holds_each_answer_its_field_offers() {
        let mut catalog = catalog();
        catalog.form = Some(form());
        let reply = |chosen: &Chosen| {
            let host = &catalog.catalog.profile.host;
            match chosen.start(&catalog, host, Place::Scratch, &[])? {
                Opening::New { scope, .. } => scope,
                Opening::Resume { .. } => unreachable!(),
            }
        };
        let mut chosen = Chosen::default();
        chosen.scope.insert(0, Answer::Choice(0));
        for n in 1..=16 {
            let text = format!(" {n:02} ");
            chosen.scope.insert(1, Answer::Number(text.clone()));
            assert_eq!(
                chosen.fields(&catalog)[1],
                ScopeValue::Number { text, value: Ok(n) }
            );
            assert_eq!(
                reply(&chosen),
                Some(vec![FieldValue::Choice(0), FieldValue::Integer(n)])
            );
        }
        for text in ["", "x", "-1", "0", "17", "65536"] {
            chosen.scope.insert(1, Answer::Number(text.to_owned()));
            assert_eq!(
                chosen.fields(&catalog)[1],
                ScopeValue::Number {
                    text: text.to_owned(),
                    value: Err("A whole number from 1 to 16.".to_owned()),
                }
            );
            assert_eq!(reply(&chosen), None);
        }
        // Stale choices and answers of the wrong kind leave the field at its default.
        chosen.scope.insert(0, Answer::Choice(9));
        chosen.scope.insert(1, Answer::Choice(0));
        assert_eq!(reply(&chosen), Some(catalog.form.as_ref().unwrap().reply()));
    }

    /// A session is of the product picked while its form may start it, else of the first
    /// it may (a chat's form, of the chat product in the scratch place); on the machine
    /// picked, else the one asked for, else the first. A typed path pins even a default
    /// machine. Another product keeps what was typed and where.
    #[test]
    fn a_session_starts_of_the_product_and_on_the_machine_chosen() {
        let offer = |host: &str, place, presentation| Offered {
            profile: Profile {
                host: host.parse().unwrap(),
                presentation,
                ..offering().profile
            },
            place,
        };
        let offered = [
            offer("a", PlaceKind::Machine, Presentation::Workbench),
            offer("b", PlaceKind::Machine, Presentation::Workbench),
            offer("d", PlaceKind::Scratch, Presentation::Workbench),
            offer("c", PlaceKind::Scratch, Presentation::Chat),
        ];
        let of = |chosen: &Chosen, starter| {
            let product = chosen.product(starter, &offered);
            product.map(|offered| offered.profile.host.to_string())
        };
        let picked = |product: &str| Chosen {
            product: Some(product.parse().unwrap()),
            ..Chosen::default()
        };
        assert_eq!(
            of(&Chosen::default(), Starter::Session).as_deref(),
            Some("a")
        );
        assert_eq!(of(&picked("b"), Starter::Session).as_deref(), Some("b"));
        assert_eq!(of(&picked("c"), Starter::Session).as_deref(), Some("a"));
        assert_eq!(of(&picked("b"), Starter::Chat).as_deref(), Some("c"));
        assert_eq!(of(&Chosen::default(), Starter::Chat).as_deref(), Some("c"));

        let (a, b) = (MachineId(2), MachineId(3));
        let mut typed = picked("a");
        assert_eq!(typed.machine(Some(a), Some(b)), Some(a));
        let default = typed.machine(None, Some(a)).unwrap();
        typed.destination = Some((default, Some(" /t ".to_owned())));
        typed.message = "go".to_owned();
        typed.choice = Some(ModelChoice::Model("local/qwen".parse().unwrap()));
        for starting in [Some(b), None, Some(a)] {
            assert_eq!(typed.machine(Some(b), starting), Some(a));
            assert_eq!(typed.workspace(None, &[], None), " /t ");
        }
        let other = typed.of_product("b".parse().unwrap());
        assert_eq!(other.message, "go");
        assert_eq!(other.destination, typed.destination);
        assert_eq!(other.choice, None);
        typed.destination = Some((b, None));
        assert_eq!(typed.workspace(Some("/on-a"), &[], None), "");
    }
}
