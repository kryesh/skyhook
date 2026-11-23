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
use skyhook_display::config::mode::ModeName;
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

#[derive(Clone, Debug, Serialize, Decode)]
pub struct ModelAssignment {
    pub roles: IndexSet<ModelRole>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<Prose>,
    /// Where the assignment is written, named when it is refused.
    #[serde(skip)]
    #[decode(source)]
    pub at: Source,
}

/// The product's own settings as a host keeps them; a document that sets none is the
/// default.
#[derive(Clone, Debug, Default, Serialize, Decode)]
#[serde(default)]
pub struct SecurityConfig {
    pub models: IndexMap<ModelRef, ModelAssignment>,
    pub mcp: BTreeMap<String, McpServerConfig>,
    /// Named entries replace the embedded mode of the same name whole.
    pub modes: IndexMap<ModeName, Mode<Instructions>>,
    /// How many agents a new run's scheduler runs at once; the run persists what it starts
    /// with.
    pub workers: Option<NonZeroU16>,
    pub shortlist: Option<Severity>,
}

/// Each MCP server works where its document says and each model assignment is refused
/// where it is written; a mode or server may grant only what the product declares, and a
/// root mode no less than the product's root cannot run without.
impl Settings for SecurityConfig {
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
    #[error(transparent)]
    Shared(#[from] ConfigError),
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

    /// Replace ordinary modes with the security modes, merge MCP servers, and rewrite model
    /// offers. Nothing changes when an assigned model is not configured.
    pub(crate) fn apply(&self, config: &mut Config) -> Result<(), Error> {
        for (model, assignment) in &self.models {
            if let Err(ConfigError::Model {
                error, configured, ..
            }) = config.model_profile(model)
            {
                let path = vec![
                    Segment::Key("models".into()),
                    Segment::Key(model.to_string()),
                ];
                return Err(Error::ModelAssignment(Diagnostic {
                    at: assignment.at.clone(),
                    path: Steps(path),
                    message: format!("{error}, {configured}"),
                }));
            }
        }
        if let Some((model, _)) = self
            .models
            .iter()
            .find(|(_, assignment)| assignment.roles.contains(&ModelRole::Orchestrator))
        {
            config.default_model = Some(model.clone());
        }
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
        let hints: Vec<(ModelRef, Option<Prose>)> = config
            .models()
            .map(|(model, profile)| {
                let hint = self
                    .models
                    .get(&model)
                    .filter(|assignment| !assignment.roles.is_empty())
                    .map(|assignment| {
                        let roles = assignment
                            .roles
                            .iter()
                            .map(|role| role.as_str())
                            .collect::<Vec<_>>()
                            .join(", ");
                        let mut text = format!("Roles: {roles}");
                        if let Some(hint) = assignment.hint.as_ref().or(profile.hint.as_ref()) {
                            text.push_str(". ");
                            text.push_str(hint.as_str());
                        }
                        text.parse().expect("role prefix is nonblank")
                    });
                (model, hint)
            })
            .collect();
        for (model, hint) in hints {
            config.model_profile_mut(&model)?.hint = hint;
        }
        Ok(())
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
        hint: Existing hint.
      second:
        model: second
        max_context: 4096
        max_output: 512
        hint: Another hint.
      unassigned:
        model: third
        max_context: 4096
        max_output: 512
        hint: Not offered.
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

    fn parse(value: serde_json::Value) -> SecurityConfig {
        let text = serde_json::to_string(&value).unwrap();
        skyhook_config::yaml::parse(&text).unwrap()
    }

    #[test]
    fn assignments_rewrite_hints_select_the_orchestrator_and_root_the_modes() {
        let security = parse(json!({"models": {
            "test/second": {"roles": ["orchestrator", "validator"], "hint": "Prefer deep review."},
            "test/first": {"roles": ["explorer", "orchestrator"]}
        }}));
        let mut config = shared();
        config.default_model = Some("test/first".parse().unwrap());
        security.apply(&mut config).unwrap();
        assert_eq!(config.default_model, Some("test/second".parse().unwrap()));
        assert_eq!(config.default_mode, modes::root());
        for (model, hint) in [
            (
                "test/second",
                Some("Roles: orchestrator, validator. Prefer deep review."),
            ),
            (
                "test/first",
                Some("Roles: explorer, orchestrator. Existing hint."),
            ),
            ("test/unassigned", None),
        ] {
            assert_eq!(
                config
                    .model_profile(&model.parse().unwrap())
                    .unwrap()
                    .hint
                    .as_ref()
                    .map(Prose::as_str),
                hint
            );
        }
        assert!(!config.modes.contains_key("general"));
        assert!(config.modes.contains_key(&modes::root()));
        config.into_runtime().unwrap();

        let mut config = shared();
        config.default_model = Some("test/first".parse().unwrap());
        parse(json!({"models": {"test/first": {"roles": [], "hint": "Ignored."}}}))
            .apply(&mut config)
            .unwrap();
        assert_eq!(config.default_model, Some("test/first".parse().unwrap()));
        assert!(config.models().all(|(_, profile)| profile.hint.is_none()));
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
}
