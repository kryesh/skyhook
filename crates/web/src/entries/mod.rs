//! The entries of one kind of configuration as a settings screen holds them: what the
//! configuration subscription reads of each, by whose it is, as a list shows it, and the changes
//! made of them. An entry is its row from what is read to every change made of it; the
//! drafts a person edits of entries are in [`drafts`], and of values in [`values`].

mod drafts;
mod values;

pub use drafts::{Diagnostic, Draft, Drafts, Refused, Saving};
pub use values::{SentValues, ValuesDraft, top};

use serde::Serialize;
use serde_json::{Map, Value};
use skyhook_base::decode::{Layer, Record};
use skyhook_config::target::MachineName;
use skyhook_display::MachineOwner;
use skyhook_display::accounts::AccountName;
use skyhook_display::config::Revision;
use skyhook_display::config::effective::{EffectiveEntry, Origin, Routes, Shared, Shown};
use skyhook_display::config::row::{Name, Row};
use skyhook_display::config::skill::SkillDirectory;
use skyhook_display::mcp::McpDefault;
use skyhook_display::provider::model::{ModelName, ModelRef, ProviderName};

use crate::settings::{self, Edit, Offered};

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
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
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
}

/// Which entries a screen edits: those of one section, of the document's top level or of
/// one machine's rows; of those, where `origin` is given, the ones whose connection starts
/// from that machine; and, where `switched_by` names one, the value beside them by which
/// the account switches each on or off for its new sessions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Kind {
    pub section: Name,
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
    pub fn of(section: &str) -> Self {
        Self {
            section: section.parse().expect("a section's name is a row's name"),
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
        if *section != self.section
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
            section: self.section.clone(),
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
    fn submit(&mut self, before: Expected) {
        self.submitted = Some((self.typed, before));
    }

    fn saved(&mut self, written: Expected) {
        let (typed, before) = self.submitted.take().expect("a submitted edit");
        if typed == self.typed {
            self.typed = 0;
        }
        self.expected = written;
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
    Account(String),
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

/// The kind's entries of `held` the account's sessions run with: none of another account's.
pub fn run_with<'a>(kind: &Kind, held: &'a [EffectiveEntry]) -> Vec<Item<'a>> {
    let all = Shows {
        only: None,
        tab: Tab::All,
    };
    let items = items(kind, &all, held).into_iter();
    items
        .filter(|item| !matches!(item.key, Key::Saved(Owner::Account(_), _)))
        .collect()
}

/// What a setting that names another entry is offered of what the account's sessions run
/// with of `held`: the models of the providers, each as a model is named, of a row the
/// account's own takes the place of, the account's; and of the targets, what `routes` say a
/// target may name.
pub fn offered(held: &[EffectiveEntry], routes: Option<&Routes>) -> Offered {
    let items = run_with(&Kind::of("providers"), held);
    let replaced = Vec::from_iter(
        items
            .iter()
            .filter(|item| item.replaces)
            .map(|item| item.entry.row.clone()),
    );
    let listed = items
        .into_iter()
        .filter(|item| item.replaces || !replaced.contains(&item.entry.row));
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
    Offered {
        models,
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
        Kind::of("mcp").row(name.parse().unwrap())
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
    /// account's models alone.
    #[test]
    fn the_models_listed_are_offered() {
        let provider = |name: &str| Kind::of("providers").row(name.parse().unwrap());
        let models = |names: &[&str]| {
            let named = names.iter().map(|name| ((*name).to_owned(), json!({})));
            json!({ "models": Value::Object(named.collect()) })
        };
        let held = vec![
            written(Origin::System, provider("p"), models(&["x"]), "1", false),
            written(Origin::System, provider("q"), models(&["y"]), "2", false),
            written(Origin::User, provider("q"), models(&["z"]), "4", true),
        ];
        let offered = offered(&held, None);
        assert_eq!(offered.models, ["p/x", "q/z"]);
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
            let items = items(&Kind::of("mcp"), &shows, &held).into_iter();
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
        let ran = run_with(&Kind::of("mcp"), &held).into_iter();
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

    /// Switching an entry writes the account's switches whole, the others kept, over the
    /// revision read, or over none where the account has none.
    #[test]
    fn a_switch_writes_the_accounts_switches_whole() {
        let kind = Kind {
            switched_by: "mcp_defaults".parse().ok(),
            ..Kind::of("mcp")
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
