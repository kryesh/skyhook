//! The entries of one kind of configuration as a settings screen holds them: what the
//! configuration subscription reads of each, by whose it is, as a list shows it, and the changes
//! made of them. An entry is its row from what is read to every change made of it; the
//! drafts a person edits of entries are in [`drafts`], and of values in [`values`].

mod drafts;
mod values;

pub use drafts::{Draft, Drafts, Saving};
pub use values::{DefaultKey, SentValues, ValueAction, ValuesDraft};

use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;
use serde_json::{Map, Value};
use skyhook_base::decode::{Layer, Record, Segment};
use skyhook_config::target::MachineName;
use skyhook_display::MachineOwner;
use skyhook_display::accounts::AccountName;
use skyhook_display::config::Revision;
use skyhook_display::config::effective::{
    Configuration, EffectiveEntry, Origin, Routes, Shared, Shown,
};
use skyhook_display::config::row::{Name, Row};
use skyhook_display::config::skill::SkillDirectory;
use skyhook_display::mcp::McpDefault;
use skyhook_display::provider::model::{ModelName, ModelRef, ProviderName};

use crate::settings::{self, Edit, Offered, Path};

/// Whose an entry, or a machine, is: the system's, shared with every account; the
/// account's own; or another account's, by its name, which only an admin is served and none
/// writes here. The one rule of whose each is, which every settings list shows and keeps by.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Owner {
    Shared,
    You,
    Account(AccountName),
}

impl Owner {
    /// Whose an entry the server serves from `origin` is: a built-in one the system's.
    pub fn of(origin: &Origin) -> Self {
        match origin {
            Origin::BuiltIn | Origin::System => Self::Shared,
            Origin::User => Self::You,
            Origin::Account(account) => Self::Account(account.clone()),
        }
    }

    /// Whose a skill directory the server serves is: of another account's where it names
    /// one, else of its layer's.
    pub fn of_skill(skill: &SkillDirectory) -> Self {
        Self::of_layer(skill.layer, skill.account.as_ref())
    }

    /// Whose what the server serves of `layer`, of the other account `account` where it
    /// names one, is.
    pub fn of_layer(layer: Layer, account: Option<&AccountName>) -> Self {
        match account {
            Some(account) => Self::Account(account.clone()),
            None => Self::in_layer(layer),
        }
    }

    /// Whose a machine the server lists as `owner`'s is, to the account `me`.
    pub fn of_machine(owner: &MachineOwner, me: &str) -> Self {
        match owner {
            MachineOwner::System => Self::Shared,
            MachineOwner::Account(account) => Self::of_account(account, me),
        }
    }

    /// Whose what the account `account` owns is, to the account `me`.
    pub fn of_account(account: &AccountName, me: &str) -> Self {
        match account.as_str() == me {
            true => Self::You,
            false => Self::Account(account.clone()),
        }
    }

    /// The layer its entries are written in, where the account writes one.
    pub fn layer(&self) -> Option<Layer> {
        match self {
            Self::Shared => Some(Layer::System),
            Self::You => Some(Layer::User),
            Self::Account(_) => None,
        }
    }

    /// The owner of what is written in `layer`.
    pub fn in_layer(layer: Layer) -> Self {
        match layer {
            Layer::System => Self::Shared,
            Layer::User => Self::You,
        }
    }

    /// Whether the account, an admin where `admin` says, changes what it owns.
    pub fn writes(&self, admin: bool) -> bool {
        match self {
            Self::You => true,
            Self::Shared => admin,
            Self::Account(_) => false,
        }
    }

    /// Its words in a list's Owner column.
    pub fn words(&self) -> String {
        match self {
            Self::Shared => "Shared".to_owned(),
            Self::You => "You".to_owned(),
            Self::Account(account) => account.to_string(),
        }
    }
}

/// Which of what a settings list holds it shows: what the account owns, or all of it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Tab {
    Mine,
    #[default]
    All,
}

/// Which entries a list holds: of whose, every owner's it is served, or one owner's alone,
/// as a machine's rows are of the machine its owner's of that name; and of those, the tab
/// shown.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Shows {
    pub only: Option<Owner>,
    pub tab: Tab,
}

impl Shows {
    /// Whether it shows what `owner` owns.
    pub fn holds(&self, owner: &Owner) -> bool {
        let of = self.only.as_ref().is_none_or(|only| only == owner);
        of && (self.tab == Tab::All || *owner == Owner::You)
    }

    /// Whose a new entry may be, of the owners it holds, as the account, an admin where
    /// `admin` says, writes them: its own first.
    pub fn adds(&self, admin: bool) -> Vec<Layer> {
        let layers = [Layer::User, Layer::System].into_iter();
        let held = |layer: &Layer| {
            let owner = Owner::in_layer(*layer);
            owner.writes(admin) && self.only.as_ref().is_none_or(|only| *only == owner)
        };
        layers.filter(held).collect()
    }

    /// A product declares one delegation table. Each owner with rows in it has one
    /// list entry; writable layers without rows are creation choices instead.
    pub fn delegation(&self, held: &Configuration, section: &Name) -> DelegationTable {
        let mut rows = BTreeMap::<Owner, Vec<EffectiveEntry>>::new();
        // Include the system rows an admin's own rows replace, just as in the editor.
        for entry in held.shown() {
            if !matches!(&entry.row, Row::Entry { machine: None, section: at, .. } if at == section)
            {
                continue;
            }
            let owner = Owner::of(&entry.layer);
            if self.holds(&owner) {
                rows.entry(owner).or_default().push(entry);
            }
        }
        let mut adds = self.adds(held.admin);
        adds.retain(|layer| {
            let owner = Owner::in_layer(*layer);
            self.holds(&owner) && !rows.contains_key(&owner)
        });
        DelegationTable { rows, adds }
    }
}

#[derive(Default, PartialEq)]
pub struct DelegationTable {
    pub rows: BTreeMap<Owner, Vec<EffectiveEntry>>,
    pub adds: Vec<Layer>,
}

/// The shared document's entry sections. Product documents declare their own names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Section {
    Providers,
    Delegations,
    Mcp,
    Modes,
    Targets,
}

impl Section {
    pub fn key(self) -> &'static str {
        match self {
            Self::Providers => "providers",
            Self::Delegations => "delegations",
            Self::Mcp => "mcp",
            Self::Modes => "modes",
            Self::Targets => "targets",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Providers => "Providers",
            Self::Delegations => "Delegations",
            Self::Mcp => "MCP servers",
            Self::Modes => "Modes",
            Self::Targets => "Targets",
        }
    }

    pub fn noun(self) -> &'static str {
        match self {
            Self::Providers => "provider",
            Self::Delegations => "delegation",
            Self::Mcp => "server",
            Self::Modes => "mode",
            Self::Targets => "target",
        }
    }
}

/// Which entries a screen edits: those of one section, of the document's top level or of
/// one machine's rows; of those, where `origin` is given, the ones whose connection starts
/// from that machine; and, where `switched_by` names one, the value beside them by which
/// the account switches each on or off for its new sessions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Kind {
    pub section: Section,
    pub machine: Option<MachineName>,
    pub origin: Option<MachineName>,
    pub switched_by: Option<Name>,
    /// Layers in which this name selects a different machine.
    pub shadowed: Vec<Owner>,
}

/// The setting of a target that names the machine its connection starts from.
pub const ORIGIN: &str = "origin";

impl Kind {
    /// The entries of `section` of the top level.
    pub fn of(section: Section) -> Self {
        Self {
            section,
            machine: None,
            origin: None,
            switched_by: None,
            shadowed: Vec::new(),
        }
    }

    /// The value switching these entries, of their machine or of the top level.
    fn switch_row(&self) -> Option<Row> {
        Some(Row::Value {
            machine: self.machine.clone(),
            key: self.switched_by.clone()?,
        })
    }

    /// Whether `entry`, one of these, is on in the account's new sessions, as the server
    /// says it is: none where these are not switched.
    pub fn on(&self, entry: &EffectiveEntry) -> Option<bool> {
        self.switched_by.as_ref()?;
        entry.starts.map(|starts| starts == McpDefault::On)
    }

    /// The change that switches the entry `name` of these `on` in the account's new
    /// sessions, its other switches as `held` reads them.
    pub fn switch(&self, name: &str, on: bool, held: &[EffectiveEntry]) -> Option<Changing> {
        let row = self.switch_row()?;
        let own = (held.iter()).find(|held| held.row == row && held.layer == Origin::User);
        let (mut switches, expected) = match own.map(|own| &own.shown) {
            Some(Shown::Written(written)) => (
                written.value.as_object().cloned().unwrap_or_default(),
                Expected::Revision(written.revision.clone()),
            ),
            _ => (Map::new(), Expected::Absent),
        };
        switches.insert(name.to_owned(), on.into());
        Some(Changing {
            row,
            change: Change::Put(Value::Object(switches)),
            expected: Some(expected),
        })
    }

    /// Membership depends on the value only for targets bound to an origin.
    fn holds(&self, entry: &EffectiveEntry) -> bool {
        let Row::Entry {
            machine, section, ..
        } = &entry.row
        else {
            return false;
        };
        if section.as_str() != self.section.key()
            || *machine != self.machine
            || self.shadowed.contains(&Owner::of(&entry.layer))
        {
            return false;
        }
        let Some(origin) = &self.origin else {
            return true;
        };
        let value = match &entry.shown {
            Shown::Written(written) => &written.value,
            Shown::BuiltIn(value) => value,
            Shown::Shared(Shared::Target(target)) => target.settings(),
            Shown::Shared(_) => return false,
        };
        value.get(ORIGIN).and_then(Value::as_str) == Some(origin.as_str())
    }

    /// The row of the entry `name` of these.
    pub fn row(&self, name: Name) -> Row {
        Row::Entry {
            machine: self.machine.clone(),
            section: self.section.key().parse().expect("a section key"),
            name,
        }
    }

    /// What a new entry of these writes before anything is chosen: of a machine's targets,
    /// the machine it starts from.
    fn fresh(&self, record: &Record) -> settings::Entry {
        let mut entry = settings::Entry::fresh(record);
        if let Some(origin) = &self.origin {
            let path = [ORIGIN.to_owned()];
            let put = Edit::Put(Value::String(origin.as_str().to_owned()));
            entry
                .apply(record, &path, put)
                .expect("an origin is no name");
        }
        entry
    }
}

/// An entry a screen shows, as a pick names it: one saved by whose it is and its row, or a
/// draft of a new one in a layer.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Key {
    Saved(Owner, Row),
    New(u64, Layer),
}

impl Key {
    /// The words a list keys its row by, which no other entry's are.
    pub fn id(&self) -> String {
        let owner = match self.owner() {
            Owner::Shared => "system".to_owned(),
            Owner::You => "user".to_owned(),
            Owner::Account(account) => format!("account {account}"),
        };
        match self {
            Self::Saved(_, row) => format!("{owner} {row}"),
            Self::New(draft, _) => format!("{owner} new {draft}"),
        }
    }

    pub fn owner(&self) -> Owner {
        match self {
            Self::Saved(owner, _) => owner.clone(),
            Self::New(_, layer) => Owner::in_layer(*layer),
        }
    }
}

/// What a change names of the row it changes: the revision it was read at, or that there was
/// none.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Expected {
    Revision(Revision),
    #[default]
    Absent,
}

/// The revision an edit saves over. Submitting does not end the edit: the answer
/// advances its revision, but only retires the typing it actually submitted.
#[derive(Clone, Debug, Default, PartialEq)]
struct Edits {
    expected: Expected,
    typed: u64,
    submitted: Option<(u64, Expected)>,
    /// Revisions replaced by successful saves the subscription hasn't caught up to yet.
    past: Vec<Expected>,
}

impl Edits {
    fn saving(&self) -> bool {
        self.submitted.is_some()
    }

    fn changed(&self) -> bool {
        self.typed != 0
    }

    fn edit(&mut self) {
        self.typed += 1;
    }

    /// Typing back to the old value during a save is an edit over the submitted
    /// value. Only release the original revision once we know the answer.
    fn settle(&mut self, at: &Expected, unchanged: bool) -> bool {
        if self.saving() || (self.changed() && !unchanged) {
            return false;
        }
        self.typed = 0;
        self.expected.clone_from(at);
        true
    }

    /// The condition checks the revision editing started from. Keep the read
    /// being replaced separately: even Overwrite can get ahead of the push.
    fn submit(&mut self, before: Expected, overwrite: bool) -> Option<Expected> {
        self.submitted = Some((self.typed, before));
        (!overwrite).then(|| self.expected.clone())
    }

    fn cancel(&mut self) {
        self.submitted = None;
    }

    fn saved(&mut self, revision: Option<Revision>) {
        let (typed, before) = self.submitted.take().expect("a submitted edit");
        if typed == self.typed {
            self.typed = 0;
        }
        self.expected = revision.map_or(Expected::Absent, Expected::Revision);
        self.past.push(before);
    }

    /// A subscription can skip an intermediate write, including our own. Never
    /// wait for it to read a particular revision, only to pass the ones replaced.
    fn follows(&mut self, read: &Expected) -> bool {
        if *read != self.expected
            && let Some(index) = self.past.iter().position(|old| old == read)
        {
            self.past.drain(..index);
            return false;
        }
        self.past.clear();
        true
    }
}

/// A configuration request that failed, before placing any diagnostics on a form.
#[derive(Debug, PartialEq)]
pub struct Refusal {
    pub message: String,
    pub diagnostics: Vec<Diagnostic>,
    pub stale: bool,
}

#[derive(Debug, PartialEq, serde::Deserialize)]
pub struct Diagnostic {
    #[serde(flatten)]
    pub row: Option<Row>,
    #[serde(default)]
    pub path: Vec<Segment>,
    pub message: String,
}

/// Field notes, any form-wide error and the action eligible for Overwrite.
#[derive(Clone, Debug, PartialEq)]
pub struct Feedback<A = drafts::Action> {
    pub notes: Vec<(Path, String)>,
    pub said: Option<String>,
    pub stale: Option<A>,
}

impl Refusal {
    fn feedback<A>(
        self,
        action: A,
        place: impl Fn(&Row, &[String]) -> Option<Path>,
    ) -> Feedback<A> {
        let mut notes = Vec::new();
        let mut whole = Vec::new();
        for diagnostic in self.diagnostics {
            let at = diagnostic.row.as_ref().and_then(|row| {
                let path: Path = diagnostic
                    .path
                    .into_iter()
                    .map(|segment| match segment {
                        Segment::Key(key) => key,
                        Segment::Index(index) => index.to_string(),
                    })
                    .collect();
                place(row, &path)
            });
            match at {
                Some(path) => notes.push((path, diagnostic.message)),
                None => whole.push(diagnostic.message),
            }
        }
        let said = match (whole.is_empty(), notes.is_empty()) {
            (false, _) => Some(whole.join(" ")),
            (true, true) => Some(self.message),
            (true, false) => None,
        };
        Feedback {
            notes,
            said,
            stale: self.stale.then_some(action),
        }
    }
}

/// A change to one row.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Change {
    Put(Value),
    Delete,
    Rename(Name),
    /// Let the account, or every account, use the system's central MCP server the row is.
    Grant(Grantee),
    Withdraw(Grantee),
}

/// Whom a grant of a central MCP server is to.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Grantee {
    Every,
    Account(AccountName),
}

/// A row a change wrote, and the revision it is left at, which its next change names.
#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize)]
pub struct Written {
    pub row: Row,
    pub revision: Revision,
}

/// A change to one row, and what it expects of the row as it is made: none of a grant,
/// which moves no revision, or of a save that overwrites whatever is there.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Changing {
    pub row: Row,
    pub change: Change,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected: Option<Expected>,
}

/// What a screen shows of an entry of the kind.
#[derive(Clone, Debug, PartialEq)]
pub struct Item<'a> {
    pub key: Key,
    pub name: String,
    /// What the account reads of it.
    pub entry: &'a EffectiveEntry,
    /// It is the account's own and takes the place of the system's or the built-in one.
    pub replaces: bool,
}

/// The kind's entries a list shows, in the order `held` places them: of each row, the
/// entry of each owner `held` holds of it.
pub fn items<'a>(kind: &Kind, shows: &Shows, held: &'a [EffectiveEntry]) -> Vec<Item<'a>> {
    let ours = (held.iter()).filter(|entry| kind.holds(entry));
    let mut items = Vec::new();
    for entry in ours {
        let Row::Entry { name, .. } = &entry.row else {
            continue;
        };
        let owner = Owner::of(&entry.layer);
        if !shows.holds(&owner) {
            continue;
        }
        items.push(Item {
            replaces: owner == Owner::You && entry.replaces,
            key: Key::Saved(owner, entry.row.clone()),
            name: name.as_str().to_owned(),
            entry,
        });
    }
    items
}

/// The entries a setting in this layer can name. System settings can only name shared
/// entries, even when the admin's own entry replaces one for their sessions.
pub fn run_with<'a>(kind: &Kind, layer: Layer, held: &'a [EffectiveEntry]) -> Vec<Item<'a>> {
    let shows = Shows {
        only: (layer == Layer::System).then_some(Owner::Shared),
        tab: Tab::All,
    };
    let mut listed = items(kind, &shows, held);
    if layer == Layer::User {
        let replaced: BTreeSet<_> = listed
            .iter()
            .filter(|item| item.replaces)
            .map(|item| &item.entry.row)
            .collect();
        listed.retain(|item| {
            !matches!(item.key, Key::Saved(Owner::Account(_), _))
                && (item.replaces || !replaced.contains(&item.entry.row))
        });
    }
    listed
}

/// The models of the providers visible in this layer, named as `provider/model`.
pub fn models(held: &[EffectiveEntry], layer: Layer) -> Vec<String> {
    let listed = run_with(&Kind::of(Section::Providers), layer, held);
    let mut models = Vec::new();
    for item in listed {
        let Ok(provider) = item.name.parse::<ProviderName>() else {
            continue;
        };
        let value = match &item.entry.shown {
            Shown::Written(written) => &written.value,
            Shown::BuiltIn(value) => value,
            Shown::Shared(Shared::Provider { models: shared }) => {
                models.extend(
                    shared
                        .keys()
                        .map(|model| ModelRef::new(provider.clone(), model.clone()).to_string()),
                );
                continue;
            }
            Shown::Shared(_) => continue,
        };
        let named = value
            .get("models")
            .and_then(Value::as_object)
            .into_iter()
            .flatten();
        let named = named.filter_map(|(model, _)| model.parse::<ModelName>().ok());
        models.extend(named.map(|model| ModelRef::new(provider.clone(), model).to_string()));
    }
    models
}

/// The models the account's sessions run with and the targets its routes may name.
pub fn offered(held: &[EffectiveEntry], routes: Option<&Routes>) -> Offered {
    Offered {
        models: models(held, Layer::User),
        targets: routes
            .map(|routes| routes.origins.clone())
            .unwrap_or_default(),
        jumps: routes
            .map(|routes| routes.jumps.clone())
            .unwrap_or_default(),
    }
}

/// What an entry shows, as its kind's record writes it: the reader's own and an admin's
/// read of the system's as written; the system's as any other reader reads it, in the
/// record's words where they are the same, and only what the reader reads of it.
pub fn shown(shown: &Shown) -> Option<Value> {
    match shown {
        Shown::BuiltIn(value) => Some(value.clone()),
        Shown::Written(written) => Some(written.value.clone()),
        Shown::Shared(shared) => shared_value(shared),
    }
}

fn shared_value(shared: &Shared) -> Option<Value> {
    let mut value = Map::new();
    let mut put = |key: &str, held: Value| {
        if !held.is_null() {
            value.insert(key.to_owned(), held);
        }
    };
    match shared {
        Shared::Provider { models } => {
            let models = (models.iter())
                .map(|(alias, model)| {
                    let mut written = Map::new();
                    written.insert(
                        "model".to_owned(),
                        serde_json::to_value(&model.served).ok()?,
                    );
                    written.insert("max_context".to_owned(), model.context.get().into());
                    written.insert("supports_images".to_owned(), model.images.into());
                    Some((alias.as_str().to_owned(), Value::Object(written)))
                })
                .collect::<Option<Map<_, _>>>()?;
            put("models", Value::Object(models));
        }
        Shared::Mode {
            capabilities,
            hint,
            description,
        } => {
            put("capabilities", serde_json::to_value(capabilities).ok()?);
            put("hint", serde_json::to_value(hint).ok()?);
            put("description", serde_json::to_value(description).ok()?);
        }
        Shared::Delegation(delegation) => return serde_json::to_value(delegation).ok(),
        Shared::Mcp(mcp) => {
            put("capabilities", serde_json::to_value(&mcp.requires).ok()?);
            put("default", (mcp.default == McpDefault::On).into());
        }
        Shared::Target(target) => return Some(target.settings().clone()),
        Shared::Product(product) => return Some(product.settings().clone()),
        Shared::Named => {}
    }
    Some(Value::Object(value))
}

/// Where an entry written in `layer` is read from.
fn origin(layer: Layer) -> Origin {
    match layer {
        Layer::System => Origin::System,
        Layer::User => Origin::User,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use skyhook_display::config::effective::Written;

    use super::*;

    pub(super) fn refusal(message: &str, stale: bool) -> Refusal {
        Refusal {
            message: message.to_owned(),
            diagnostics: Vec::new(),
            stale,
        }
    }

    pub(super) fn written(
        layer: Origin,
        row: Row,
        value: Value,
        revision: &str,
        replaces: bool,
    ) -> EffectiveEntry {
        EffectiveEntry {
            row,
            layer,
            replaces,
            shown: Shown::Written(Written {
                value,
                revision: Revision::new(revision.to_owned()),
                sources: true,
                fault: None,
                granted: None,
            }),
            left_out: Vec::new(),
            starts: None,
            replaced: None,
        }
    }

    fn server(name: &str) -> Row {
        Kind::of(Section::Mcp).row(name.parse().unwrap())
    }

    fn switches() -> Row {
        Row::Value {
            machine: None,
            key: "mcp_defaults".parse().unwrap(),
        }
    }

    /// Every entry's key is its own words: two new entries, and the same row in two layers,
    /// are keyed apart.
    #[test]
    fn each_entry_is_keyed_apart() {
        let ids = [
            Key::New(1, Layer::User),
            Key::New(2, Layer::User),
            Key::Saved(Owner::You, server("db")),
            Key::Saved(Owner::Shared, server("db")),
            Key::Saved(Owner::Account("carol".parse().unwrap()), server("db")),
        ]
        .map(|key| key.id());
        let distinct: std::collections::BTreeSet<_> = ids.iter().collect();
        assert_eq!(distinct.len(), ids.len(), "{ids:?}");
    }

    /// A setting naming another entry is offered the models of the providers listed, each
    /// named `provider/model`, of a provider the account's own takes the place of, the
    /// account's models alone. System defaults see the original provider instead.
    #[test]
    fn the_models_listed_are_offered() {
        let provider = |name: &str| Kind::of(Section::Providers).row(name.parse().unwrap());
        let models = |names: &[&str]| {
            let named = names.iter().map(|name| ((*name).to_owned(), json!({})));
            json!({ "models": Value::Object(named.collect()) })
        };
        let held = vec![
            written(Origin::System, provider("p"), models(&["x"]), "1", false),
            written(Origin::System, provider("q"), models(&["y"]), "2", false),
            written(Origin::User, provider("q"), models(&["z"]), "4", true),
            written(Origin::User, provider("r"), models(&["local"]), "5", false),
        ];
        let offered = offered(&held, None);
        assert_eq!(offered.models, ["p/x", "q/z", "r/local"]);
        assert_eq!(super::models(&held, Layer::System), ["p/x", "q/y"]);
    }

    /// All shows each entry served by whose it is, a built-in one the system's, both a
    /// shared row and the account's own that replaces it, and another account's; Mine the
    /// account's own alone. Only the account's own is said to replace another, and what
    /// its sessions run with holds nothing of another account's. An account writes its own,
    /// an admin the system's too, and nobody another account's, of which a list adds
    /// nothing.
    #[test]
    fn mine_and_all_show_entries_by_whose_they_are() {
        let carol = || Origin::Account("carol".parse().unwrap());
        let held = vec![
            written(Origin::BuiltIn, server("general"), json!({}), "0", false),
            written(Origin::System, server("a"), json!({}), "1", true),
            written(Origin::System, server("b"), json!({}), "2", false),
            written(Origin::User, server("a"), json!({}), "3", true),
            written(carol(), server("c"), json!({}), "4", false),
        ];
        let listed = |tab| {
            let shows = Shows { only: None, tab };
            let items = items(&Kind::of(Section::Mcp), &shows, &held).into_iter();
            let listed = items.map(|item| (item.name, item.key.owner().words(), item.replaces));
            listed.collect::<Vec<_>>()
        };
        let row = |name: &str, owner: &str, replaces| (name.to_owned(), owner.to_owned(), replaces);
        assert_eq!(
            listed(Tab::All),
            [
                row("general", "Shared", false),
                row("a", "Shared", false),
                row("b", "Shared", false),
                row("a", "You", true),
                row("c", "carol", false),
            ]
        );
        assert_eq!(listed(Tab::Mine), [row("a", "You", true)]);
        let ran = run_with(&Kind::of(Section::Mcp), Layer::User, &held).into_iter();
        assert!(
            ran.map(|item| item.key.owner())
                .all(|owner| owner != Owner::of(&carol()))
        );
        let writes = |admin| Owner::of(&Origin::System).writes(admin);
        assert_eq!((writes(false), writes(true)), (false, true));
        assert!(!Owner::of(&carol()).writes(true));
        let adds = |only, admin| {
            Shows {
                only,
                tab: Tab::Mine,
            }
            .adds(admin)
        };
        assert_eq!(adds(None, true), [Layer::User, Layer::System]);
        assert_eq!(adds(None, false), [Layer::User]);
        assert_eq!(
            adds(Some(Owner::Account("carol".parse().unwrap())), true),
            []
        );
    }

    #[test]
    fn a_products_delegation_is_listed_only_for_owners_with_children() {
        let section: Name = "assignments".parse().unwrap();
        let child = |layer, name: &str| {
            let row = Row::Entry {
                machine: None,
                section: section.clone(),
                name: name.parse().unwrap(),
            };
            written(layer, row, json!({}), "1", false)
        };
        let mut held = Configuration::default();
        held.entries.push(written(
            Origin::User,
            server("other"),
            json!({}),
            "1",
            false,
        ));
        let listed = |tab, held: &Configuration| {
            let shown = Shows { only: None, tab }.delegation(held, &section);
            (Vec::from_iter(shown.rows.into_keys()), shown.adds)
        };
        let all = |held: &Configuration| listed(Tab::All, held);
        assert_eq!(all(&held), (vec![], vec![Layer::User]));
        held.admin = true;
        assert_eq!(all(&held), (vec![], vec![Layer::User, Layer::System]));
        assert_eq!(listed(Tab::Mine, &held), (vec![], vec![Layer::User]));

        let shared = child(Origin::System, "one");
        held.entries.push(shared.clone());
        assert_eq!(all(&held), (vec![Owner::Shared], vec![Layer::User]));
        let other = Owner::Account("carol".parse().unwrap());
        held.entries = vec![
            EffectiveEntry {
                replaces: true,
                replaced: Some(Box::new(shared)),
                ..child(Origin::User, "one")
            },
            child(Origin::User, "two"),
            child(Origin::Account("carol".parse().unwrap()), "one"),
        ];
        assert_eq!(all(&held), (vec![Owner::Shared, Owner::You, other], vec![]));
        assert_eq!(listed(Tab::Mine, &held), (vec![Owner::You], vec![]));
    }

    /// Switching an entry writes the account's switches whole, the others kept, over the
    /// revision read, or over none where the account has none.
    #[test]
    fn a_switch_writes_the_accounts_switches_whole() {
        let kind = Kind {
            switched_by: "mcp_defaults".parse().ok(),
            ..Kind::of(Section::Mcp)
        };
        let mut held = vec![written(Origin::System, server("a"), json!({}), "1", false)];
        let first = kind.switch("a", true, &held).map(|change| change.expected);
        assert_eq!(first, Some(Some(Expected::Absent)));
        let own = json!({"a": true, "c": false});
        held.push(written(Origin::User, switches(), own, "3", false));
        assert_eq!(
            kind.switch("b", false, &held),
            Some(Changing {
                row: switches(),
                change: Change::Put(json!({"a": true, "c": false, "b": false})),
                expected: Some(Expected::Revision(Revision::new("3".to_owned()))),
            })
        );
    }
}
