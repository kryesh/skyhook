//! The configuration a front end's account runs its sessions with, as the account reads
//! it: each entry and value of the layers laid over each other, the layer it comes from
//! and whether it takes the place of one beneath. The account's own rows are read as
//! written, each with its revision; what the system's layer defines is read so only by a
//! signed-in admin, and by any other reader as [`Shared`] says. Beside the entries it holds
//! the login of each provider entry read that signs in, and each layer's instruction text
//! and skills. A subscription to it is answered with all of that, then pushed each part that
//! changes.
use std::num::NonZeroU64;

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use skyhook_base::decode::{Decode, Layer, Reach, Shape};
use skyhook_base::newtype::Prose;

use super::Revision;
use super::delegation::{Delegation, DelegationName, LeftOut};
use super::row::{Fault, Row};
use super::skill::{SkillDirectory, SkillFile};
use crate::accounts::AccountName;
use crate::mcp::McpDefault;
use crate::provider::login::LoginReason;
use crate::provider::model::{ModelName, ModelRef, ProviderName};
use crate::provider::protocol::WireModel;
use crate::tool::policy::ModeCapabilities;
use crate::{Attempt, CatalogMcp};

/// Whose an entry a reader is given is, in the order it is given them: of what the
/// reader's sessions run with, the built-in, the system's or the reader's own; and, to a
/// signed-in admin, each other account's own, which its sessions run with and the admin
/// reads alone.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Origin {
    /// What every configuration holds unless a layer declares it, as the mode `general`.
    BuiltIn,
    System,
    User,
    Account(AccountName),
}

/// One entry or value of a document as the account's sessions run with it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EffectiveEntry {
    pub row: Row,
    pub layer: Origin,
    /// Whether it takes the place of the entry of its row beneath its layer: the system's,
    /// or the built-in one.
    pub replaces: bool,
    pub shown: Shown,
    /// What the composed configuration leaves out of what the entry offers, as it says so:
    /// of a delegation, the delegation or each child whose model is not configured; of
    /// `default_delegation`, that it names none offered.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub left_out: Vec<LeftOut>,
    /// Of an MCP server, whether the reader's new sessions start the server of its name
    /// unless their opening says otherwise, as their launch decides it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub starts: Option<McpDefault>,
    /// Of a signed-in admin's own entry, the system's it takes the place of, as the admin
    /// reads one of the system's that nothing replaces.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replaced: Option<Box<EffectiveEntry>>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Shown {
    /// The built-in entry's value.
    BuiltIn(serde_json::Value),
    /// As it is written: the reader's own rows, and the system's to a signed-in admin.
    Written(Written),
    /// The system's, as any other reader reads it.
    Shared(Shared),
}

/// A row as its layer writes it, every secret written as its value read as
/// [set](skyhook_base::decode::kept_secret) and nothing more, and the revision it was read
/// at, which a save of it names.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Written {
    pub value: serde_json::Value,
    pub revision: Revision,
    /// Whether a secret it writes may name where it is read from: an environment
    /// variable, a file or a command. Any of the system's may; an account's only while it
    /// is bound to a machine the account owns, which reads it.
    pub sources: bool,
    /// Why sessions cannot use it now, where they cannot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fault: Option<Fault>,
    /// Of a central MCP server of the system's, as a signed-in admin reads it, whom it is
    /// granted to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub granted: Option<Access>,
}

/// Whom a central MCP server of the system's is granted to: whether every account, and the
/// accounts granted it by name.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Access {
    pub every: bool,
    pub accounts: Vec<AccountName>,
}

/// What an account reads of an entry of the system's layer: of each kind, what its
/// sessions run with and nothing else; of a product's entry, what the product declares its
/// sessions run with; of any other entry or value, its name alone. It holds no provider's
/// address, header or dialect, and no credential nor where one is read from.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Shared {
    /// Each of its models by its alias, in declaration order.
    Provider {
        models: IndexMap<ModelName, SharedModel>,
    },
    Mode {
        capabilities: ModeCapabilities,
        hint: Option<Prose>,
        description: Option<Prose>,
    },
    Delegation(Delegation),
    Mcp(CatalogMcp),
    Target(SharedTarget),
    Product(ProductShared),
    Named,
}

/// What a product declares an account reads of a system entry of its settings: a view of
/// the entry of the product's own type, which holds what the product's sessions run with
/// of it and nothing else, as that type writes it, with the type's description, by which
/// a reader draws it and by which every secret the view writes is read as set.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProductShared {
    shape: Box<Shape>,
    value: serde_json::Value,
}

impl ProductShared {
    /// `view`, of a type the product declares for an entry, with the type's description,
    /// each secret it writes as set.
    pub fn of<V: Serialize + Decode>(view: &V) -> Self {
        let shape = V::describe(Reach::Document);
        let mut value = serde_json::to_value(view).expect("a product's view serializes");
        shape.conceal(&mut value);
        Self {
            shape: Box::new(shape),
            value,
        }
    }

    pub fn shape(&self) -> &Shape {
        &self.shape
    }

    pub fn settings(&self) -> &serde_json::Value {
        &self.value
    }
}

/// A target as the `targets` tool shows it to a model: its kind and operating system,
/// host, user, port, workspace, via and origin, the kind of its authentication, whether it
/// forwards an agent, the kind of its TLS trust, and its KDC; no credential, key path,
/// SSH option, CA path or fingerprint.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SharedTarget(serde_json::Value);

impl SharedTarget {
    /// The view the `targets` tool makes of a target.
    pub fn shown(view: serde_json::Value) -> Self {
        Self(view)
    }

    pub fn settings(&self) -> &serde_json::Value {
        &self.0
    }
}

/// A model of a system provider: the model its provider is asked for, its context size,
/// and whether it takes images.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SharedModel {
    pub served: WireModel,
    pub context: NonZeroU64,
    pub images: bool,
}

/// A layer's instruction text.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Instruction {
    pub layer: Layer,
    /// Of another account's own, as a signed-in admin reads it, whose it is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<AccountName>,
    pub body: String,
}

impl Instruction {
    /// Where it stands among the layers' texts: the system's, the reader's own, then each
    /// other account's by its name.
    pub fn place(&self) -> (Layer, Option<&AccountName>) {
        (self.layer, self.account.as_ref())
    }
}

/// The login of a provider entry that signs in, of the layer that defines it, as a reader
/// of the configuration reads it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EntryLogin {
    pub layer: Layer,
    pub provider: ProviderName,
    pub login: LoginShown,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LoginShown {
    /// The reader's own entry's, and the system's to a signed-in admin's connection:
    /// whether a login is kept, and the sign-in under way or the last one's failure, which
    /// only the account that began it is shown what it asks for.
    Kept {
        signed: Signed,
        attempt: Option<Attempt>,
    },
    /// The system's, to any other reader: whether its sessions can use it now.
    Shared { usable: bool },
}

/// Whether a provider entry keeps a login its sessions use.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Signed {
    In,
    Out(LoginReason),
}

impl EntryLogin {
    /// Where it stands among the logins: the system's first, then each layer's by name.
    pub fn place(&self) -> (Layer, &ProviderName) {
        (self.layer, &self.provider)
    }
}

/// What a subscription to the configuration of one document is answered first: every
/// entry, in [its place](EffectiveEntry::place); of the shared configuration, the login of
/// each provider entry read that signs in, each layer's instruction text and each layer's
/// skill directories, each in its place, the system's first, and what the targets of each
/// layer the reader writes may name; and of the settings of a product that makes a
/// delegation of its own, the delegation it makes for the reader's sessions. It says whether
/// it is read as a signed-in admin reads it, the system's layer as written, which a change
/// of the account's role reads afresh.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Configuration {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub admin: bool,
    pub entries: Vec<EffectiveEntry>,
    pub logins: Vec<EntryLogin>,
    pub instructions: Vec<Instruction>,
    pub skills: Vec<SkillDirectory>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub routes: Vec<Routes>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delegation: Option<Delegated>,
}

/// What a target written in `layer` may name of the others, as a session of the layer's
/// writer holds them, a target of a machine's name in the machine's place: each target and
/// machine, as the one its connection starts from; and those of them it may jump through.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Routes {
    pub layer: Layer,
    pub origins: Vec<String>,
    pub jumps: Vec<String>,
}

/// The delegation a product makes for a reader's sessions of the configuration and the
/// settings they launch with: its name, the model it starts on, none where it makes none,
/// and each model of its table the configuration does not configure.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Delegated {
    pub name: DelegationName,
    pub model: Option<ModelRef>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub left_out: Vec<LeftOut>,
}

/// One change of what a subscription to a document's configuration holds.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum ConfigurationDelta {
    /// The entry of its slot is this now.
    Entry(EffectiveEntry),
    /// No entry of this slot is.
    Removed {
        /// The other account whose entry it is, none of what the reader's sessions run
        /// with.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        account: Option<AccountName>,
        row: Row,
    },
    /// The layer's instruction text, of the other account it names where it names one, is
    /// this now, or there is none.
    Instructions {
        layer: Layer,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        account: Option<AccountName>,
        body: Option<String>,
    },
    /// The login of `layer`'s entry `provider` reads as this now, or none is read.
    Login {
        layer: Layer,
        provider: ProviderName,
        login: Option<LoginShown>,
    },
    /// The skill directory of its layer and name is this now.
    Skill(SkillDirectory),
    /// No skill directory of `layer`, of the other account it names where it names one,
    /// has this name.
    SkillRemoved {
        layer: Layer,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        account: Option<AccountName>,
        name: String,
    },
    /// The file of its path of `layer`'s skill directory `skill`, of the other account it
    /// names where it names one, is this now.
    SkillFile {
        layer: Layer,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        account: Option<AccountName>,
        skill: String,
        file: SkillFile,
    },
    /// That directory holds no file at `path`.
    SkillFileRemoved {
        layer: Layer,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        account: Option<AccountName>,
        skill: String,
        path: String,
    },
    /// The product makes this delegation for the reader's sessions now, or none.
    Delegation(Option<Delegated>),
    /// What the targets of each layer the reader writes may name is this now.
    Routes(Vec<Routes>),
}

/// What a subscription to a document's configuration is pushed after its first answer, in
/// order.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum ConfigurationPush {
    /// What changed, in the order it did, as one change made it.
    Changed(Vec<ConfigurationDelta>),
    /// It fell behind what changed, or what its reader may read changed as a whole: what it
    /// holds is this, as it is now.
    Lagged(Configuration),
}

impl EffectiveEntry {
    /// Where it stands among a document's entries: built-in ones first, then the system's,
    /// then the account's, each layer's in the order of their rows.
    pub fn place(&self) -> (&Origin, &Row) {
        (&self.layer, &self.row)
    }

    /// Which entry of a reader's it is: the one of its row its sessions run with, or the
    /// row of another account's whose it is.
    pub fn slot(&self) -> (Option<&AccountName>, &Row) {
        let account = match &self.layer {
            Origin::Account(account) => Some(account),
            _ => None,
        };
        (account, &self.row)
    }
}

/// Hold `entry` among `entries`, which stand in their places, in its own.
fn placed(entries: &mut Vec<EffectiveEntry>, entry: EffectiveEntry) {
    let at = entries.partition_point(|held| held.place() < entry.place());
    entries.insert(at, entry);
}

impl Configuration {
    /// Hold what `push` says: each entry in its place, in that of any held of its row.
    pub fn apply(&mut self, push: ConfigurationPush) {
        let deltas = match push {
            ConfigurationPush::Changed(deltas) => deltas,
            ConfigurationPush::Lagged(held) => return *self = held,
        };
        for delta in deltas {
            match delta {
                ConfigurationDelta::Entry(entry) => {
                    self.entries.retain(|held| held.slot() != entry.slot());
                    placed(&mut self.entries, entry);
                }
                ConfigurationDelta::Removed { account, row } => {
                    let slot = (account.as_ref(), &row);
                    self.entries.retain(|held| held.slot() != slot);
                }
                ConfigurationDelta::Instructions {
                    layer,
                    account,
                    body,
                } => {
                    let place = (layer, account.as_ref());
                    let at = (self.instructions.iter()).position(|held| held.place() == place);
                    match (at, body) {
                        (Some(at), Some(body)) => self.instructions[at].body = body,
                        (Some(at), None) => drop(self.instructions.remove(at)),
                        (None, Some(body)) => {
                            let after = (self.instructions.iter())
                                .take_while(|held| held.place() < place)
                                .count();
                            let instruction = Instruction {
                                layer,
                                account,
                                body,
                            };
                            self.instructions.insert(after, instruction);
                        }
                        (None, None) => {}
                    }
                }
                ConfigurationDelta::Login {
                    layer,
                    provider,
                    login,
                } => {
                    self.logins
                        .retain(|held| held.place() != (layer, &provider));
                    if let Some(login) = login {
                        let login = EntryLogin {
                            layer,
                            provider,
                            login,
                        };
                        let at = (self.logins).partition_point(|held| held.place() < login.place());
                        self.logins.insert(at, login);
                    }
                }
                ConfigurationDelta::Skill(skill) => {
                    self.skills.retain(|held| held.place() != skill.place());
                    let at = (self.skills).partition_point(|held| held.place() < skill.place());
                    self.skills.insert(at, skill);
                }
                ConfigurationDelta::SkillRemoved {
                    layer,
                    account,
                    name,
                } => {
                    let place = (layer, account.as_ref(), name.as_str());
                    self.skills.retain(|held| held.place() != place);
                }
                ConfigurationDelta::SkillFile {
                    layer,
                    account,
                    skill,
                    file,
                } => {
                    if let Some(held) = self.skill_mut((layer, account.as_ref(), &skill)) {
                        held.hold(file);
                    }
                }
                ConfigurationDelta::SkillFileRemoved {
                    layer,
                    account,
                    skill,
                    path,
                } => {
                    if let Some(held) = self.skill_mut((layer, account.as_ref(), &skill)) {
                        held.files.retain(|file| file.path != path);
                    }
                }
                ConfigurationDelta::Delegation(delegation) => self.delegation = delegation,
                ConfigurationDelta::Routes(routes) => self.routes = routes,
            }
        }
    }

    /// Every entry held, and each system entry one of them [takes the place
    /// of](EffectiveEntry::replaced), in their places.
    pub fn shown(&self) -> Vec<EffectiveEntry> {
        let mut shown = self.entries.clone();
        let replaced = self
            .entries
            .iter()
            .filter_map(|entry| entry.replaced.as_deref());
        for entry in replaced {
            placed(&mut shown, entry.clone());
        }
        shown
    }

    fn skill_mut(
        &mut self,
        place: (Layer, Option<&AccountName>, &str),
    ) -> Option<&mut SkillDirectory> {
        (self.skills.iter_mut()).find(|held| held.place() == place)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use skyhook_worker::secret::Credential;

    use super::*;

    /// A product's view crosses with its description, each secret it writes read as set and
    /// a source of one as written.
    #[test]
    fn a_products_view_reads_each_secret_as_set() {
        #[derive(Serialize, Decode)]
        struct View {
            #[decode(label = "Token")]
            token: Credential,
            #[decode(label = "From")]
            from: Credential,
        }
        let view = View {
            token: Credential::Literal("hunter2".into()),
            from: Credential::Env("TOKEN".into()),
        };
        let shared = ProductShared::of(&view);
        let kept = skyhook_base::decode::kept_secret();
        assert_eq!(
            shared.settings(),
            &json!({"token": kept, "from": {"env": "TOKEN"}})
        );
        assert_eq!(shared.shape(), &View::describe(Reach::Document));
    }
}
