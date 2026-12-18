//! Security-only settings, which a host keeps beside the shared configuration and hands in.

use skyhook::config::mode::Instructions;
use skyhook::product::{Product, Settings};
use std::{collections::BTreeMap, num::NonZeroU16};

use indexmap::{IndexMap, IndexSet};
use serde::Serialize;
use skyhook::{
    config::{Config, ConfigError, Refused, undeclared_capabilities},
    mcp::config::McpServerConfig,
};
use skyhook_base::{
    decode::{Decode, Diagnostic, Path as Steps, Segment, Source},
    enums::NamedEnum,
    newtype::Prose,
};
use skyhook_display::config::delegation::{Delegates, Delegation, DelegationName, LeftOut};
use skyhook_display::config::effective::{Delegated, ProductShared, Shared};
use skyhook_display::config::mode::ModeName;
use skyhook_display::config::row::Row;
use skyhook_display::tool::policy::{CapabilitySet, ModeCapabilities};
use skyhook_display::{config::mode::Mode, provider::model::ModelRef};

use crate::{cvss::Severity, modes, store::RunOptions};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, NamedEnum)]
#[serde(rename_all = "snake_case")]
pub enum ModelRole {
    Orchestrator,
    Explorer,
    Validator,
    Environment,
    Poc,
    Reporter,
}

/// The section of the settings whose entries are the models the run's delegation offers.
pub(crate) const MODELS: &str = "models";

/// The name of the run's one delegation.
pub(crate) const DELEGATION: &str = "security";

/// A model's assignment in a table of them reads as the roles it holds and its hint.
fn assignment_columns(record: &mut skyhook_base::decode::Record) {
    record.columns = vec!["roles".into(), "hint".into()];
}

#[derive(Clone, Debug, Serialize, Decode)]
#[decode(describe = "assignment_columns")]
pub struct ModelAssignment {
    #[decode(label = "Roles")]
    pub roles: IndexSet<ModelRole>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[decode(label = "Hint", writing = Words)]
    pub hint: Option<Prose>,
    /// Where the assignment is written, named when it is refused.
    #[serde(skip)]
    #[decode(source)]
    pub at: Source,
}

/// What an account reads of a system model's assignment: the roles it holds and its
/// hint, by which a run offers the model to its agents.
#[derive(Serialize, Decode)]
#[decode(describe = "assignment_columns")]
struct SharedAssignment {
    #[decode(label = "Roles")]
    roles: IndexSet<ModelRole>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[decode(label = "Hint")]
    hint: Option<Prose>,
}

/// The product's own settings as a host keeps them; a document that sets none is the
/// default.
#[derive(Clone, Debug, Default, Serialize, Decode)]
#[serde(default)]
pub struct SecurityConfig {
    #[decode(label = "Models", key_label = "Model")]
    pub models: IndexMap<ModelRef, ModelAssignment>,
    #[decode(label = "MCP servers", key_label = "Name")]
    pub mcp: BTreeMap<String, McpServerConfig>,
    /// Named entries replace the embedded mode of the same name whole.
    #[decode(label = "Modes", key_label = "Name")]
    pub modes: IndexMap<ModeName, Mode<Instructions>>,
    /// How many agents a new run's scheduler runs at once; the run persists what it starts
    /// with.
    #[decode(label = "Workers")]
    pub workers: Option<NonZeroU16>,
    #[decode(label = "Shortlist")]
    pub shortlist: Option<Severity>,
}

/// Each MCP server works where its document says and each model assignment is refused
/// where it is written; a mode or server may grant only what the product declares, and a
/// root mode no less than the product's root cannot run without. Of the system's, an
/// account reads each model's assignment, the roles it holds and its hint, as its runs
/// are offered the models by them.
impl Settings for SecurityConfig {
    fn shared(&self, row: &Row) -> Shared {
        let Row::Entry {
            machine: None,
            section,
            name,
        } = row
        else {
            return Shared::Named;
        };
        let assigned = (section.as_str() == MODELS)
            .then(|| name.as_str().parse::<ModelRef>().ok())
            .flatten()
            .and_then(|model| self.models.get(&model));
        assigned.map_or(Shared::Named, |assignment| {
            let shared = SharedAssignment {
                roles: assignment.roles.clone(),
                hint: assignment.hint.clone(),
            };
            Shared::Product(ProductShared::of(&shared))
        })
    }

    /// The run's delegation where it makes one, and each assignment naming a model the
    /// configuration does not configure, whether or not it makes one.
    fn delegation(&self, config: &Config) -> Option<Delegated> {
        let name: DelegationName = DELEGATION
            .parse()
            .expect("the delegation's name is nonblank");
        let unconfigured = self.unconfigured(config).map(|(model, ..)| LeftOut::Child {
            delegation: name.clone(),
            model: model.clone(),
        });
        let left_out = Vec::from_iter(unconfigured);
        let model = self
            .run_delegation(config)
            .map(|(_, delegation)| delegation.model);
        (model.is_some() || !left_out.is_empty()).then_some(Delegated {
            name,
            model,
            left_out,
        })
    }

    fn check(&self) -> Vec<Refused> {
        let profile = Product::profile(&crate::product::Security);
        let mut refused = undeclared_capabilities(&self.modes, &self.mcp, &profile.capabilities);
        let name = modes::root();
        if let Some(root) = self.modes.get(&name) {
            let held = root.capabilities.set();
            if let Err(required) = profile.runs_holding(|capability| held.contains(capability)) {
                let at = ["modes", name.as_str(), "capabilities"];
                let path = at.map(|key| Segment::Key(key.to_owned())).into();
                refused.push(Refused::new(path, required));
            }
        }
        refused
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum Error {
    /// An assignment naming no configured model, where it is written.
    #[error("{0}")]
    ModelAssignment(Diagnostic),
}

impl SecurityConfig {
    /// A new run's options: the flags', then the configured, then the defaults.
    pub(crate) fn run_options(
        &self,
        shortlist: Option<Severity>,
        workers: Option<NonZeroU16>,
    ) -> RunOptions {
        let defaults = RunOptions::default();
        RunOptions {
            threshold: shortlist.or(self.shortlist).unwrap_or(defaults.threshold),
            workers: workers.or(self.workers).unwrap_or(defaults.workers),
        }
    }

    /// What the settings leave for the host to tell the user.
    pub(crate) fn warnings(&self) -> Vec<String> {
        let unassigned = (self.models.values()).all(|assignment| assignment.roles.is_empty());
        let warning = "no model role hints configured; every agent runs on the default model (see security.example.yaml)";
        Vec::from_iter(unassigned.then(|| warning.to_owned()))
    }

    /// Replace ordinary modes with the security modes, merge MCP servers, and make the
    /// model assignments the run's one delegation. Nothing changes when an assigned model
    /// is not configured.
    pub(crate) fn apply(&self, config: &mut Config) -> Result<(), Error> {
        for (model, assignment, refused) in self.unconfigured(config) {
            let ConfigError::Model {
                error, configured, ..
            } = refused
            else {
                continue;
            };
            let path = vec![Segment::Key(MODELS.into()), Segment::Key(model.to_string())];
            return Err(Error::ModelAssignment(Diagnostic {
                at: assignment.at.clone(),
                path: Steps(path),
                message: format!("{error}, {configured}"),
            }));
        }
        config.delegations = self.run_delegation(config).into_iter().collect();
        config.default_delegation = config.delegations.keys().next().cloned();
        config.modes = modes::configured(&self.modes);
        // The root runs in its mode alone, so what that mode lacks no mode of a session holds:
        // a root without a capability runs as a session blocking it does.
        let root = config.modes[&modes::root()].capabilities.set();
        let held = config
            .modes
            .values()
            .flat_map(|mode| mode.capabilities.iter());
        let lacking = held.filter(|capability| !root.contains(capability));
        let lacking = ModeCapabilities::try_from(lacking.cloned().collect::<CapabilitySet>());
        config.block(&lacking.expect("no mode lists interaction"));
        config.default_mode = modes::root();
        config.mcp.extend(self.mcp.clone());
        Ok(())
    }

    /// Each assignment naming a model `config` does not configure, and why.
    fn unconfigured<'a>(
        &'a self,
        config: &'a Config,
    ) -> impl Iterator<Item = (&'a ModelRef, &'a ModelAssignment, ConfigError)> + 'a {
        let refused =
            |(model, assignment)| Some((model, assignment, config.model_profile(model).err()?));
        self.models.iter().filter_map(refused)
    }

    /// The run's delegation, `security`, where any model holds a role: it starts on the
    /// first model holding the orchestrator's, else on the model the configuration starts
    /// new sessions on, and offers every model holding one, in configuration order,
    /// described by its roles and its assignment's hint.
    fn run_delegation(&self, config: &Config) -> Option<(DelegationName, Delegation)> {
        let assigned = |model: &ModelRef| {
            let assignment = self.models.get(model)?;
            (!assignment.roles.is_empty()).then_some(assignment)
        };
        let children: Delegates = (config.models())
            .filter_map(|(model, _)| {
                let assignment = assigned(&model)?;
                let roles = Vec::from_iter(assignment.roles.iter().map(|role| role.as_str()));
                let mut text = format!("Roles: {}", roles.join(", "));
                if let Some(hint) = &assignment.hint {
                    text.push_str(". ");
                    text.push_str(hint.as_str());
                }
                Some((model, text.parse().expect("role prefix is nonblank")))
            })
            .collect();
        let orchestrates = |(_, assignment): &(&ModelRef, &ModelAssignment)| {
            assignment.roles.contains(&ModelRole::Orchestrator)
        };
        let orchestrator = self
            .models
            .iter()
            .find(orchestrates)
            .map(|(model, _)| model);
        let model = orchestrator.cloned().or_else(|| config.starting_model())?;
        let name = DELEGATION
            .parse()
            .expect("the delegation's name is nonblank");
        (!children.is_empty()).then_some((name, Delegation { model, children }))
    }
}

#[cfg(test)]
mod tests {
    use std::assert_matches;

    use super::*;
    use serde_json::json;

    const SHARED: &str = r#"
providers:
  test:
    dialect: compatible
    codec: chat_completions
    base_url: https://example.test/v1
    models:
      first:
        model: first
        max_context: 4096
        max_output: 512
      second:
        model: second
        max_context: 4096
        max_output: 512
      unassigned:
        model: third
        max_context: 4096
        max_output: 512
"#;

    fn shared() -> Config {
        Config::from_yaml(SHARED).unwrap()
    }

    /// The shared configuration may start sessions in a mode the product installs.
    #[test]
    fn a_default_mode_the_product_installs_loads_and_seals() {
        let text = format!("default_mode: {}\n{SHARED}", modes::root());
        let mut config = Config::from_yaml(&text).unwrap();
        SecurityConfig::default().apply(&mut config).unwrap();
        config.into_runtime().unwrap();
    }

    /// The product declares its delegation table and the delegation's name as it makes the
    /// delegation: on the first model holding the orchestrator's role, else on the model the
    /// configuration starts new sessions on, its default model and else its first; saying
    /// each assignment that names a model not configured, whether or not it makes one.
    #[test]
    fn the_delegation_starts_on_the_orchestrator_else_where_sessions_start() {
        let declared = Product::profile(&crate::product::Security)
            .delegation
            .unwrap();
        let roles = |orchestrates: &str| {
            let mut models = serde_json::Map::new();
            for model in ["test/first", "test/second"] {
                let roles = match model == orchestrates {
                    true => json!(["orchestrator"]),
                    false => json!(["explorer"]),
                };
                models.insert(model.to_owned(), json!({ "roles": roles }));
            }
            parse(json!({ declared.section.as_str(): models }))
        };
        let mut config = shared();
        let started = |security: &SecurityConfig, config: &Config| {
            let made = Settings::delegation(security, config).unwrap();
            assert_eq!(made.name, declared.name);
            made.model
                .map(|model| model.to_string())
                .unwrap_or_default()
        };
        assert_eq!(started(&roles("test/second"), &config), "test/second");
        assert_eq!(started(&roles("none"), &config), "test/first");
        config.default_model = Some("test/unassigned".parse().unwrap());
        assert_eq!(started(&roles("none"), &config), "test/unassigned");
        let missing = roles("test/missing");
        let made = Settings::delegation(&missing, &config).unwrap();
        assert!(made.left_out.is_empty(), "{:?}", made.left_out);
        // Its only assignment names no configured model: it makes no delegation, and says so.
        let missing = parse(json!({"models": {"test/missing": {"roles": ["orchestrator"]}}}));
        let made = Settings::delegation(&missing, &config).unwrap();
        let model: ModelRef = "test/missing".parse().unwrap();
        assert_eq!(made.model, None);
        let delegation = made.name.clone();
        assert_eq!(made.left_out, [LeftOut::Child { delegation, model }]);
    }

    fn parse(value: serde_json::Value) -> SecurityConfig {
        let text = serde_json::to_string(&value).unwrap();
        skyhook_config::yaml::parse(&text).unwrap()
    }

    /// The run's one delegation starts on the first orchestrator and offers each model
    /// holding a role, in configuration order, described by its roles and its own hint;
    /// it replaces the shared delegations, and with no role held there is none.
    #[test]
    fn assignments_become_the_runs_delegation_and_root_the_modes() {
        let security = parse(json!({"models": {
            "test/second": {"roles": ["orchestrator", "validator"], "hint": "Prefer deep review."},
            "test/first": {"roles": ["explorer"]},
            "test/unassigned": {"roles": [], "hint": "Ignored."}
        }}));
        let shared_delegation = "delegations:\n  own:\n    model: test/first\n    children:\n      \
                                 test/first: Mine\n";
        let mut config = Config::from_yaml(&format!("{shared_delegation}{SHARED}")).unwrap();
        config.default_delegation = Some("own".parse().unwrap());
        // The orchestrator, not the configured default model, is what the run starts on.
        config.default_model = Some("test/first".parse().unwrap());
        security.apply(&mut config).unwrap();
        let offered = Vec::from_iter(config.delegations.keys().map(ToString::to_string));
        assert_eq!(offered, ["security"]);
        assert_eq!(config.default_delegation, Some("security".parse().unwrap()));
        let delegation = &config.delegations["security"];
        assert_eq!(delegation.model, "test/second".parse().unwrap());
        let children = delegation.children.iter();
        let children =
            Vec::from_iter(children.map(|(model, hint)| (model.to_string(), hint.as_str())));
        assert_eq!(
            children,
            [
                ("test/first".to_owned(), "Roles: explorer"),
                (
                    "test/second".to_owned(),
                    "Roles: orchestrator, validator. Prefer deep review."
                ),
            ]
        );
        assert_eq!(config.default_mode, modes::root());
        assert!(!config.modes.contains_key("general"));
        assert!(config.modes.contains_key(&modes::root()));
        let runtime = config.into_runtime().unwrap();
        assert_eq!(runtime.default_choice().choice().to_string(), "security");

        let mut config = Config::from_yaml(&format!("{shared_delegation}{SHARED}")).unwrap();
        parse(json!({"models": {"test/first": {"roles": [], "hint": "Ignored."}}}))
            .apply(&mut config)
            .unwrap();
        assert!(config.delegations.is_empty() && config.default_delegation.is_none());
    }

    #[test]
    fn a_refused_assignment_names_its_file_and_named_modes_replace() {
        let mut security = parse(json!({
            "models": {"test/missing": {"roles": ["validator"]}},
            "modes": {"report": {"capabilities": ["read", "targets"]}},
            "mcp": {"security": {"transport": "stdio", "start_command": ["/bin/true"]}},
        }));
        let modes = modes::configured(&security.modes);
        assert_eq!(
            modes["report"]
                .capabilities
                .iter()
                .cloned()
                .collect::<Vec<_>>(),
            [
                skyhook_display::tool::policy::Capability::Read,
                skyhook_display::tool::policy::Capability::Targets
            ]
        );
        assert!(modes.contains_key("orchestrate"));
        let mut config = shared();
        let before = serde_json::to_value(&config).unwrap();
        let configured = skyhook_base::decode::one_of(config.models().map(|(model, _)| model));
        let refusal = format!(
            "1:27: `models.test/missing`: model is not configured, expected one of {configured}"
        );
        assert_eq!(
            security.apply(&mut config).unwrap_err().to_string(),
            refusal
        );
        security.models[0].at.file = Some(std::path::Path::new("/user/security.yaml").into());
        let error = security.apply(&mut config).unwrap_err();
        assert_matches!(&error, Error::ModelAssignment(_));
        assert_eq!(error.to_string(), format!("/user/security.yaml:{refusal}"));
        assert_eq!(serde_json::to_value(&config).unwrap(), before);
        security.models.clear();
        security.apply(&mut config).unwrap();
        assert!(config.mcp.contains_key("security"));
    }

    /// A root mode without what the product's root cannot run without is refused where its
    /// capabilities are written.
    #[test]
    fn a_root_mode_lacking_a_required_capability_is_refused() {
        let capabilities = json!([
            "read",
            "agents",
            "security.research",
            "security.scheduled",
            "security.coordinate",
            "security.verdict",
            "security.test"
        ]);
        let settings = parse(json!({"modes": {"orchestrate": {"capabilities": capabilities}}}));
        let refused = Vec::from_iter(settings.check().iter().map(ToString::to_string));
        let required =
            "`modes.orchestrate.capabilities`: skyhook-security cannot run without `write`";
        assert_eq!(refused, [required]);
    }

    /// A root mode configured without a capability a session may block runs every mode as
    /// a session blocking it does.
    #[test]
    fn a_root_lacking_a_blockable_capability_runs_as_its_block() {
        let live = crate::capabilities::SecurityCapability::Live.capability();
        let live = ModeCapabilities::try_from(CapabilitySet::from_iter([live])).unwrap();
        let mut root = modes::modes()[&modes::root()].clone();
        root.capabilities = root.capabilities.without(live.set());
        let custom = SecurityConfig {
            modes: [(modes::root(), root)].into_iter().collect(),
            ..SecurityConfig::default()
        };
        let mut lacking = shared();
        custom.apply(&mut lacking).unwrap();
        let mut blocked = shared();
        SecurityConfig::default().apply(&mut blocked).unwrap();
        blocked.block(&live);
        assert_eq!(lacking.modes, blocked.modes);
    }

    #[test]
    fn run_options_take_the_flags_over_the_configuration() {
        let mut config = SecurityConfig::default();
        assert_eq!(config.run_options(None, None), RunOptions::default());
        config.shortlist = Some(Severity::High);
        config.workers = NonZeroU16::new(3);
        let options = |shortlist, workers| {
            let options = config.run_options(shortlist, workers);
            (options.threshold, options.workers.get())
        };
        assert_eq!(options(None, None), (Severity::High, 3));
        let flags = options(Some(Severity::Medium), NonZeroU16::new(2));
        assert_eq!(flags, (Severity::Medium, 2));
    }

    /// Of the system's settings an account reads each model's roles and hint, which its
    /// runs are offered the model by, and of every other entry its name alone.
    #[test]
    fn an_account_reads_a_system_models_roles_and_hint_alone() {
        let security = parse(json!({
            "models": {"test/first": {"roles": ["explorer"], "hint": "Reads widely."}},
            "mcp": {"security": {"transport": "stdio", "start_command": ["/bin/true"]}},
        }));
        let row = |section: &str, name: &str| Row::Entry {
            machine: None,
            section: section.parse().unwrap(),
            name: name.parse().unwrap(),
        };
        let assignment = json!({"roles": ["explorer"], "hint": "Reads widely."});
        let Shared::Product(shown) = security.shared(&row("models", "test/first")) else {
            panic!("a model's assignment is read as the product declares");
        };
        assert_eq!(shown.settings(), &assignment);
        for (section, name) in [("mcp", "security"), ("models", "test/second")] {
            assert_eq!(
                security.shared(&row(section, name)),
                Shared::Named,
                "{section}"
            );
        }
    }
}
