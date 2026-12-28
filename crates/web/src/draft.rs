//! What a person chooses of a new session before opening it: what it runs on, from the one
//! list of delegations and models a catalog offers, its mode, approvals, MCP servers and
//! scope, and its first message, kept as the workspace and catalog change. An unavailable
//! choice waits for replacement or restoration.
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use skyhook_base::hex::Sha256;
use skyhook_display::agent::{RowId, Seen};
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
    Attendance, Catalog, DraftCatalog, FirstMessage, Listed, ModeStatus, Offered, Opening, Picked,
    Place, PlaceKind, PreferencesFor, Selection,
};
use skyhook_display::{EditEnd, Enqueue, FinishEdit, Queued};
use skyhook_media::Attachment;

/// The selection for one message. Only an absent choice follows the root.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Next {
    pub choice: Option<ModelChoice>,
    pub changed: bool,
    pub gone: Option<ModelChoice>,
    pub root_gone: bool,
    pub mode: Option<ModeName>,
    mode_status: ModeStatus,
}

impl Next {
    pub fn of(
        root: &AgentOutline,
        catalog: &Catalog,
        choice: Option<ModelChoice>,
        mode: Option<ModeName>,
    ) -> Self {
        let running = root.choice();
        let root_gone = !catalog.offers(&running) || catalog.model(&root.model).is_none();
        let available = choice
            .as_ref()
            .map_or(!root_gone, |picked| catalog.lists(picked));
        let mode_status = match &mode {
            Some(name) => catalog.mode_status(name, None),
            None => root.mode_status(catalog),
        };
        Self {
            changed: choice.as_ref().is_some_and(|chosen| *chosen != running),
            gone: (!available).then(|| choice.clone().unwrap_or_else(|| running.clone())),
            choice: choice.or_else(|| (!root_gone).then_some(running)),
            root_gone,
            mode: mode.or_else(|| root.mode.clone()),
            mode_status,
        }
    }

    pub fn mode_label(&self) -> String {
        self.mode
            .as_ref()
            .map(|name| mode_label(name, self.mode_status))
            .unwrap_or_default()
    }

    pub fn unavailable_mode(&self) -> Option<String> {
        mode_note(self.mode.as_ref()?, self.mode_status)
    }

    /// Even a chat's single mode needs a picker when its grants have widened.
    pub fn pick_mode(&self, chat: bool) -> bool {
        !chat || self.mode_status != ModeStatus::Ready
    }

    pub fn selection(self) -> Option<Selection> {
        (self.mode_status == ModeStatus::Ready && self.gone.is_none()).then_some(Selection {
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
pub fn choices(catalog: &Catalog, recent: &[ModelChoice]) -> Vec<Choice> {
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
    catalog.by_recency(recent).into_iter().map(choice).collect()
}

fn mode_label(name: &ModeName, status: ModeStatus) -> String {
    match status {
        ModeStatus::Ready => name.to_string(),
        ModeStatus::Unavailable => format!("{name} · unavailable"),
        ModeStatus::Reselect => "Choose mode".to_owned(),
    }
}

fn mode_note(name: &ModeName, status: ModeStatus) -> Option<String> {
    (status == ModeStatus::Unavailable).then(|| {
        format!("Mode {name} is unavailable. Choose another mode or wait for it to return.")
    })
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

    /// The requested product if still offered here, otherwise the first available one.
    pub fn product<'a>(
        self,
        offered: &'a [Offered],
        requested: Option<&HostName>,
    ) -> Option<&'a Offered> {
        let picked = requested.and_then(|name| {
            self.products(offered)
                .find(|item| &item.profile.host == name)
        });
        picked.or_else(|| self.products(offered).next())
    }
}

/// Keep what the person saw, not just the saved preference. Even if that
/// choice disappears, the new catalog must validate it rather than replace it.
#[derive(Default)]
pub struct Defaults {
    pub last: Option<Selection>,
    shown: Option<Shown>,
}

struct Shown {
    key: PreferencesFor,
    configured: (Option<ModelChoice>, ModeName),
    current: (Option<ModelChoice>, ModeName),
}

impl Defaults {
    /// A new catalog always changes what's available, even while the displayed
    /// defaults are held for a picker or a message already being written.
    pub fn apply(&mut self, key: &PreferencesFor, catalog: &mut DraftCatalog, follow: bool) {
        let configured = catalog.defaults(None);
        let current = match self.shown.take() {
            Some(shown) if !follow && &shown.key == key => shown.current,
            _ => catalog.defaults(self.last.as_ref()),
        };
        (catalog.preselected, catalog.default_mode) = current.clone();
        self.shown = Some(Shown {
            key: key.clone(),
            configured,
            current,
        });
    }

    /// A selection push and the end of a transient hold both use the latest
    /// configured defaults, not an earlier preference applied on top of them.
    pub fn refresh(&mut self, catalog: &mut DraftCatalog) -> bool {
        let Some(shown) = &mut self.shown else {
            return false;
        };
        (catalog.preselected, catalog.default_mode) = shown.configured.clone();
        let next = catalog.defaults(self.last.as_ref());
        let changed = next != shown.current;
        (catalog.preselected, catalog.default_mode) = next.clone();
        shown.current = next;
        changed
    }
}

/// What a person chose of a new session's options; anything not chosen is the catalog's.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Chosen {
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
    pub fn follows_defaults(&self, picking: bool, attachments: bool) -> bool {
        !picking && !attachments && *self == Self::default()
    }

    /// The same composer can be editing another draft by the time a new
    /// session opens. Consume only the text that was accepted.
    pub fn accepted(&mut self, sent: &Self) -> bool {
        let unchanged = self == sent;
        if self.message == sent.message {
            self.message.clear();
        }
        unchanged
    }

    /// A different product keeps the message but offers its own choices.
    pub fn switch_product(&mut self) {
        *self = Self {
            message: std::mem::take(&mut self.message),
            ..Self::default()
        };
    }

    /// Keep the choice visible even when the catalog stops listing it.
    pub fn choice<'a>(&'a self, catalog: &'a DraftCatalog) -> Option<&'a ModelChoice> {
        self.choice.as_ref().or(catalog.preselected.as_ref())
    }

    pub fn mode<'a>(&'a self, catalog: &'a DraftCatalog) -> &'a ModeName {
        self.mode.as_ref().unwrap_or(&catalog.default_mode)
    }

    pub fn mode_label(&self, catalog: &DraftCatalog) -> String {
        let name = self.mode(catalog);
        mode_label(name, catalog.catalog.mode_status(name, None))
    }

    /// Unlike a named command-line choice, a web choice needs a signed-in provider.
    pub fn unavailable(&self, catalog: &DraftCatalog) -> Option<String> {
        if let Some(choice) = self.choice(catalog)
            && !catalog.catalog.lists(choice)
        {
            return Some(format!(
                "{choice} is unavailable. Choose another model or delegation, or wait for it to return."
            ));
        }
        let mode = self.mode(catalog);
        mode_note(mode, catalog.catalog.mode_status(mode, None))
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
    /// run on, or a scope number is refused.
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

/// Keep the original draft, including any local file names and implicit choices,
/// for a refusal. Only the resolved selection goes to the queue.
pub fn enqueue(message: &Queued, selection: Selection, seen: Seen) -> Enqueue {
    let attachments = message.attachments.iter().cloned().map(unnamed).collect();
    Enqueue {
        prompts: vec![selection.prompt(message.text.clone(), attachments)],
        seen,
    }
}

/// `attachment` sent as its contents alone, as a paste is: a browser's file names no place
/// the session can read, so its name is the box's alone.
fn unnamed(attachment: Attachment) -> Attachment {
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

    pub fn finish(&mut self, end: EditEnd) -> FinishEdit {
        let Self::Active(edit) = std::mem::take(self) else {
            unreachable!("only an active edit can be submitted");
        };
        let row = edit.row;
        let (end, save) = match end {
            EditEnd::Save(message) => (
                EditEnd::Save(edit.replacement(message.clone())),
                Some((edit, message)),
            ),
            end => (end, None),
        };
        *self = Self::Finishing { save, left: false };
        FinishEdit { row, end }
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
            capabilities: CapabilitySet::default(),
            location: skyhook_tools::target::ExecutionLocation::root("/w".into()),
            owner_job: None,
            brief: None,
            todos: Vec::new(),
            failure: None,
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
        let request = draft.selection().unwrap();
        assert_eq!((request.choice, request.mode), (choice, mode));
        let EditEnd::Save(saved) = editing.finish(EditEnd::Save(edited.clone())).end else {
            panic!("save")
        };
        assert_eq!((saved.choice, saved.mode), (edited.choice, edited.mode));
    }

    #[test]
    fn two_sends_before_one_boundary_each_name_their_selection() {
        let catalog = Catalog::new(offering());
        let root = running("general".parse().unwrap());
        let first = Selection {
            choice: ModelChoice::Model("openai/fast".parse().unwrap()),
            mode: "readonly".parse().unwrap(),
        };
        // The first row is accepted but the root hasn't taken either row yet.
        let second = Selection {
            choice: root.choice(),
            mode: root.mode.clone().unwrap(),
        };
        for (row, expected) in [(1, first), (2, second)] {
            let choice = (row == 1).then(|| expected.choice.clone());
            let mode = (row == 1).then(|| expected.mode.clone());
            let next = Next::of(&root, &catalog, choice.clone(), mode.clone());
            let message = Queued {
                text: format!("message {row}"),
                choice,
                mode,
                attachments: vec![],
            };
            let selection = next.selection().unwrap();
            let request = enqueue(&message, selection, Seen::At(row - 1));
            let prompt = &request.prompts[0];
            assert_eq!(prompt.choice.as_ref(), Some(&expected.choice));
            assert_eq!(prompt.mode.as_ref(), Some(&expected.mode));
        }
    }

    #[test]
    fn a_retained_pick_waits_for_its_model_even_when_the_root_can_run() {
        let root = running("general".parse().unwrap());
        let choice = ModelChoice::Model("local/qwen".parse().unwrap());
        let next = |catalog: &Catalog| Next::of(&root, catalog, Some(choice.clone()), None);
        let catalog = Catalog::new(offering());
        let mut without = offering();
        without
            .models
            .shift_remove(&"local/qwen".parse::<ModelRef>().unwrap());
        let without = Catalog::new(without);
        assert!(Next::of(&root, &without, None, None).selection().is_some());
        let unavailable = next(&without);
        assert_eq!(unavailable.choice.as_ref(), Some(&choice));
        assert!(unavailable.selection().is_none());
        assert_eq!(next(&catalog).selection().unwrap().choice, choice);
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
        root.capabilities = CapabilitySet::from_iter([Read]);
        let implicit = Next::of(&root, &catalog, None, None);
        assert!(implicit.pick_mode(true));
        assert_eq!(implicit.mode_label(), "Choose mode");
        assert!(implicit.unavailable_mode().is_none());
        assert!(implicit.selection().is_none());

        let picked = Next::of(&root, &catalog, None, Some(chat.clone()));
        assert!(!picked.pick_mode(true));
        let request = picked.selection().unwrap();
        assert_eq!((request.choice, request.mode), (root.choice(), chat));

        root.capabilities = grants;
        let accepted = Next::of(&root, &catalog, None, None);
        assert!(!accepted.pick_mode(true));
        assert!(accepted.selection().is_some());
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
        for end in [
            EditEnd::Cancel,
            EditEnd::Remove,
            EditEnd::Save(message.clone()),
        ] {
            for accepted in [true, false] {
                let mut editing = active();
                let mut unsent = Unsent::default();
                let mut names = Names::default();
                let request = editing.finish(end.clone());
                assert_eq!(request.row, row);
                editing.leave();
                let retry = editing.complete(accepted, &mut names, &mut unsent);
                assert!(retry.is_none());
                match (&end, request.end) {
                    (EditEnd::Cancel, EditEnd::Cancel) | (EditEnd::Remove, EditEnd::Remove) => {}
                    (EditEnd::Save(_), EditEnd::Save(mut saved)) if accepted => {
                        names.restore(row, &mut saved.attachments);
                        assert_eq!(saved.attachments, message.attachments);
                    }
                    (EditEnd::Save(_), EditEnd::Save(_)) => {
                        let recovered = unsent.take(0);
                        assert_eq!(recovered.text, message.text);
                        assert_eq!(recovered.attachments, message.attachments);
                    }
                    _ => panic!("wrong edit request"),
                }
                assert!(unsent.messages().is_empty());
            }
        }

        // Without leaving, a refused save still has its hold and can be corrected.
        let mut editing = active();
        editing.finish(EditEnd::Save(message));
        let retry = editing
            .complete(false, &mut Names::default(), &mut Unsent::default())
            .unwrap();
        assert_eq!(retry.text, "replacement");
        assert_eq!(editing.finish(EditEnd::Cancel).row, row);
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
        let unmarked = choices(&catalog, &[]);
        assert!(unmarked.iter().all(|choice| choice.badge.is_none()));
        let catalog = catalog.owning(BTreeSet::from(["deep-work".parse().unwrap()]));
        let recent = ModelChoice::Model("openai/fast".parse().unwrap());
        let choices = choices(&catalog, &[recent]);
        let badges = Vec::from_iter(choices.iter().map(|choice| choice.badge.clone()));
        assert_eq!(badges, [None, Some(badge), None, None]);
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
                (false, "openai/fast", "gpt-5-mini · 128k context"),
                (true, "deep-work", "anthropic/deep"),
                (false, "anthropic/deep", "200k context"),
                (false, "local/qwen", "262.1k context · no images"),
            ]
        );
    }

    #[test]
    fn a_draft_follows_live_defaults_when_clean_and_keeps_validating_them() {
        let key = PreferencesFor {
            product: "skyhook".parse().unwrap(),
            place: Place::Machine {
                machine: MachineId(1),
                workspace: "/src".into(),
            },
        };
        let mut defaults = Defaults::default();
        let mut first = catalog();
        defaults.apply(&key, &mut first, true);
        let mut configured = catalog();
        configured.preselected = Some(ModelChoice::Model("openai/fast".parse().unwrap()));
        configured.default_mode = "readonly".parse().unwrap();
        let changed = configured.defaults(None);
        defaults.apply(&key, &mut configured, true);
        assert_eq!(configured.defaults(None), changed);

        // Neither a configuration push nor a new preference changes the pair
        // behind the message. Reconnecting to this draft follows the same rule.
        let last = Selection {
            choice: ModelChoice::Model("local/qwen".parse().unwrap()),
            mode: first.default_mode.clone(),
        };
        let mut writing = Chosen {
            message: "go".to_owned(),
            ..Chosen::default()
        };
        let mut pushed = catalog();
        defaults.last = Some(last.clone());
        defaults.apply(&key, &mut pushed, writing.follows_defaults(false, false));
        assert_eq!(pushed.defaults(None), changed);
        let mut unavailable = offering();
        unavailable
            .models
            .shift_remove(&"openai/fast".parse::<ModelRef>().unwrap());
        let mut unavailable = drafted(Catalog::new(unavailable));
        defaults.apply(&key, &mut unavailable, false);
        assert_eq!(unavailable.defaults(None), changed);
        assert!(
            writing
                .start(&unavailable, &key.product, key.place.clone(), &[])
                .is_none()
        );
        defaults.apply(&key, &mut first, false);
        assert_eq!(first.defaults(None), changed);
        assert!(
            writing
                .start(&first, &key.product, key.place.clone(), &[])
                .is_some()
        );

        // Clearing the last unfinished input releases the hold without a push.
        writing.message.clear();
        assert!(!writing.follows_defaults(false, true));
        assert!(writing.follows_defaults(false, false));
        assert!(defaults.refresh(&mut first));
        assert_eq!(first.defaults(None), (Some(last.choice), last.mode));

        // Closing a picker releases the hold only if nothing was picked.
        assert!(!writing.follows_defaults(true, false));
        defaults.last = Some(Selection {
            choice: ModelChoice::Model("openai/fast".parse().unwrap()),
            mode: "readonly".parse().unwrap(),
        });
        assert!(defaults.refresh(&mut first));
        assert_eq!(first.defaults(None), changed);
        writing.mode = Some(first.default_mode.clone());
        assert!(!writing.follows_defaults(false, false));
        let elsewhere = PreferencesFor {
            place: Place::Machine {
                machine: MachineId(2),
                workspace: "/src".into(),
            },
            ..key
        };
        let mut moved = catalog();
        defaults.last = None;
        defaults.apply(&elsewhere, &mut moved, false);
        assert_eq!(moved.defaults(None), catalog().defaults(None));
    }

    /// Only an absent choice takes a default. Losing an explicit selection stops
    /// the opening until the person replaces it or the catalog offers it again.
    #[test]
    fn an_opening_waits_for_the_choices_it_names() {
        let place = Place::Machine {
            machine: MachineId(1),
            workspace: "~/src".into(),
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
        let key = PreferencesFor {
            product: catalog.catalog.profile.host.clone(),
            place: place.clone(),
        };
        let mut preferences = Defaults::default();
        let last = Selection {
            choice: qwen.clone(),
            mode: "readonly".parse().unwrap(),
        };
        let mut defaults = catalog.clone();
        preferences.last = Some(last);
        preferences.apply(&key, &mut defaults, true);
        let mut fresh = typed(Chosen::default());
        assert_eq!(
            opened(&fresh, &defaults),
            Some((
                qwen.clone(),
                Some("readonly".into()),
                ask,
                names(&["postgres"])
            ))
        );
        fresh.choice = Some(delegation.clone());
        fresh.mode = Some("general".parse().unwrap());
        assert_eq!(opened(&fresh, &defaults), opened(&fresh, &catalog));
        // Its provider signed out, the choice is held: the catalog still offers it.
        let local = BTreeSet::from(["local".parse().unwrap()]);
        let mut signed_out = drafted(Catalog::new(offering()).signing_out(local));
        preferences.apply(&key, &mut signed_out, true);
        assert_eq!(
            opened(&typed(Chosen::default()), &signed_out).unwrap().0,
            delegation
        );
        assert_eq!(opened(&chosen, &signed_out), None);
        // Held though the list leaves it out, the field names it by its name alone.
        let listed = choices(&signed_out.catalog, &[]);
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
        assert_eq!(chosen.mode_label(&lost_mode), "readonly · unavailable");
        assert_eq!(opened(&chosen, &lost_mode), None);

        // A retained pick in a live composer doesn't fall back to the running mode.
        let root = running(catalog.default_mode.clone());
        let next =
            |catalog: &DraftCatalog| Next::of(&root, &catalog.catalog, None, chosen.mode.clone());
        let missing = next(&lost_mode);
        assert_eq!(missing.mode_label(), chosen.mode_label(&lost_mode));
        assert_eq!(missing.unavailable_mode(), chosen.unavailable(&lost_mode));
        assert!(missing.selection().is_none());
        assert_eq!(
            next(&catalog).selection().unwrap().mode.as_str(),
            "readonly"
        );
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
        let mut switched = typed(Chosen::default());
        switched.switch_product();
        assert!(
            switched
                .start(&catalog, &security, place.clone(), &[])
                .is_none()
        );
    }

    /// Switching workspaces carries the same message and attachments. A scope form's
    /// message fills an empty composer; otherwise an attachment alone can start it.
    #[test]
    fn a_session_starts_in_the_workspace_with_its_first_message() {
        let workspace = Place::Machine {
            machine: MachineId(1),
            workspace: "/src".into(),
        };
        let product: HostName = "skyhook".parse().unwrap();
        let mut catalog = catalog();
        let started =
            |chosen: &Chosen, catalog: &DraftCatalog, place: &Place, attached: &[Attachment]| {
                match chosen.start(catalog, &product, place.clone(), attached)? {
                    Opening::New {
                        message,
                        place: started,
                        ..
                    } => {
                        assert_eq!(&started, place);
                        let first = message.unwrap();
                        Some((first.text, first.attachments))
                    }
                    Opening::Resume { .. } => unreachable!(),
                }
            };
        let mut chosen = Chosen::default();
        assert_eq!(started(&chosen, &catalog, &workspace, &[]), None);
        chosen.message = "  ".to_owned();
        assert_eq!(started(&chosen, &catalog, &workspace, &[]), None);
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
        assert_eq!(started(&chosen, &catalog, &workspace, attached), alone);
        chosen.message = "Fix it".to_owned();
        let other = Place::Machine {
            machine: MachineId(2),
            workspace: "/src".into(),
        };
        for place in [&workspace, &other] {
            assert_eq!(
                started(&chosen, &catalog, place, attached),
                Some(("Fix it".to_owned(), pasted.clone()))
            );
        }
        let sent = chosen.clone();
        chosen.message = "Next task".to_owned();
        assert!(!chosen.accepted(&sent));
        assert_eq!(chosen.message, "Next task");
        chosen = sent.clone();
        let scratch = started(&chosen, &catalog, &Place::Scratch, &[]);
        assert_eq!(scratch, Some(("Fix it".to_owned(), Vec::new())));
        assert!(chosen.accepted(&sent));
        assert_eq!(started(&chosen, &catalog, &other, &[]), None);
        catalog.form = Some(form());
        let formed = Some(("Analyze the workspace.".to_owned(), pasted));
        assert_eq!(started(&chosen, &catalog, &workspace, attached), formed);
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
    /// it may (a chat's form, of the chat product in the scratch place). Another
    /// product keeps the message but not the choice of model.
    #[test]
    fn a_session_starts_of_the_product_chosen() {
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
        let of = |starter: Starter, name: Option<&str>| {
            let requested = name.map(|name| name.parse().unwrap());
            starter
                .product(&offered, requested.as_ref())
                .map(|offered| offered.profile.host.to_string())
        };
        assert_eq!(of(Starter::Session, None).as_deref(), Some("a"));
        assert_eq!(of(Starter::Session, Some("b")).as_deref(), Some("b"));
        assert_eq!(of(Starter::Session, Some("c")).as_deref(), Some("a"));
        assert_eq!(of(Starter::Chat, Some("b")).as_deref(), Some("c"));
        assert_eq!(of(Starter::Chat, None).as_deref(), Some("c"));

        let mut typed = Chosen {
            message: "go".to_owned(),
            choice: Some(ModelChoice::Model("local/qwen".parse().unwrap())),
            ..Chosen::default()
        };
        typed.switch_product();
        assert_eq!(typed.message, "go");
        assert_eq!(typed.choice, None);
    }
}
