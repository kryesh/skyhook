//! Runtime admission, configuration-bound model selection, and the model catalog.
//!
//! A [`Config`] holds provider entries as written, for inspection and caller
//! edits. Sealing it admits every entry; only the sealed generation builds
//! providers, so an edit is always checked before it takes effect.

use std::sync::Arc;

use indexmap::IndexMap;

use super::{Config, ConfigError};
use crate::config::mode::Instructions;
use crate::{
    provider::{ModelEntry, dialect::AdmittedProvider},
    target::Routes,
};
use skyhook_base::decode::Expected;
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
    providers: IndexMap<ProviderName, AdmittedProvider>,
    /// Where the model a new session starts with sits in `providers`.
    default: (usize, usize),
}

/// Why a model name selects no configured model.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum SelectionError {
    #[error("provider is not configured")]
    UnknownProvider,
    #[error("model is not configured")]
    UnknownModel,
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
        let default = self.sealable(Routes::Sessions);
        let default = default.map_err(ConfigError::Refused)?;
        let first = providers
            .values()
            .position(|provider| !provider.models().is_empty())
            .ok_or(ConfigError::NoModels)?;
        let default = default.unwrap_or((first, 0));
        Ok(RuntimeConfig(Arc::new(Admitted {
            config: self,
            providers,
            default,
        })))
    }
}

impl RuntimeConfig {
    /// The configuration as written; editing a clone and sealing it again
    /// admits a new generation.
    pub fn config(&self) -> &Config {
        &self.0.config
    }

    /// The model catalog: every admitted model by `provider/model`, served by its
    /// provider built for `host`. Environment keys are read now; command credentials
    /// stay lazy until a request needs them.
    pub(crate) fn catalog(
        &self,
        host: &HostName,
    ) -> Result<IndexMap<ModelRef, ModelEntry>, ConfigError> {
        let mut models = IndexMap::new();
        for (name, settings) in &self.0.providers {
            let built = settings
                .build(name, host)
                .map_err(|error| ConfigError::Provider {
                    provider: name.clone(),
                    error,
                })?;
            for model in built {
                let entry = ModelEntry {
                    profile: model.profile,
                    provider: model.provider,
                };
                models.insert(ModelRef::new(name.clone(), model.name), entry);
            }
        }
        Ok(models)
    }

    /// Admit an external or persisted `provider/model` name against this
    /// configuration generation.
    pub fn select_model(&self, name: &ModelRef) -> Result<ConfiguredModel, ConfigError> {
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
    pub fn default_model(&self) -> ConfiguredModel {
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

    fn provider(&self) -> (&ProviderName, &AdmittedProvider) {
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

    #[test]
    fn admission_checks_all_catalog_members_before_selection_or_credentials() {
        let root = tempfile::tempdir().unwrap();
        let file_name = root.path().file_name().unwrap().to_string_lossy();
        let variable = format!("SKYHOOK_ABSENT_{file_name}");
        assert!(std::env::var_os(&variable).is_none());
        let keyed = format!("    api_key: {{env: {variable}}}\n");
        let raw = Config::from_yaml(&text("http://127.0.0.1:1/v1", &keyed, MODELS)).unwrap();
        let runtime = raw.into_runtime().unwrap();
        assert!(matches!(
            runtime.select_model(&name("vendor 任意/missing model")),
            Err(ConfigError::Model { .. })
        ));
        let selected = runtime.default_model();
        assert_eq!(selected.profile().model.as_str(), "external:model/version");
        use crate::provider::dialect::{BuildError, ValueError, ValueField, ValueProblem};
        use skyhook_worker::secret::ResolveError;
        let host = "test".parse().unwrap();
        let workspace = crate::agent::Root::Local(root.path().into());
        assert!(matches!(
            crate::agent::HarnessConfig::configured(&selected, workspace, root.path(), host),
            Err(ConfigError::Provider {
                error: BuildError::Value(ValueError {
                    field: ValueField::ApiKey,
                    problem: ValueProblem::Unreadable(ResolveError::NotSet),
                }),
                ..
            })
        ));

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
