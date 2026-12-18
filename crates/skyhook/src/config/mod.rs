//! The configuration a host parses or builds, its admission, and the providers an admitted
//! configuration builds.

use crate::config::mode::Instructions;
use std::collections::BTreeMap;
use std::sync::Arc;

use crate::{
    mcp::config::McpServerConfig,
    provider::dialect::{AdmittedProvider, Login, LoginError, RawProviderConfig},
    target::{Routes, TargetsConfig},
};
use serde::Serialize;
use skyhook_base::decode::{Context, Decode, Diagnostics, Expected, Node};
use skyhook_display::config::delegation::{Delegation, DelegationName, LeftOut};
use skyhook_display::config::mode::ModeName;
use skyhook_display::{
    config::mode::Mode,
    interaction::ApprovalMode,
    provider::model::{ModelProfile, ModelRef, ProviderName},
    tool::policy::{
        Capability, HostCapability, HostCapabilityDeclaration, ModeCapabilities, undeclared,
    },
};
use thiserror::Error;

mod builder;
mod check;
pub mod layer;
pub mod mode;
mod runtime;
mod shared;
pub mod workspace;

pub use builder::ConfigBuilder;
pub use check::{Refused, process, undeclared_capabilities};
pub use runtime::{ConfiguredChoice, ConfiguredModel, RuntimeConfig, SelectionError};

#[derive(Clone, Debug, Serialize, Decode)]
#[serde(default)]
pub struct Config {
    /// The mode a new session starts in: `general` or a declared mode.
    #[decode(label = "Mode")]
    pub default_mode: ModeName,
    /// The approval mode a session starts in each time it is loaded.
    #[decode(label = "Approvals")]
    pub default_approvals: ApprovalMode,
    /// Named permission presets in declaration order, after the built-in `general`
    /// unless that name is declared.
    #[decode(with = "declared_modes", label = "Modes", key_label = "Name")]
    pub modes: indexmap::IndexMap<ModeName, Mode<Instructions>>,
    /// Providers in declaration order, each with the models served through it.
    #[decode(label = "Model providers", key_label = "Name")]
    pub providers: indexmap::IndexMap<ProviderName, RawProviderConfig>,
    /// The model a new session starts with, as `provider/model`; without it, the first
    /// model of the first provider.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[decode(label = "Model")]
    pub default_model: Option<ModelRef>,
    /// Named delegations in declaration order: each the model a session that selects it
    /// runs on, and the models its agents may choose for their children.
    #[decode(label = "Delegations", key_label = "Name")]
    pub delegations: indexmap::IndexMap<DelegationName, Delegation>,
    /// The delegation a new session starts in, over `default_model`, where it is offered.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[decode(label = "Delegation")]
    pub default_delegation: Option<DelegationName>,
    #[decode(label = "Targets", key_label = "Name")]
    pub targets: TargetsConfig,
    /// Named, trusted MCP server connections. Empty by default.
    #[decode(label = "MCP servers", key_label = "Name")]
    pub mcp: BTreeMap<String, McpServerConfig>,
    #[decode(label = "Agents may delegate")]
    pub max_child_depth: usize,
}

pub(crate) const DEFAULT_MAX_CHILD_DEPTH: usize = 4;

/// What an empty document configures: the built-in `general` mode, and no model to run.
impl Default for Config {
    fn default() -> Self {
        Self {
            default_mode: default_mode(),
            default_approvals: ApprovalMode::Ask,
            modes: default_modes(),
            providers: indexmap::IndexMap::new(),
            default_model: None,
            delegations: indexmap::IndexMap::new(),
            default_delegation: None,
            targets: TargetsConfig::default(),
            mcp: BTreeMap::new(),
            max_child_depth: DEFAULT_MAX_CHILD_DEPTH,
        }
    }
}

/// The fields `value` serializes as.
pub(crate) fn object(value: &impl Serialize) -> serde_json::Map<String, serde_json::Value> {
    match serde_json::to_value(value).expect("configuration serializes") {
        serde_json::Value::Object(fields) => fields,
        _ => unreachable!("configuration fields serialize as a mapping"),
    }
}

pub(crate) fn default_mode() -> ModeName {
    "general"
        .parse()
        .expect("the built-in mode name is nonblank")
}

/// Declared modes follow the built-in `general`, unless they declare it.
fn declared_modes(
    node: &Node,
    cx: &mut Context,
) -> Option<indexmap::IndexMap<ModeName, Mode<Instructions>>> {
    let mut modes = default_modes();
    modes.extend(indexmap::IndexMap::decode(node, cx)?);
    Some(modes)
}

pub(crate) fn default_modes() -> indexmap::IndexMap<ModeName, Mode<Instructions>> {
    let general = Mode {
        capabilities: ModeCapabilities::general(),
        instructions: None,
        hint: None,
        description: None,
    };
    [(default_mode(), general)].into()
}

impl Config {
    /// Build a configuration in code, from [`Config::default`].
    pub fn builder() -> ConfigBuilder {
        ConfigBuilder::default()
    }

    /// Remove `blocked` from every mode, which leaves each as though it were defined
    /// without them.
    pub fn block(&mut self, blocked: &ModeCapabilities) {
        for mode in self.modes.values_mut() {
            mode.capabilities = mode.capabilities.without(blocked.set());
        }
    }

    /// Serialize effective configuration, including defaults and caller overrides.
    pub fn to_yaml(&self) -> Result<String, ConfigError> {
        skyhook_config::yaml::to_string(self).map_err(ConfigError::Serialize)
    }

    /// Parse a single YAML document, refusing every bad value where it is written. The
    /// mode and model new sessions start with are checked by [`Config::into_runtime`].
    pub fn from_yaml(text: &str) -> Result<Self, ConfigError> {
        let node = skyhook_config::yaml::read(text, None).map_err(ConfigError::Syntax)?;
        let check = |config: &Self| config.refusals(None, Routes::Complete);
        process(&node, check).map_err(ConfigError::Invalid)
    }

    /// Check what sealing refuses, without external resources: every provider entry, and
    /// what the configuration's parts say of each other, its targets' routes among them,
    /// as a document of it is refused.
    pub fn validate(&self) -> Result<(), ConfigError> {
        self.admit()?;
        let sealable = self.sealable(Routes::Complete);
        sealable.map(drop).map_err(ConfigError::Refused)
    }

    /// Admit every provider entry; sealing keeps the admitted entries.
    fn admit(
        &self,
    ) -> Result<indexmap::IndexMap<ProviderName, Arc<AdmittedProvider>>, ConfigError> {
        self.providers
            .iter()
            .map(|(name, entry)| {
                let provider = entry.admit().map_err(|error| {
                    let (within, message) = error.refusals().swap_remove(0);
                    let mut path = vec![
                        skyhook_base::decode::Segment::Key("providers".into()),
                        skyhook_base::decode::Segment::Key(name.to_string()),
                    ];
                    path.extend(within);
                    ConfigError::Refused(Refused::new(path, message))
                })?;
                Ok((name.clone(), Arc::new(provider)))
            })
            .collect()
    }

    /// The Skyhook-managed login of the provider `name`.
    /// `program` is the host command whose `auth login` signs the entry in.
    pub fn login(
        &self,
        name: &ProviderName,
        program: &skyhook_display::identity::HostName,
    ) -> Result<Login, LoginError> {
        let entry = (self.providers.get(name)).ok_or_else(|| LoginError::Unknown(name.clone()))?;
        entry
            .admit()?
            .login(name, program)?
            .ok_or_else(|| LoginError::Unmanaged {
                provider: name.clone(),
                dialect: entry.settings.dialect(),
            })
    }

    /// Every configured model with its profile, in configuration order.
    pub fn models(&self) -> impl Iterator<Item = (ModelRef, &ModelProfile)> {
        self.providers.iter().flat_map(|(provider, entry)| {
            entry
                .settings
                .model_profiles()
                .map(move |(model, profile)| {
                    (ModelRef::new(provider.clone(), model.clone()), profile)
                })
        })
    }

    /// The model new sessions start on where no delegation starts them: `default_model`,
    /// else the first configured model.
    pub fn starting_model(&self) -> Option<ModelRef> {
        let first = || self.models().next().map(|(model, _)| model);
        self.default_model.clone().or_else(first)
    }

    /// The model `name` selects, and where its provider and it are declared.
    pub(crate) fn selected(
        &self,
        name: &ModelRef,
    ) -> Result<((usize, usize), &ModelProfile), SelectionError> {
        let provider = self.providers.get_full(&name.provider);
        let (index, _, provider) = provider.ok_or(SelectionError::UnknownProvider)?;
        let model = provider.settings.model_profile(&name.model);
        let (model, profile) = model.ok_or(SelectionError::UnknownModel)?;
        Ok(((index, model), profile))
    }

    /// The delegations the configuration offers: each declared one whose model is
    /// configured, offering those of its children that are, and what that leaves out,
    /// the default delegation among it where it names none offered.
    pub fn offered_delegations(&self) -> Offered {
        let configured = |model: &ModelRef| self.selected(model).is_ok();
        Offered::of(
            &self.delegations,
            self.default_delegation.as_ref(),
            configured,
        )
    }

    /// Leave out what a product declaring `declared` cannot use, as though it were not
    /// configured: each mode and MCP server naming a host capability it does not declare,
    /// the built-in mode of a left-out mode's name standing in its place. A default mode
    /// left out with nothing in its place falls back to the built-in default.
    pub(crate) fn offer(&mut self, declared: &[HostCapabilityDeclaration]) {
        fn usable<'a>(
            capabilities: impl IntoIterator<Item = &'a Capability>,
            declared: &[HostCapabilityDeclaration],
        ) -> bool {
            let known = |name: &HostCapability| declared.iter().any(|held| held.name == *name);
            undeclared(capabilities, known).next().is_none()
        }
        let builtin = default_modes();
        let mut default_left = false;
        self.modes.retain(|name, mode| {
            if usable(mode.capabilities.iter(), declared) {
                return true;
            }
            let standing = builtin.get(name).cloned();
            default_left |= standing.is_none() && *name == self.default_mode;
            standing.map(|builtin| *mode = builtin).is_some()
        });
        if default_left {
            self.default_mode = default_mode();
        }
        self.mcp
            .retain(|_, server| usable(server.capabilities(), declared));
    }

    /// The profile of a configured model; an unknown provider or model is
    /// [`ConfigError::Model`].
    pub fn model_profile(&self, name: &ModelRef) -> Result<&ModelProfile, ConfigError> {
        let selected = self.selected(name).map(|(_, profile)| profile);
        selected.map_err(|error| ConfigError::Model {
            name: name.clone(),
            error,
            configured: self.configured_models(),
        })
    }
}

impl Config {
    /// The providers a picker lists no model of: those whose credentials come from a login
    /// their host keeps none of now, or none it can read, where the host follows which are
    /// signed in, `program` being the host command that signs them in. Where it follows
    /// none, every provider is listed. A session may still start on one, and is told at
    /// its first request that it is signed out; what agents are offered is not narrowed.
    pub async fn signed_out(
        &self,
        program: &skyhook_display::identity::HostName,
    ) -> std::collections::BTreeSet<ProviderName> {
        let mut out = std::collections::BTreeSet::new();
        let followed = |entry: &RawProviderConfig| entry.signs_in() && entry.home.followed();
        for (name, _) in self.providers.iter().filter(|(_, entry)| followed(entry)) {
            let kept = match self.login(name, program) {
                Ok(login) => login.status().await.ok(),
                Err(_) => None,
            };
            if !matches!(kept, Some(skyhook_display::Kept::LoggedIn { .. })) {
                out.insert(name.clone());
            }
        }
        out
    }
}

/// The delegations a configuration offers, in declaration order, and what it leaves out.
#[derive(Clone, Debug, Default)]
pub struct Offered {
    pub delegations: indexmap::IndexMap<DelegationName, Delegation>,
    pub left_out: Vec<LeftOut>,
}

impl Offered {
    /// What `delegations` offer where `configured` says which models are configured, the
    /// default among them `default`: each whose model is, offering those of its children
    /// that are, and what that leaves out, the default delegation among it where it names
    /// none offered.
    pub fn of<'a>(
        delegations: impl IntoIterator<Item = (&'a DelegationName, &'a Delegation)>,
        default: Option<&DelegationName>,
        configured: impl Fn(&ModelRef) -> bool,
    ) -> Self {
        let mut offered = Offered::default();
        for (name, delegation) in delegations {
            if !configured(&delegation.model) {
                let (name, model) = (name.clone(), delegation.model.clone());
                offered.left_out.push(LeftOut::Delegation { name, model });
                continue;
            }
            let children = delegation.children.iter().filter(|(model, _)| {
                let kept = configured(model);
                if !kept {
                    let (delegation, model) = (name.clone(), (*model).clone());
                    offered.left_out.push(LeftOut::Child { delegation, model });
                }
                kept
            });
            let children = children.map(|(model, hint)| (model.clone(), hint.clone()));
            let model = delegation.model.clone();
            let children = children.collect();
            (offered.delegations).insert(name.clone(), Delegation { model, children });
        }
        if let Some(name) = default
            && !offered.delegations.contains_key(name)
        {
            let name = name.clone();
            offered.left_out.push(LeftOut::Default { name });
        }
        offered
    }
}

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("could not serialize configuration: {0}")]
    Serialize(skyhook_config::yaml::YamlError),
    #[error("invalid configuration: invalid YAML: {0}")]
    Syntax(serde_saphyr::Error),
    /// Every value a document refuses, where it is written.
    #[error("invalid configuration:\n{0}")]
    Invalid(Diagnostics),
    /// A setting of a configuration built in code, by its path.
    #[error("invalid configuration: {0}")]
    Refused(Refused),
    #[error("No models configured. Add a named entry under a provider's models in your config.")]
    NoModels,
    #[error("invalid model `{name}`: {error}, {configured}")]
    Model {
        name: ModelRef,
        error: SelectionError,
        configured: Expected<ModelRef>,
    },
    #[error("invalid delegation `{name}`: {}", unoffered(offered))]
    Delegation {
        name: DelegationName,
        offered: Expected<DelegationName>,
    },
    #[error("invalid mode `{name}`: mode is not configured, {declared}")]
    Mode {
        name: ModeName,
        declared: Expected<ModeName>,
    },
    #[error("invalid MCP server `{name}`: server is not configured, {configured}")]
    Mcp {
        name: String,
        configured: Expected<String>,
    },
}

/// Why a name selects no delegation: none is offered, or it is not one of those offered.
fn unoffered(offered: &Expected<DelegationName>) -> String {
    match offered.0.is_empty() {
        true => "no delegation is offered".to_owned(),
        false => format!("delegation is not offered, {offered}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use skyhook_base::enums::NamedEnum;
    use skyhook_display::tool::policy::{Capability, CapabilitySet, HostCapabilityDeclaration};
    use std::assert_matches;

    fn parse(text: &str) -> Result<Config, ConfigError> {
        Config::from_yaml(text)
    }

    #[test]
    fn example_config_stays_valid() {
        let config = parse(include_str!("../../../../config.example.yaml")).unwrap();
        assert!(config.providers.contains_key("codex"));
        config.into_runtime().unwrap();
    }

    #[test]
    fn config_omits_absent_connection_options() {
        let config = parse(
            "targets:\n  remote:\n    host: host\n    transport: {ssh: {}}\nmcp:\n  local:\n    transport: stdio\n    start_command: [server]\n",
        )
        .unwrap();
        let value = skyhook_config::yaml::from_str(&config.to_yaml().unwrap()).unwrap();
        let target = &value["targets"]["remote"];
        assert!(target.get("via").is_none());
        let ssh = &target["transport"]["ssh"];
        assert!(ssh.get("user").is_none());
        assert!(ssh.get("port").is_none());
        let server = &value["mcp"]["local"];
        assert!(server.get("url").is_none());
        assert!(server.get("cwd").is_none());
        assert_eq!(server["start_command"], serde_json::json!(["server"]));
        Config::from_yaml(&config.to_yaml().unwrap()).unwrap();
    }

    /// Entry names YAML would read as something else, a comment, an alias, an anchor, a
    /// mapping or a sequence among them, survive a dump and a reload as the same entries.
    #[test]
    fn names_yaml_would_misread_survive_a_dump() {
        let names = [
            "work",
            "#work",
            "*work",
            "&work",
            "work: prod",
            "- work",
            "'work",
        ];
        let provider = "{dialect: compatible, codec: chat_completions, base_url: 'http://127.0.0.1:1', models: {'#m': {model: m, max_context: 1000, max_output: 100}}}";
        let providers = names.map(|name| format!("  {}: {provider}\n", serde_json::json!(name)));
        let config = parse(&format!("providers:\n{}", providers.concat())).unwrap();
        let dumped = config.to_yaml().unwrap();
        let reloaded = parse(&dumped).unwrap();
        let keys = Vec::from_iter(reloaded.providers.keys().map(ProviderName::to_string));
        assert_eq!(keys, names);
        assert_eq!(reloaded.to_yaml().unwrap(), dumped);
    }

    #[test]
    fn modes_are_exact_ordered_and_validate_names() {
        let mode = |text: &str| {
            parse(&format!(
                "modes:\n  m:\n    {}",
                text.replace('\n', "\n    ")
            ))
        };
        let names = |config: &Config| Vec::from_iter(config.modes.keys().map(ModeName::to_string));
        let general = parse("{}").unwrap();
        assert_eq!(names(&general), ["general"]);
        let expected = [
            Capability::Read,
            Capability::Write,
            Capability::Exec,
            Capability::Network,
            Capability::Targets,
            Capability::Agents,
            Capability::Mcp,
        ];
        assert!(general.modes["general"].capabilities.iter().eq(&expected));
        // Declared modes follow the built-in one, in declaration order.
        let declared = parse("modes:\n  z:\n    capabilities: []\n  a:\n    capabilities: [read, targets]\n    instructions: look").unwrap();
        assert_eq!(names(&declared), ["general", "z", "a"]);
        assert_eq!(declared.modes["general"], general.modes["general"]);
        // A declaration of that name replaces it.
        let replaced =
            parse("modes:\n  z:\n    capabilities: []\n  general:\n    capabilities: [targets]")
                .unwrap();
        assert_eq!(names(&replaced), ["general", "z"]);
        let listed = |mode: &Mode<Instructions>| Vec::from_iter(mode.capabilities.iter().cloned());
        assert_eq!(listed(&replaced.modes["general"]), [Capability::Targets]);
        assert_eq!(
            listed(&declared.modes["a"]),
            [Capability::Read, Capability::Targets]
        );
        assert_eq!(
            declared.modes["a"].instructions,
            Some("look".parse().unwrap())
        );
        let hinted = mode("capabilities: []\nhint: Thinks").unwrap();
        assert_eq!(hinted.modes["m"].hint, Some("Thinks".parse().unwrap()));
        for blank in ["instructions", "hint"] {
            let error = mode(&format!("capabilities: []\n{blank}: ' '"))
                .unwrap_err()
                .to_string();
            assert!(
                error.contains(&format!("`modes.m.{blank}`: text must not be blank")),
                "{error}"
            );
        }
        let error = mode("capabilities: [interactive]").unwrap_err();
        assert!(error.to_string().contains("controlled by the runtime host"));
    }

    /// Blocked capabilities leave every mode as a configuration defining it without them.
    #[test]
    fn blocking_capabilities_defines_every_mode_without_them() {
        let modes = |general: &str, look: &str| {
            let modes = format!(
                "modes:\n  general:\n    capabilities: [{general}]\n  look:\n    capabilities: [{look}]\n    hint: Looks\n"
            );
            parse(&modes).unwrap()
        };
        let mut blocked = modes("read, exec, agents, mcp", "read, exec");
        let block = [Capability::Exec, Capability::Network];
        let block = CapabilitySet::from_iter(block).try_into().unwrap();
        blocked.block(&block);
        let defined = modes("read, agents, mcp", "read");
        assert_eq!(blocked.to_yaml().unwrap(), defined.to_yaml().unwrap());
    }

    #[test]
    fn default_mode_and_instructions_are_admitted_with_the_catalog() {
        const BASE: &str = r#"
providers:
  p:
    dialect: compatible
    codec: chat_completions
    base_url: http://127.0.0.1:1/v1
    models:
      m:
        model: x
        max_context: 128000
        max_output: 4096
"#;
        use skyhook_display::product::RootMode;
        let runtime = |top: &str, modes: &str| {
            parse(&format!("{top}\n{BASE}{modes}")).and_then(Config::into_runtime)
        };
        let two = "modes:\n  first:\n    capabilities: []\n  second:\n    capabilities: [read]\n";
        let config = runtime("default_mode: second", two).unwrap();
        assert_eq!(config.default_mode().as_str(), "second");
        let name = |name: &str| name.parse::<ModeName>().unwrap();
        let select = |mode| config.select_mode(&name(mode), RootMode::Switchable);
        assert_eq!(select("first").unwrap(), &name("first"));
        assert_matches!(select("missing"), Err(ConfigError::Mode { .. }));
        let refused = runtime("default_mode: missing", two).err().unwrap();
        assert_eq!(
            refused.to_string(),
            "invalid configuration: `default_mode`: default_mode is not a declared mode, \
             expected one of `general`, `first`, `second`"
        );
        // `general` stays the default, and declared, until the config says otherwise.
        for (top, modes) in [("", ""), ("", two), ("modes: {}", "")] {
            let config = runtime(top, modes).unwrap();
            assert_eq!(config.default_mode().as_str(), "general");
        }
        for (top, modes) in [
            ("default_mode: missing", two),
            (
                "",
                "modes:\n  blank:\n    capabilities: []\n    instructions: '  '",
            ),
        ] {
            assert!(runtime(top, modes).is_err(), "{top} {modes}");
        }
    }

    /// Refused against the product it configures, a host capability no product
    /// declares is refused where it is listed, with every capability it could be.
    #[test]
    fn host_capabilities_must_be_declared_by_the_product() {
        let declared = [HostCapabilityDeclaration {
            name: "host.review".parse().unwrap(),
            title: "Review".into(),
        }];
        let valid = skyhook_base::decode::one_of([
            "read",
            "write",
            "exec",
            "network",
            "targets",
            "agents",
            "mcp",
            "host.review",
        ]);
        let refused = |text: &str, declared: &[HostCapabilityDeclaration]| {
            let node = skyhook_config::yaml::read(text, None).unwrap();
            let checked = process(&node, |config: &Config| {
                config.refusals(Some(declared), Routes::Complete)
            });
            checked.map(drop).map_err(|refused| refused.to_string())
        };
        let mcp = "mcp:\n  s:\n    transport: stdio\n    start_command: [server]\n";
        for (text, at) in [
            (
                "modes:\n  m:\n    capabilities: [read, host.revew]",
                "3:26: `modes.m.capabilities[1]`",
            ),
            (
                &format!("{mcp}    capabilities: [host.revew]") as &str,
                "5:20: `mcp.s.capabilities[0]`",
            ),
        ] {
            assert_eq!(
                refused(text, &declared),
                Err(format!(
                    "{at}: unknown capability `host.revew`, expected one of {valid}"
                ))
            );
            assert!(refused(&text.replace("revew", "review"), &[]).is_err());
            refused(&text.replace("revew", "review"), &declared).unwrap();
        }
    }

    /// A product is offered what it can use alone: a mode or an MCP server naming a host
    /// capability it does not declare is left out as though it were not configured, the
    /// built-in mode of its name standing in for a mode, and a default mode left out
    /// falls back to `general`; a product declaring the capability is offered every one
    /// as written.
    #[test]
    fn a_product_is_offered_only_what_it_can_use() {
        let text = "default_mode: review\nmodes:\n  general:\n    capabilities: [read, host.review]\n  \
                    review:\n    capabilities: [host.review]\n  look:\n    capabilities: [read]\nmcp:\n  \
                    docs:\n    transport: stdio\n    start_command: [docs]\n    \
                    capabilities: [read, host.review]\n  plain:\n    transport: stdio\n    \
                    start_command: [plain]\n";
        let config = parse(text).unwrap();
        let declared = [HostCapabilityDeclaration {
            name: "host.review".parse().unwrap(),
            title: "Review".into(),
        }];
        let mut declaring = config.clone();
        declaring.offer(&declared);
        assert_eq!(declaring.to_yaml().unwrap(), config.to_yaml().unwrap());
        let mut offered = config;
        offered.offer(&[]);
        let modes = Vec::from_iter(offered.modes.keys().map(ModeName::as_str));
        assert_eq!(modes, ["general", "look"]);
        assert_eq!(offered.modes["general"], default_modes()["general"]);
        assert_eq!(offered.default_mode, default_mode());
        assert_eq!(Vec::from_iter(offered.mcp.keys()), ["plain"]);
    }

    /// One run refuses every bad value of a document and every reference to something
    /// that decoded, each where it is written and in the order written.
    #[test]
    fn a_document_is_refused_once_with_every_refusal_where_it_is_written() {
        let text = "providers:\n  p:\n    dialect: compatible\n    codec: chat\n    \
                    base_url: http://h/v1\n    models:\n      m: {model: x}\n      n: {model: x, \
                    max_context: 2, max_output: 2}\ntargets:\n  t:\n    host: h\n    transport: {ssh: {}}\n    \
                    via: nope\nmodes:\n  m:\n    capabilities: [wirte]\n";
        let refused = Config::from_yaml(text).unwrap_err().to_string();
        let lines = Vec::from_iter(refused.lines().skip(1));
        let codecs = skyhook_base::decode::one_of(skyhook_display::provider::CodecName::NAMES);
        let capabilities = skyhook_base::decode::one_of([
            "read", "write", "exec", "network", "targets", "agents", "mcp",
        ]);
        assert_eq!(
            lines,
            [
                format!(
                    "4:12: `providers.p.codec`: unknown variant `chat`, expected one of {codecs}"
                ),
                "7:10: `providers.p.models.m`: missing required fields `max_context`, `max_output`"
                    .into(),
                "13:10: `targets.t.via`: target `t` references unknown via target `nope`, and \
                 none is configured"
                    .into(),
                format!(
                    "16:20: `modes.m.capabilities[0]`: unknown capability `wirte`, expected one \
                     of {capabilities}"
                ),
            ],
            "{refused}"
        );
    }
}
