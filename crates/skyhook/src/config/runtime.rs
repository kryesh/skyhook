//! Runtime admission, configuration-bound model selection, and the model catalog.
//!
//! A [`Config`] holds provider entries as written, for inspection and caller
//! edits. Sealing it admits every entry; only the sealed generation builds
//! providers, so an edit is always checked before it takes effect.

use std::sync::Arc;

use indexmap::IndexMap;

use super::{Config, ConfigError, Offered};
use crate::config::mode::Instructions;
use crate::{
    provider::{ModelEntry, dialect::AdmittedProvider},
    target::Routes,
};
use skyhook_base::decode::Expected;
use skyhook_display::config::delegation::LeftOut;
use skyhook_display::config::delegation::{Delegation, DelegationName, ModelChoice};
use skyhook_display::config::mode::{Mode, ModeName};
use skyhook_display::{
    identity::HostName,
    product::RootMode,
    provider::{
        CodecName,
        model::{ModelProfile, ModelRef, ProviderName},
    },
};

/// An admitted, immutable configuration generation. Admission validates settings
/// and catalog membership without reading credentials or starting work.
/// Clone shares that generation; reload admits a new one.
#[derive(Clone)]
pub struct RuntimeConfig(Arc<Admitted>);

struct Admitted {
    config: Config,
    providers: IndexMap<ProviderName, Arc<AdmittedProvider>>,
    /// Where the default model sits in `providers`.
    default: (usize, usize),
    offered: Offered,
}

/// Why a model name selects no configured model.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum SelectionError {
    #[error("provider is not configured")]
    UnknownProvider,
    #[error("model is not configured")]
    UnknownModel,
}

/// What a choice selects of one immutable configuration: the model a session on it runs
/// on, which a delegation names.
#[derive(Clone)]
pub struct ConfiguredChoice {
    choice: ModelChoice,
    model: ConfiguredModel,
}

impl ConfiguredChoice {
    pub fn choice(&self) -> &ModelChoice {
        &self.choice
    }

    pub fn model(&self) -> &ConfiguredModel {
        &self.model
    }

    pub fn config(&self) -> &RuntimeConfig {
        self.model.config()
    }
}

/// A model selected from, and retaining, exactly one immutable configuration.
/// Names remain open-ended external identifiers; the indices are process-local
/// and must not be persisted. Resume/reload selects the recorded name again.
#[derive(Clone)]
pub struct ConfiguredModel {
    config: RuntimeConfig,
    provider: usize,
    model: usize,
}

impl Config {
    /// Seal the configuration, caller edits included: its one admission. Targets, modes
    /// and every provider entry are admitted, and the default model resolved, before the
    /// catalog; all admission and selection errors precede credential lookup, provider
    /// contexts, or workspace access.
    pub fn into_runtime(self) -> Result<RuntimeConfig, ConfigError> {
        let providers = self.admit()?;
        self.sealable(Routes::Sessions)
            .map_err(ConfigError::Refused)?;
        let starting = self.starting_model().ok_or(ConfigError::NoModels)?;
        let (default, _) =
            (self.selected(&starting)).expect("sealing proved the default model configured");
        let offered = self.offered_delegations();
        Ok(RuntimeConfig(Arc::new(Admitted {
            config: self,
            providers,
            default,
            offered,
        })))
    }
}

impl RuntimeConfig {
    /// The configuration as written; editing a clone and sealing it again
    /// admits a new generation.
    pub fn config(&self) -> &Config {
        &self.0.config
    }

    /// Each harness serves the whole catalog. A provider is built when its first
    /// conversation opens, which on resume need not be on the starting model.
    pub(crate) fn catalog(&self, host: &HostName) -> IndexMap<ModelRef, ModelEntry> {
        self.0
            .providers
            .iter()
            .flat_map(|(name, settings)| settings.serve(name, host))
            .collect()
    }

    /// Admit an external or persisted choice against this configuration generation: a
    /// configured model, or a delegation it offers.
    pub fn select(&self, choice: &ModelChoice) -> Result<ConfiguredChoice, ConfigError> {
        let model = match choice {
            ModelChoice::Model(model) => self.select_model(model)?,
            ModelChoice::Delegation(name) => {
                let offered = self.delegations();
                let delegation = offered.get(name).ok_or_else(|| ConfigError::Delegation {
                    name: name.clone(),
                    offered: Expected(offered.keys().cloned().collect()),
                })?;
                self.select_model(&delegation.model)?
            }
        };
        let choice = choice.clone();
        Ok(ConfiguredChoice { choice, model })
    }

    /// What a new session starts on: the default delegation where it is offered, else
    /// the default model.
    pub fn default_choice(&self) -> ConfiguredChoice {
        let offered = (self.config().default_delegation.as_ref())
            .filter(|name| self.delegations().contains_key(*name));
        let choice = match offered {
            Some(name) => ModelChoice::Delegation(name.clone()),
            None => ModelChoice::Model(self.default_model().name()),
        };
        self.select(&choice)
            .expect("admission proved the default configured")
    }

    /// The delegations offered, in declaration order.
    pub fn delegations(&self) -> &IndexMap<DelegationName, Delegation> {
        &self.0.offered.delegations
    }

    /// What the configuration leaves out of the delegations it offers.
    pub fn left_out(&self) -> &[LeftOut] {
        &self.0.offered.left_out
    }

    fn select_model(&self, name: &ModelRef) -> Result<ConfiguredModel, ConfigError> {
        let selected = self.config().selected(name).map(|(index, _)| index);
        let (provider, model) = selected.map_err(|error| ConfigError::Model {
            name: name.clone(),
            error,
            configured: self.config().configured_models(),
        })?;
        Ok(ConfiguredModel {
            config: self.clone(),
            provider,
            model,
        })
    }

    /// The profile of a configured model, by its qualified name.
    pub fn model(&self, name: &ModelRef) -> Option<&ModelProfile> {
        let provider = self.0.providers.get(&name.provider)?;
        Some(provider.models().get(&name.model)?.profile())
    }

    /// Where a configured model's requests go: its provider's API root and the codec
    /// it speaks there.
    pub fn endpoint(&self, name: &ModelRef) -> Option<(&str, CodecName)> {
        let provider = self.0.providers.get(&name.provider)?;
        Some((provider.root(), provider.models().get(&name.model)?.codec()))
    }

    /// Every configured model in declaration order, qualified by its provider.
    pub fn models(&self) -> impl Iterator<Item = (ModelRef, &ModelProfile)> {
        self.0.providers.iter().flat_map(|(provider, config)| {
            config.models().iter().map(move |(model, admitted)| {
                let name = ModelRef::new(provider.clone(), model.clone());
                (name, admitted.profile())
            })
        })
    }

    /// The modes a root that takes its mode as `root` says runs in, in declared order.
    pub fn root_modes(
        &self,
        root: RootMode,
    ) -> impl Iterator<Item = (&ModeName, &Mode<Instructions>)> {
        root.modes(self.default_mode(), &self.config().modes)
    }

    /// Admit an external mode name for a root that takes its mode as `root` says. Modes
    /// are looked up by name wherever they apply, so the admitted name is the selection.
    pub fn select_mode(&self, name: &ModeName, root: RootMode) -> Result<&ModeName, ConfigError> {
        let modes = || self.root_modes(root).map(|(name, _)| name);
        modes()
            .find(|mode| *mode == name)
            .ok_or_else(|| ConfigError::Mode {
                name: name.clone(),
                declared: Expected(modes().cloned().collect()),
            })
    }

    /// The mode a new session starts in; admission proved it declared.
    pub fn default_mode(&self) -> &ModeName {
        &self.config().default_mode
    }

    /// The configured `default_model`, else the first model of the first provider
    /// in source/merge order.
    pub(crate) fn default_model(&self) -> ConfiguredModel {
        let (provider, model) = self.0.default;
        ConfiguredModel {
            config: self.clone(),
            provider,
            model,
        }
    }
}

impl ConfiguredModel {
    pub fn name(&self) -> ModelRef {
        let (provider, config) = self.provider();
        let (model, _) = config
            .models()
            .get_index(self.model)
            .expect("admitted model remains in immutable catalog");
        ModelRef::new(provider.clone(), model.clone())
    }

    pub fn profile(&self) -> &ModelProfile {
        let (_, config) = self.provider();
        config
            .models()
            .get_index(self.model)
            .expect("admitted model remains in immutable catalog")
            .1
            .profile()
    }

    pub fn config(&self) -> &RuntimeConfig {
        &self.config
    }

    fn provider(&self) -> (&ProviderName, &Arc<AdmittedProvider>) {
        self.config
            .0
            .providers
            .get_index(self.provider)
            .expect("admitted provider remains in immutable catalog")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::dialect::{ModelSpec, ProviderSettings, compatible};
    use skyhook_display::provider::model::ModelName;
    use std::assert_matches;

    const VENDOR: &str = "vendor 任意";

    fn name(name: &str) -> ModelRef {
        name.parse().unwrap()
    }

    fn text(base_url: &str, authentication: &str, models: &str) -> String {
        let models = if models.is_empty() {
            "    models: {}\n".to_owned()
        } else {
            format!("    models:\n{models}")
        };
        format!(
            "providers:\n  vendor 任意:\n    dialect: compatible\n    codec: chat_completions\n    base_url: {base_url}\n{authentication}{models}"
        )
    }

    const MODELS: &str = "      z first 任意:\n        model: external:model/version\n        max_context: 8192\n        max_output: 512\n      a second:\n        model: another-external-model\n        max_context: 4096\n        max_output: 256\n";

    fn config() -> Config {
        Config::from_yaml(&text("http://127.0.0.1:1/v1", "", MODELS)).unwrap()
    }

    fn models_mut(config: &mut Config) -> &mut IndexMap<ModelName, ModelSpec<compatible::Patch>> {
        let ProviderSettings::Compatible(provider) =
            &mut config.providers.get_index_mut(0).unwrap().1.settings
        else {
            panic!("compatible fixture");
        };
        &mut provider.models
    }

    #[test]
    fn selection_retains_its_generation_and_open_names_in_insertion_order() {
        let original = config();
        let runtime = original.clone().into_runtime().unwrap();
        let selected = runtime.default_model();
        assert_eq!(selected.name().to_string(), "vendor 任意/z first 任意");
        let profile = selected.profile();
        assert_eq!(profile.model.as_str(), "external:model/version");
        assert_eq!(profile.max_context.get(), 8192);
        let second = runtime.select_model(&name("vendor 任意/a second")).unwrap();
        assert_eq!(second.name().to_string(), "vendor 任意/a second");
        for (unknown, reason) in [
            ("unknown/a second", SelectionError::UnknownProvider),
            ("vendor 任意/unknown", SelectionError::UnknownModel),
        ] {
            let unknown = name(unknown);
            assert!(
                matches!(runtime.select_model(&unknown), Err(ConfigError::Model { name, error, .. }) if name == unknown && error == reason),
                "{unknown}"
            );
        }
        assert!(Arc::ptr_eq(&selected.config.0, &second.config.0));

        let mut reload = original;
        models_mut(&mut reload)["z first 任意"].profile.model =
            "replacement-wire-model".parse().unwrap();
        models_mut(&mut reload).swap_remove("a second");
        let reloaded = reload.into_runtime().unwrap();
        let rebound = reloaded.select_model(&selected.name()).unwrap();
        assert!(!Arc::ptr_eq(&selected.config.0, &rebound.config.0));
        assert_eq!(rebound.profile().model.as_str(), "replacement-wire-model");
        assert!(reloaded.select_model(&second.name()).is_err());
        drop(runtime);
        assert_eq!(selected.profile().model.as_str(), "external:model/version");
        assert_eq!(second.profile().model.as_str(), "another-external-model");
    }

    #[test]
    fn default_model_is_declared_or_first_and_must_be_a_member() {
        let explicit = format!(
            "default_model: {VENDOR}/a second\n{}",
            text("http://127.0.0.1:1/v1", "", MODELS)
        );
        let runtime = Config::from_yaml(&explicit)
            .unwrap()
            .into_runtime()
            .unwrap();
        assert_eq!(
            runtime.default_model().name().to_string(),
            "vendor 任意/a second"
        );
        assert_eq!(
            runtime.default_choice().choice(),
            &ModelChoice::Model(name("vendor 任意/a second"))
        );
        // An offered default delegation takes precedence, on the model it names.
        let delegated = format!(
            "default_delegation: deep\ndelegations:\n  deep:\n    model: {VENDOR}/z first 任意\n    \
             children: {{}}\n{explicit}"
        );
        let delegated = Config::from_yaml(&delegated).unwrap().into_runtime();
        let choice = delegated.unwrap().default_choice();
        assert_eq!(choice.choice().to_string(), "deep");
        assert_eq!(choice.model().name(), name("vendor 任意/z first 任意"));
        let missing = format!(
            "default_model: {VENDOR}/missing\n{}",
            text("http://127.0.0.1:1/v1", "", MODELS)
        );
        let error = Config::from_yaml(&missing).unwrap().into_runtime().err();
        assert_matches!(&error, Some(ConfigError::Refused(_)));
        let configured = skyhook_base::decode::one_of(runtime.models().map(|(name, _)| name));
        assert_eq!(
            error.unwrap().to_string(),
            format!(
                "invalid configuration: `default_model`: model is not configured, expected one \
                 of {configured}"
            )
        );
        assert!(Config::from_yaml("default_model: unqualified").is_err());
        // An earlier provider without models does not supply the default.
        let two = format!(
            "providers:\n  empty:\n    dialect: codex\n    codec: responses\n  vendor 任意:\n    dialect: compatible\n    codec: chat_completions\n    base_url: http://127.0.0.1:1/v1\n    models:\n{MODELS}"
        );
        let runtime = Config::from_yaml(&two).unwrap().into_runtime().unwrap();
        assert_eq!(
            runtime.default_model().name().to_string(),
            "vendor 任意/z first 任意"
        );
    }

    /// A delegation offers only configured models: a child that is not is left out of it,
    /// a delegation whose own model is not is left out whole, and a default delegation
    /// that names none offered leaves new sessions on the default model; each is said.
    #[test]
    fn a_delegation_naming_what_is_not_configured_is_left_out_and_said() {
        let provider = |name: &str, models: &[&str]| {
            let models = models.iter().map(|model| {
                format!("      {model}: {{model: {model}, max_context: 8192, max_output: 512}}\n")
            });
            format!(
                "  {name}:\n    dialect: compatible\n    codec: chat_completions\n    base_url: \
                 http://127.0.0.1:1/v1\n    models:\n{}",
                models.collect::<String>()
            )
        };
        let text = |default: &str| {
            format!(
                "default_delegation: {default}\ndelegations:\n  mixed:\n    model: alpha/large\n    \
                 children:\n      beta/coder: Edits\n      alpha/small: Cheap\n  gone:\n    \
                 model: beta/mini\n    children:\n      alpha/large: Deep\nproviders:\n{}",
                provider("alpha", &["large", "small"])
            )
        };
        for default in ["gone", "undeclared"] {
            let runtime = Config::from_yaml(&text(default)).unwrap().into_runtime();
            let runtime = runtime.unwrap();
            let offered = Vec::from_iter(runtime.delegations().keys().map(ToString::to_string));
            assert_eq!(offered, ["mixed"]);
            let children = runtime.delegations()["mixed"].children.iter();
            let children = Vec::from_iter(children.map(|(model, _)| model.to_string()));
            assert_eq!(children, ["alpha/small"]);
            let said_out = Vec::from_iter(runtime.left_out().iter().map(ToString::to_string));
            assert_eq!(
                said_out[..2],
                [
                    "Delegation `mixed` offers no `beta/coder`: it is not configured.",
                    "Delegation `gone` is not offered: its model `beta/mini` is not configured.",
                ]
            );
            let said = format!(
                "The default delegation `{default}` is not offered, so new sessions start on the \
                 default model."
            );
            assert_eq!(said_out[2..], [said]);
            let starts = runtime.default_choice();
            assert_eq!(starts.choice(), &ModelChoice::Model(name("alpha/large")));
            let left_out = ModelChoice::Delegation("gone".parse().unwrap());
            let refused = runtime.select(&left_out).err().unwrap().to_string();
            let unoffered = "invalid delegation `gone`: delegation is not offered, expected one \
                             of `mixed`";
            assert_eq!(refused, unoffered);
        }
        // Where every delegation is left out, none is offered.
        let gone = "delegations:\n  gone:\n    model: beta/mini\n    children: {}\n";
        let gone = format!("{gone}providers:\n{}", provider("alpha", &["large"]));
        let runtime = Config::from_yaml(&gone).unwrap().into_runtime().unwrap();
        let left_out = ModelChoice::Delegation("gone".parse().unwrap());
        let refused = runtime.select(&left_out).err().unwrap().to_string();
        assert_eq!(
            refused,
            "invalid delegation `gone`: no delegation is offered"
        );
    }

    #[test]
    fn only_conversations_on_the_provider_that_cannot_initialize_fail() {
        use skyhook_display::provider::ProviderErrorKind::Authentication;

        let root = tempfile::tempdir().unwrap();
        let file_name = root.path().file_name().unwrap().to_string_lossy();
        let variable = format!("SKYHOOK_ABSENT_{file_name}");
        assert!(std::env::var_os(&variable).is_none());
        let keyed = format!("    api_key: {{env: {variable}}}\n");
        let providers = text("http://127.0.0.1:1/v1", &keyed, MODELS);
        let document = format!(
            "{providers}  healthy:\n    dialect: openai\n    codec: responses\n    models:\n{MODELS}  unfiled:\n    dialect: codex\n    models:\n{MODELS}"
        );
        let runtime = Config::from_yaml(&document)
            .unwrap()
            .into_runtime()
            .unwrap();
        let selected = runtime.select(&name("healthy/a second").into()).unwrap();
        let workspace = crate::agent::Root::Local(root.path().into());
        let harness = crate::agent::HarnessConfig::configured(
            &selected,
            workspace,
            root.path(),
            "test".parse().unwrap(),
        );
        let open = |model: &ModelRef| {
            harness.models[model]
                .provider
                .open_context("test".parse().unwrap())
        };
        open(&selected.model().name()).unwrap();

        // The default still names a configured provider. Switching to it must
        // report its own failure, without revealing the credential or its source.
        let error = open(&runtime.default_model().name()).err().unwrap();
        assert_eq!(error.kind(), Authentication);
        assert_eq!(
            error.message,
            format!(
                "provider `{VENDOR}` could not be initialized: its credential could not be read"
            )
        );
        let error = open(&name("unfiled/a second")).err().unwrap();
        assert_eq!(error.kind(), Authentication);
        assert!(
            error.message.contains("`unfiled`")
                && error.message.contains("nowhere to keep a login"),
            "{error}"
        );
    }

    #[test]
    fn admission_checks_all_catalog_members_before_selection_or_credentials() {
        let healthy = text("http://127.0.0.1:1/v1", "", MODELS);
        let invalid =
            format!("{healthy}  unused:\n    dialect: openai\n    api_key: {{env: ''}}\n");
        assert_matches!(Config::from_yaml(&invalid), Err(ConfigError::Invalid(_)));

        // Targets precede catalog checks.
        let mut raw = Config::from_yaml(&text("http://127.0.0.1:1/v1", "", "")).unwrap();
        raw.targets =
            skyhook_config::yaml::parse("root:\n  host: unused\n  transport: {ssh: {}}").unwrap();
        assert!(matches!(
            raw.clone().into_runtime(),
            Err(ConfigError::Refused(_))
        ));
        raw.targets.entries.clear();
        assert!(matches!(raw.into_runtime(), Err(ConfigError::NoModels)));
        // Keys are the qualified name's parts, so they cannot contain its separator.
        assert!(
            Config::from_yaml("providers:\n  a/b:\n    dialect: codex\n    codec: responses\n")
                .is_err()
        );
    }
}
