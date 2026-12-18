//! Dialect-owned provider declarations, admission, and shared-resource construction.

use std::{
    fmt::Debug,
    path::PathBuf,
    sync::{Arc, OnceLock},
};

use indexmap::IndexMap;
use serde::{Serialize, Serializer};
use serde_json::{Map, Value};
use skyhook_base::decode::{Applies, Context, Decode, Field, Fields, Group, LeftOut, Node, Record};

use super::{
    self as dialect, AdmissionError, BuildError, Common, Connection, Dialect, DialectConfig,
    DialectError, Login, ModelError, ModelSpec, Request, RequestPatch, RequestSettings, Unset,
    Wire, anthropic, codex, compatible, litellm, models::CODEC, openai, openrouter,
};
use crate::config::object;
use crate::provider::{
    ModelEntry, Provider, ProviderContext,
    dialect::{LoginCommand, LoginStore},
    http::HttpProvider,
    settings::{Empty, MissingSetting, Patch, Setting, Settings},
};
use skyhook_display::identity::HostName;
use skyhook_display::provider::CodecName;
use skyhook_display::provider::{
    ProviderError,
    ProviderErrorKind::Authentication,
    model::{ModelName, ModelProfile, ModelRef, ProviderName},
    protocol::ContextId,
};

/// Where an entry's credentials come from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum KeySource {
    /// Its `api_key`, if it names one.
    ApiKey,
    /// The host's `auth` commands, which leave no room for an `api_key`.
    Login,
}

/// Where a source of credentials applies: under the dialects whose entries take it.
impl From<KeySource> for Applies {
    fn from(source: KeySource) -> Self {
        let taking = ProviderSettings::dialects().filter(|(_, key, _)| *key == source);
        Self {
            key: "dialect".into(),
            values: Vec::from_iter(taking.map(|(dialect, ..)| dialect.as_str().into())),
            null: None,
        }
    }
}

/// Provider-only options own connection rules and authentication.
pub(crate) trait ProviderOptions:
    Settings + Clone + Debug + Serialize + Decode + Fields
{
    const KEY: KeySource = KeySource::ApiKey;

    /// The credentials the host's `auth` commands manage for the entry `command`
    /// names, where the key comes from a login.
    fn login(
        &self,
        _command: LoginCommand,
        _connection: &Connection,
    ) -> Result<Option<Login>, ProviderError> {
        Ok(None)
    }
}

impl ProviderOptions for Empty {}

/// An entry of the dialect whose settings are `C`, with its provider options `O`.
#[derive(Clone, Debug, Decode)]
#[decode(
    bound = "C: Settings + DialectConfig, O: ProviderOptions",
    describe = "Self::narrowed"
)]
pub struct ProviderModels<C: Settings, O> {
    #[decode(flatten, group = "Connection")]
    pub options: O,
    #[decode(flatten)]
    pub defaults: RequestSettings<C::Patch>,
    #[decode(
        default,
        label = "Models",
        key_label = "Display name",
        called = "model",
        group = "Models"
    )]
    pub models: IndexMap<ModelName, ModelSpec<C::Patch>>,
}

impl<C: Settings, O> ProviderModels<C, O> {
    /// The fields as they hold under the dialect's codecs.
    fn narrowed(record: &mut Record)
    where
        C: DialectConfig,
    {
        let codecs = Vec::from_iter(C::CODECS.iter().map(|codec| codec.as_str()));
        let withheld = Vec::from_iter(C::WITHHELD.iter().map(|setting| setting.as_str()));
        record.narrow(CODEC, &codecs, &withheld);
    }

    fn fields(&self) -> Map<String, Value>
    where
        O: Serialize,
    {
        let mut fields = object(&self.options);
        fields.extend(self.defaults.fields());
        fields.insert("models".into(), serde_json::to_value(&self.models).unwrap());
        fields
    }

    fn admit(
        &self,
        dialect: Dialect,
        common: &Common,
        home: &ConfigHome,
    ) -> Result<AdmittedEntry<O>, AdmissionError>
    where
        C: DialectConfig,
        O: ProviderOptions,
    {
        if O::KEY == KeySource::Login && common.api_key.is_some() {
            return Err(DialectError::ManagedLogin { dialect }.into());
        }
        let connection = common.admit(C::base_url())?;
        if let Some(setting) = self.defaults.request.foreign(C::CODECS, C::WITHHELD) {
            return Err(AdmissionError::Inapplicable { setting, dialect });
        }
        // The dialect's only codec, if it has one, is the default beneath the entry's.
        let only = match C::CODECS {
            &[codec] => Setting::Set(codec),
            _ => Setting::Inherit,
        };
        let defaults = RequestPatch {
            codec: only.overlay(&self.defaults.request.codec),
            ..self.defaults.request.clone()
        };
        // A model inherits only what its codec carries, and may set only that itself.
        let admit = |model: &ModelSpec<C::Patch>| -> Result<AdmittedModel, ModelError> {
            let own = &model.settings.request;
            let codec = defaults.codec.overlay(&own.codec).required("codec")?;
            if !C::CODECS.contains(&codec) {
                return Err(DialectError::UnsupportedCodec { dialect, codec }.into());
            }
            if let Some(setting) = own.foreign(&[codec], C::WITHHELD) {
                return Err(ModelError::Inapplicable { setting, codec });
            }
            let request = Request::resolve(&defaults.carried(codec, C::WITHHELD).overlay(own))?;
            let settings = C::resolve(&self.defaults.dialect.overlay(&model.settings.dialect))?;
            let wire = request.apply(settings.admit(request.codec));
            model.validate(&wire)?;
            Ok(AdmittedModel {
                profile: model.profile.clone(),
                wire,
            })
        };
        let (mut models, mut unset, mut refused) = (IndexMap::new(), Vec::<Unset>::new(), None);
        for (name, model) in &self.models {
            match admit(model) {
                Ok(admitted) => {
                    models.insert(name.clone(), admitted);
                }
                // Settings no model sets are the entry's to set, for every model at once.
                Err(ModelError::Settings(MissingSetting { name: setting })) => {
                    match unset.iter_mut().find(|unset| unset.setting == setting) {
                        Some(unset) => unset.models.push(name.clone()),
                        None => unset.push(Unset {
                            setting,
                            models: vec![name.clone()],
                        }),
                    }
                }
                Err(error) => {
                    let model = name.clone();
                    refused = refused.or(Some(AdmissionError::Model { model, error }));
                }
            }
        }
        if !unset.is_empty() {
            return Err(AdmissionError::Unset(unset));
        }
        if let Some(refused) = refused {
            return Err(refused);
        }
        Ok(AdmittedEntry {
            connection,
            models,
            options: self.options.clone(),
            home: home.clone(),
        })
    }
}

macro_rules! providers {
    ($($variant:ident => $module:ident, $label:literal),+ $(,)?) => {
        /// Each variant binds defaults, models, and provider options to one dialect.
        #[derive(Clone, Debug, Decode)]
        #[decode(tag = "dialect", rename_all = "snake_case", label = "Service")]
        pub enum ProviderSettings {
            $(#[decode(label = $label)] $variant(ProviderModels<$module::Config, $module::Options>)),+
        }

        impl ProviderSettings {
            /// Each dialect, where its entries' credentials come from, and what its
            /// `base_url` means to it.
            fn dialects() -> impl Iterator<Item = (Dialect, KeySource, dialect::BaseUrl)> {
                [$((
                    Dialect::$variant,
                    <$module::Options as ProviderOptions>::KEY,
                    <$module::Config as DialectConfig>::base_url(),
                )),+].into_iter()
            }

            pub fn dialect(&self) -> Dialect {
                match self { $(Self::$variant(_) => Dialect::$variant),+ }
            }

            /// The model `name` and where it is declared among the entry's models.
            pub(crate) fn model_profile(&self, name: &ModelName) -> Option<(usize, &ModelProfile)> {
                match self {
                    $(Self::$variant(entry) => entry.models.get_full(name).map(|(index, _, model)| (index, &model.profile))),+
                }
            }


            pub(crate) fn model_profiles(&self) -> Box<dyn Iterator<Item = (&ModelName, &ModelProfile)> + '_> {
                match self {
                    $(Self::$variant(entry) => Box::new(entry.models.iter().map(|(name, model)| (name, &model.profile)))),+
                }
            }

            fn fields(&self) -> Map<String, Value> {
                match self { $(Self::$variant(entry) => entry.fields()),+ }
            }

            fn admit(&self, common: &Common, home: &ConfigHome) -> Result<AdmittedProvider, AdmissionError> {
                Ok(match self {
                    $(Self::$variant(entry) => {
                        AdmittedProvider::$variant(entry.admit(Dialect::$variant, common, home)?)
                    }),+
                })
            }
        }

        pub(crate) enum AdmittedProvider {
            $($variant(AdmittedEntry<$module::Options>)),+
        }

        impl AdmittedProvider {
            pub(crate) fn models(&self) -> &IndexMap<ModelName, AdmittedModel> {
                match self { $(Self::$variant(entry) => &entry.models),+ }
            }

            fn connection(&self) -> &Connection {
                match self { $(Self::$variant(entry) => &entry.connection),+ }
            }

            pub(crate) fn login(&self, name: &ProviderName, program: &HostName) -> Result<Option<Login>, ProviderError> {
                match self { $(Self::$variant(entry) => entry.options.login(entry.login_command(name, program), &entry.connection)),+ }
            }
        }

    };
}

providers! {
    Compatible => compatible, "Compatible",
    Openai => openai, "OpenAI",
    Anthropic => anthropic, "Anthropic",
    Codex => codex, "Codex",
    Litellm => litellm, "LiteLLM",
    Openrouter => openrouter, "OpenRouter",
}

/// Where an entry was defined, and so where the logins of its provider are kept.
#[derive(Clone, Default)]
pub enum ConfigHome {
    /// A document read from no file: a login has nowhere to be kept.
    #[default]
    Unfiled,
    /// A file: its logins are kept in `credentials/` beside it.
    File(PathBuf),
    Store(Arc<dyn LoginStore>),
}

impl PartialEq for ConfigHome {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Unfiled, Self::Unfiled) => true,
            (Self::File(file), Self::File(other)) => file == other,
            (Self::Store(store), Self::Store(other)) => Arc::ptr_eq(store, other),
            _ => false,
        }
    }
}

impl Eq for ConfigHome {}

impl Debug for ConfigHome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unfiled => f.write_str("Unfiled"),
            Self::File(file) => f.debug_tuple("File").field(file).finish(),
            Self::Store(_) => f.write_str("Store"),
        }
    }
}

impl ConfigHome {
    /// Whether the host follows the logins kept here ([`LoginStore::followed`]).
    pub(crate) fn followed(&self) -> bool {
        matches!(self, Self::Store(store) if store.followed())
    }

    pub(crate) fn logins(&self) -> Result<Arc<dyn LoginStore>, ProviderError> {
        match self {
            Self::Unfiled => Err(Authentication
                .error("A provider entry defined in no file has nowhere to keep a login")),
            Self::File(file) => {
                let directory = file.parent().unwrap_or(file).join("credentials");
                Ok(Arc::new(super::logins::Directory(directory)))
            }
            Self::Store(store) => Ok(store.clone()),
        }
    }
}

/// Mutable declarations; model inheritance is resolved only on admission, which
/// decoding runs to refuse the entry where it is written.
#[derive(Clone, Debug, Decode)]
#[decode(
    check = "RawProviderConfig::admitted",
    describe = "RawProviderConfig::described"
)]
pub struct RawProviderConfig {
    #[decode(flatten, group = "Connection")]
    pub common: Common,
    #[decode(flatten)]
    pub settings: ProviderSettings,
    /// The file that defines the entry.
    #[decode(skip)]
    pub home: ConfigHome,
    #[decode(skip)]
    pub layer: skyhook_base::decode::Layer,
}

impl Serialize for RawProviderConfig {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut fields = object(&self.common);
        fields.insert(
            "dialect".into(),
            serde_json::to_value(self.settings.dialect()).unwrap(),
        );
        fields.extend(self.settings.fields());
        fields.serialize(serializer)
    }
}

impl RawProviderConfig {
    pub(crate) fn admit(&self) -> Result<AdmittedProvider, AdmissionError> {
        self.settings.admit(&self.common, &self.home)
    }

    /// Whether its credentials come from a login its host keeps, which it is signed in to.
    pub fn signs_in(&self) -> bool {
        let dialect = self.settings.dialect();
        let mut dialects = ProviderSettings::dialects();
        dialects.any(|(held, key, _)| held == dialect && key == KeySource::Login)
    }

    /// Each dialect's `base_url`: the dialect's own service where it has one, required
    /// where it has none. An entry's settings belong with its models, then with how it is
    /// reached (its dialect among them, its headers and time-outs within), then with what
    /// it requests, where it places values, and how a router routes it.
    fn described(record: &mut Record) {
        let group = |label: &str, within: Option<&str>| Group {
            label: label.into(),
            within: within.map(str::to_owned),
        };
        record.groups = vec![
            group("Models", None),
            group("Connection", None),
            group("Headers", Some("Connection")),
            group("Timeouts", Some("Connection")),
            group("Requests", None),
            group("Placements", None),
            group("Routing", None),
        ];
        let base_url = record.take("base_url");
        let tag = record
            .tag
            .as_mut()
            .expect("an entry is tagged by its dialect");
        tag.group = Some("Connection".into());
        for variant in &mut tag.variants {
            let dialect = ProviderSettings::dialects().find(|(d, ..)| d.as_str() == variant.name);
            let (.., root) = dialect.expect("each variant is a dialect");
            let left_out = match root {
                dialect::BaseUrl::Required => LeftOut::Refused,
                dialect::BaseUrl::Default(url) => LeftOut::Default(url.into()),
            };
            let base_url = Field {
                left_out,
                ..base_url.clone()
            };
            variant.record.fields.insert(0, base_url);
        }
    }

    fn admitted(&mut self, node: &Node, cx: &mut Context) {
        self.layer = node.at.layer;
        if let Some(file) = &node.at.file {
            self.home = ConfigHome::File(file.to_path_buf());
        }
        let refusals = self.admit().err().map(|error| error.refusals());
        for (path, message) in refusals.into_iter().flatten() {
            cx.error_within(node, path, message);
        }
    }
}

pub(crate) struct AdmittedEntry<O> {
    connection: Connection,
    models: IndexMap<ModelName, AdmittedModel>,
    options: O,
    home: ConfigHome,
}

pub(crate) struct AdmittedModel {
    profile: ModelProfile,
    wire: Wire,
}

impl AdmittedModel {
    pub(crate) fn profile(&self) -> &ModelProfile {
        &self.profile
    }

    pub(crate) fn codec(&self) -> CodecName {
        self.wire.codec.name()
    }
}

impl<O: ProviderOptions> AdmittedEntry<O> {
    fn login_command(&self, name: &ProviderName, program: &HostName) -> LoginCommand {
        LoginCommand {
            program: program.clone(),
            provider: name.clone(),
            home: self.home.clone(),
        }
    }
}

impl AdmittedProvider {
    /// The API root: the entry's, else the dialect's own.
    pub(crate) fn root(&self) -> &str {
        self.connection().root.as_str().trim_end_matches('/')
    }

    pub(crate) fn serve(
        self: &Arc<Self>,
        name: &ProviderName,
        host: &HostName,
    ) -> impl Iterator<Item = (ModelRef, ModelEntry)> {
        let instance = Arc::new(Instance {
            settings: self.clone(),
            name: name.clone(),
            host: host.clone(),
            built: OnceLock::new(),
        });
        self.models()
            .iter()
            .enumerate()
            .map(move |(index, (model, settings))| {
                let id = ModelRef::new(name.clone(), model.clone());
                let entry = ModelEntry {
                    profile: settings.profile.clone(),
                    provider: Arc::new(Model {
                        instance: instance.clone(),
                        index,
                    }),
                };
                (id, entry)
            })
    }

    /// Build in declaration order, the indices the harness's models hold.
    fn build(&self, name: &ProviderName, host: &HostName) -> Result<Vec<HttpProvider>, BuildError> {
        let mut resources = dialect::Resources::default();
        let authentication = self.login(name, host)?.map(Login::into_headers);
        let connection = self.connection();
        self.models()
            .values()
            .map(|admitted| {
                let wire = admitted.wire.clone();
                let credentials = authentication
                    .clone()
                    .unwrap_or_else(|| connection.credentials(wire.key));
                dialect::build(name, wire, connection, credentials, &mut resources)
            })
            .collect()
    }
}

/// One build per harness and provider, so all its models share credentials and
/// connections, and a failed build affects only conversations on this provider.
struct Instance {
    settings: Arc<AdmittedProvider>,
    name: ProviderName,
    host: HostName,
    built: OnceLock<Result<Vec<HttpProvider>, ProviderError>>,
}

struct Model {
    instance: Arc<Instance>,
    index: usize,
}

impl Provider for Model {
    fn open_context(&self, id: ContextId) -> Result<Box<dyn ProviderContext>, ProviderError> {
        let instance = &self.instance;
        let built = instance.built.get_or_init(|| {
            instance
                .settings
                .build(&instance.name, &instance.host)
                .map_err(|error| error.for_provider(&instance.name))
        });
        let models = built.as_ref().map_err(Clone::clone)?;
        models[self.index].open_context(id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::Config,
        provider::{dialect::compatible, settings::Setting},
    };
    use skyhook_display::provider::CodecName;
    use skyhook_media::ImageLimits;

    const LOCAL: &str = r#"
providers:
  local:
    dialect: compatible
    codec: chat_completions
    base_url: http://127.0.0.1:11434/v1
    models:
      local:
        model: local-model
        max_context: 4096
        max_output: 512
"#;

    fn with(text: &str, extra: &str) -> String {
        text.replace("    models:", &format!("{extra}\n    models:"))
    }

    fn admits(text: &str) -> bool {
        skyhook_config::yaml::parse::<RawProviderConfig>(text)
            .ok()
            .and_then(|entry| entry.admit().ok())
            .is_some()
    }

    fn error(text: &str) -> String {
        Config::from_yaml(text).unwrap_err().to_string()
    }

    struct BuiltModel {
        profile: ModelProfile,
        provider: HttpProvider,
    }

    /// Every model of the `local` entry, built as a harness builds them.
    fn build(text: &str) -> Vec<BuiltModel> {
        let config = Config::from_yaml(text).unwrap();
        let admitted = config.providers["local"].admit().unwrap();
        let built = admitted
            .build(&"local".parse().unwrap(), &"skyhook".parse().unwrap())
            .unwrap();
        admitted
            .models()
            .values()
            .zip(built)
            .map(|(model, provider)| BuiltModel {
                profile: model.profile.clone(),
                provider,
            })
            .collect()
    }

    #[test]
    fn entries_are_dialect_tagged_and_dump_with_resolved_defaults() {
        let config = Config::from_yaml(LOCAL).unwrap();
        let entry = &config.providers["local"];
        let ProviderSettings::Compatible(models) = &entry.settings else {
            panic!("compatible fixture");
        };
        assert_eq!(
            (entry.settings.dialect(), &models.defaults.request.codec),
            (
                Dialect::Compatible,
                &Setting::Set(CodecName::ChatCompletions)
            )
        );
        let dumped = config.to_yaml().unwrap();
        for resolved in [
            "dialect: compatible",
            "codec: chat_completions",
            "startup_timeout_secs: 600",
            "read_idle_timeout_secs: 600",
        ] {
            assert!(dumped.contains(resolved), "{dumped}");
        }
        let reparsed = Config::from_yaml(&dumped).unwrap();
        assert_eq!(
            serde_json::to_value(&reparsed.providers["local"]).unwrap(),
            serde_json::to_value(&config.providers["local"]).unwrap()
        );
        // An omitted setting is not materialized by the dump.
        let openai = LOCAL.replace("dialect: compatible", "dialect: openai");
        let dumped = Config::from_yaml(&openai).unwrap().to_yaml().unwrap();
        assert!(!dumped.contains("reasoning_summary"), "{dumped}");
    }

    #[test]
    fn edits_are_admitted_when_the_runtime_is_sealed() {
        let mut config = Config::from_yaml(LOCAL).unwrap();
        let entry = config.providers.get_index_mut(0).unwrap().1;
        let ProviderSettings::Compatible(models) = &mut entry.settings else {
            panic!("compatible fixture");
        };
        models.defaults.request.codec = Setting::Set(CodecName::Messages);
        assert_eq!(
            entry.admit().unwrap().models()["local"].wire.codec.name(),
            CodecName::Messages
        );
        let base_url = entry.common.base_url.replace("relative".into());
        assert!(matches!(entry.admit(), Err(AdmissionError::Endpoint(_))));
        entry.common.base_url = base_url;
        entry.common.headers.insert(
            "bad header".into(),
            skyhook_worker::secret::Credential::Literal("x".into()),
        );
        let error = config.into_runtime().err().unwrap().to_string();
        assert!(
            error.contains("`providers.local.headers.bad header`: `bad header` is not"),
            "{error}"
        );
    }

    /// An entry and each model are read as several declarations; an unknown key
    /// is refused with every key the mapping takes, whichever declaration owns it.
    #[test]
    fn unknown_keys_are_refused_with_every_key_their_mapping_takes() {
        let codex = "providers:\n  local:\n    dialect: codex\n    models:";
        for (text, refused, offered) in [
            (
                with(LOCAL, "    api_kye: x"),
                "`providers.local.api_kye`: unknown field `api_kye`,",
                &[
                    "base_url",
                    "api_key",
                    "dialect",
                    "models",
                    "codec",
                    "state_role",
                ][..],
            ),
            (
                LOCAL.replace("max_output: 512", "max_output: 512\n        max_ouput: 3"),
                "`providers.local.models.local.max_ouput`: unknown field `max_ouput`,",
                &["model", "max_output", "codec", "image_limits", "state_role"],
            ),
            (
                format!(
                    "{codex}\n      m: {{model: x, max_context: 2, max_output: 1}}\n    authurl: x"
                ),
                "`providers.local.authurl`: unknown field `authurl`,",
                &["auth_url", "base_url", "codec"],
            ),
        ] {
            let error = error(&text);
            let (located, keys) = error.split_once(" expected one of ").unwrap();
            assert!(located.ends_with(refused), "{error}");
            let keys = Vec::from_iter(keys.split(", ").map(|key| key.trim_matches('`')));
            for key in offered {
                assert!(keys.contains(key), "{key} missing from {error}");
            }
        }
    }

    #[test]
    fn every_missing_field_is_named_at_once() {
        let profile = "        max_context: 4096\n        max_output: 512\n";
        assert_eq!(
            error(&LOCAL.replace(profile, "")),
            "invalid configuration:\n9:9: `providers.local.models.local`: missing required \
             fields `max_context`, `max_output`"
        );
        assert_eq!(
            error(&LOCAL.replace("    dialect: compatible\n", "")),
            "invalid configuration:\n4:5: `providers.local`: missing required field `dialect`"
        );
        // A setting no model sets is the entry's, refused once for every model needing it.
        let models = "      a: {model: a, max_context: 2, max_output: 1}\n      \
                      b: {model: b, max_context: 2, max_output: 1, codec: messages}\n      \
                      c: {model: c, max_context: 2, max_output: 1}\n";
        let text = LOCAL.replace("    codec: chat_completions\n", "").replace(
            "      local:\n        model: local-model\n        max_context: 4096\n        \
             max_output: 512\n",
            models,
        );
        assert_eq!(
            error(&text),
            "invalid configuration:\n4:5: `providers.local`: missing required setting `codec` \
             (needed by models `a`, `c`); set it here or on each model"
        );
    }

    #[test]
    fn refusals_name_the_entry_and_field() {
        for (field, expected) in [
            (
                "    headers: {x-title: \"a\\nb\"}\n",
                "`providers.local.headers.x-title`: its credential is not a valid header value",
            ),
            (
                "    headers: {x-count: 1}\n",
                "`providers.local.headers.x-count`",
            ),
            (
                "    headers: {X-Title: a, x-title: b}\n",
                "`providers.local.headers.x-title`: `x-title` is named twice",
            ),
        ] {
            let refused = error(&with(LOCAL, field.trim_end()));
            assert!(refused.contains(expected), "{field}: {refused}");
        }
        for (text, path) in [
            (
                LOCAL.replace("max_context: 4096", "max_context: large"),
                "`providers.local.models.local.max_context`: ",
            ),
            (
                LOCAL.replace("dialect: compatible", "dialect: openia"),
                "`providers.local.dialect`: ",
            ),
            (
                LOCAL.replace("codec: chat_completions", "codec: chat"),
                "`providers.local.codec`: ",
            ),
        ] {
            let located = error(&text);
            assert!(located.contains(path), "{located}");
        }
        // Admission checks a model's limits.
        let limits = "max_context: 4096\n        max_output: 512";
        let refused = error(&LOCAL.replace(limits, "max_context: 4096\n        max_output: 4096"));
        assert!(
            refused.contains("providers.local") && refused.contains("max_output must be smaller"),
            "{refused}"
        );
        // A model's reasoning level is one its conventions accept.
        let adaptive = LOCAL
            .replace("dialect: compatible", "dialect: openai")
            .replace("codec: chat_completions", "codec: responses")
            .replace(
                "max_output: 512",
                "max_output: 512\n        reasoning: adaptive",
            );
        let refused = error(&adaptive);
        assert!(
            refused.contains(
                "`providers.local.models.local.reasoning`: reasoning `adaptive` is not one of"
            ),
            "{refused}"
        );
        build(&adaptive.replace("adaptive", "high"));
    }

    #[test]
    fn entries_name_a_known_dialect_and_codec_and_an_endpoint_it_needs() {
        let root = "base_url: https://example.com/v1";
        let model =
            "models:\n  test:\n    model: fixture\n    max_context: 4096\n    max_output: 512";
        for text in [
            format!("codec: responses\n{root}"),
            format!("dialect: openai\n{root}"),
            format!("dialect: unknown\ncodec: messages\n{root}"),
            format!("dialect: compatible\ncodec: completions\n{root}"),
            // Only a dialect with its own service has a default root.
            "dialect: compatible\ncodec: responses".to_owned(),
        ] {
            assert!(!admits(&format!("{text}\n{model}")), "{text}");
        }
        for text in [
            format!("dialect: openai\ncodec: responses\n{root}"),
            "dialect: openai\ncodec: responses".to_owned(),
            "dialect: anthropic\ncodec: messages".to_owned(),
            "dialect: openrouter\ncodec: chat_completions".to_owned(),
        ] {
            assert!(admits(&format!("{text}\n{model}")), "{text}");
        }
    }

    /// A dialect that speaks one codec gives it to every model that names none, and
    /// refuses any other; a dialect that speaks several refuses one it does not.
    #[test]
    fn a_single_codec_dialect_takes_its_codec_and_refuses_another() {
        let entry = |dialect: &str, model: &str| {
            format!(
                "providers:\n  p:\n    dialect: {dialect}\n    models:\n      m: {{model: m, max_context: 4096, max_output: 512{model}}}\n"
            )
        };
        for (dialect, codec) in [
            ("anthropic", CodecName::Messages),
            ("codex", CodecName::Responses),
        ] {
            let config = Config::from_yaml(&entry(dialect, "")).unwrap();
            let admitted = config.providers["p"].admit().unwrap();
            assert_eq!(admitted.models()["m"].codec(), codec, "{dialect}");
        }
        for (dialect, codec) in [("anthropic", "responses"), ("openai", "messages")] {
            let refused = error(&entry(dialect, &format!(", codec: {codec}")));
            let expected =
                format!("`providers.p.models.m.codec`: dialect {dialect} does not speak {codec}");
            assert!(refused.contains(&expected), "{refused}");
        }
    }

    /// Each dialect's entry and its models are described by the fields they read, each
    /// labelled, in the states its kind of setting takes, and applying where the
    /// dialect's codecs carry it; `base_url` is the dialect's, a reasoning effort applies
    /// where a codec accepts it, and a dialect that speaks one codec takes it.
    #[test]
    fn the_provider_description_lists_each_dialects_fields_and_where_they_apply() {
        use skyhook_base::decode::{Applies, LeftOut, Reach, Record, Shape};
        let Shape::Record(entry) = RawProviderConfig::describe(Reach::Process) else {
            panic!("an entry is described as a record");
        };
        let keys = |record: &Record| Vec::from_iter(record.fields.iter().map(|f| f.key.clone()));
        let field = |record: &Record, key: &str| {
            let field = record.fields.iter().find(|field| field.key == key);
            field.unwrap_or_else(|| panic!("{key}")).clone()
        };
        let states = |record: &Record, key: &str| {
            let field = field(record, key);
            (field.left_out, field.null)
        };
        let common = ["api_key", "headers", "startup_timeout_secs"];
        let common = [&common[..], &["read_idle_timeout_secs"]].concat();
        assert_eq!(keys(&entry), common);
        let keyed = ["compatible", "openai", "anthropic", "litellm", "openrouter"];
        let keyed = Vec::from_iter(keyed.map(String::from));
        let api_key = field(&entry, "api_key").applies.unwrap();
        assert_eq!((api_key.key.as_str(), api_key.values), ("dialect", keyed));
        let placements = ["output_limit", "reasoning_effort", "reasoning_replay"];
        let placements = [&placements[..], &["tool_stream", "cache_key", "user_id"]].concat();
        let request = [
            "codec",
            "service_tier",
            "reasoning_summary",
            "access_programs",
        ];
        let request = [
            &placements[..],
            &request,
            &["explicit_caching", "image_limits"],
        ];
        let request = request.concat();
        let profile = ["model", "reasoning", "max_context", "max_output"];
        let profile = [&profile[..], &["supports_images", "state_mode"]].concat();
        let tag = entry.tag.unwrap();
        let labels = tag
            .variants
            .iter()
            .map(|v| (&*v.name, v.label.as_deref().unwrap()));
        let services = [
            ("compatible", "Compatible"),
            ("openai", "OpenAI"),
            ("anthropic", "Anthropic"),
            ("codex", "Codex"),
            ("litellm", "LiteLLM"),
            ("openrouter", "OpenRouter"),
        ];
        assert_eq!(Vec::from_iter(labels), services);
        assert_eq!(
            (&*tag.key, tag.label.as_deref()),
            ("dialect", Some("Service"))
        );
        let mut dialects = Vec::new();
        for variant in &tag.variants {
            let responses = ["reasoning_summary", "access_programs"];
            let chat = ["explicit_caching", "reasoning_replay", "tool_stream"];
            let (options, left_out, own): (&[&str], &[&str], &[&str]) = match &*variant.name {
                "compatible" => (&[], &[], &["state_role"]),
                "openai" => (&[], &[], &["organization", "project"]),
                "anthropic" => (
                    &[],
                    &[&responses[..], &chat].concat(),
                    &["workspace_id", "cache_ttl", "state_role"],
                ),
                "codex" => (&["auth_url"], &chat, &[]),
                "litellm" => (&[], &[], &["upstream", "tags", "state_role"]),
                "openrouter" => (&[], &[], &["routing", "cache_ttl", "state_role"]),
                other => panic!("{other}"),
            };
            let carried = request.iter().filter(|key| !left_out.contains(key));
            let request = Vec::from_iter(carried.chain(own).copied());
            let entry = [&["base_url"], options, &request, &["models"]].concat();
            assert_eq!(keys(&variant.record), entry, "{}", variant.name);
            let Shape::Map {
                key, value, called, ..
            } = field(&variant.record, "models").shape
            else {
                panic!("models are a mapping");
            };
            assert_eq!(called.as_deref(), Some("model"));
            let Shape::Record(model) = *value else {
                panic!("a model is a record");
            };
            assert_eq!(key.as_deref(), Some("Display name"));
            let expected = [&profile[..], &request].concat();
            assert_eq!(keys(&model), expected, "{}", variant.name);
            for record in [&variant.record, &model] {
                let mut unlabelled = Vec::new();
                unlabelled_in(record, &mut unlabelled);
                assert_eq!(unlabelled, Vec::<String>::new(), "{}", variant.name);
            }
            dialects.push((variant.record.clone(), model));
        }
        let (compatible, model) = (&dialects[0].0, &dialects[0].1);
        assert_eq!(
            field(compatible, "base_url").group.as_deref(),
            Some("Connection")
        );
        assert_eq!(
            field(compatible, "output_limit").group.as_deref(),
            Some("Placements")
        );
        assert_eq!(field(model, "model").group.as_deref(), Some("Model"));
        assert_eq!(field(model, "codec").group.as_deref(), Some("Connection"));
        // A model is a row of its provider's table, whose other settings fall back to the
        // provider's.
        assert_eq!(model.columns.first().map(String::as_str), Some("model"));
        assert_eq!(model.inherits.as_deref(), Some("Provider"));
        let openai = LeftOut::Default("https://api.openai.com/v1".into());
        assert_eq!(states(compatible, "base_url"), (LeftOut::Refused, false));
        assert_eq!(states(&dialects[1].0, "base_url"), (openai, false));
        assert_eq!(
            states(&dialects[4].0, "base_url"),
            (LeftOut::Refused, false)
        );
        // One setting of each kind: required, defaulted, nullable, optional, a list and an
        // object; a profile's optional value, whose null is leaving it out.
        assert_eq!(states(compatible, "codec"), (LeftOut::Elsewhere, false));
        assert_eq!(states(model, "codec"), (LeftOut::Elsewhere, false));
        assert_eq!(
            states(&dialects[4].0, "upstream"),
            (LeftOut::Elsewhere, false)
        );
        assert_eq!(states(compatible, "service_tier"), (LeftOut::Allowed, true));
        assert_eq!(
            states(compatible, "reasoning_summary"),
            (LeftOut::Allowed, true)
        );
        assert_eq!(states(compatible, "state_role"), (LeftOut::Allowed, false));
        assert_eq!(states(&dialects[4].0, "tags"), (LeftOut::Allowed, false));
        assert_eq!(states(compatible, "image_limits"), (LeftOut::Allowed, true));
        assert_eq!(states(model, "reasoning"), (LeftOut::Allowed, false));
        let tags = Shape::List {
            item: Box::new(Shape::Text),
            empty: true,
        };
        assert_eq!(field(&dialects[4].0, "tags").shape, tags);
        assert!(matches!(
            field(compatible, "image_limits").shape,
            Shape::Record(_)
        ));
        let codec = |dialect: usize, key: &str| field(&dialects[dialect].0, key).applies;
        let applies = |values: &[&str], null: Option<&[&str]>| {
            let names = |values: &[&str]| Vec::from_iter(values.iter().map(|&v| v.into()));
            Some(Applies {
                key: "codec".into(),
                values: names(values),
                null: null.map(names),
            })
        };
        let all = ["chat_completions", "responses", "messages"];
        assert_eq!(codec(0, "reasoning_summary"), applies(&["responses"], None));
        assert_eq!(codec(0, "access_programs"), applies(&["responses"], None));
        assert_eq!(codec(0, "explicit_caching"), applies(&all[..2], None));
        assert_eq!(codec(0, "tool_stream"), applies(&all[..1], None));
        assert_eq!(codec(0, "output_limit"), applies(&all, Some(&all[..2])));
        assert_eq!(codec(1, "explicit_caching"), None);
        assert_eq!(codec(1, "output_limit"), None);
        assert_eq!(codec(3, "reasoning_summary"), None);
        // Messages carries no null of the output limit.
        let anthropic = &dialects[2].0;
        assert_eq!(codec(2, "output_limit"), None);
        assert_eq!(states(anthropic, "output_limit"), (LeftOut::Allowed, false));
        for (dialect, codec) in [(2, "messages"), (3, "responses")] {
            let only = field(&dialects[dialect].1, "codec");
            assert_eq!(only.left_out, LeftOut::Default(codec.into()));
        }
        let efforts = |model: &Record| {
            let Shape::Enum(names) = field(model, "reasoning").shape else {
                panic!("efforts are names");
            };
            Vec::from_iter(names.into_iter().map(|named| (named.name, named.applies)))
        };
        let (chat, messages) = (applies(&all[..2], None), applies(&all[2..], None));
        let compatible = [
            "none", "off", "minimal", "low", "medium", "high", "xhigh", "max",
        ];
        let wheres = [
            chat.clone(),
            messages.clone(),
            chat,
            None,
            None,
            None,
            None,
            None,
        ];
        let compatible = compatible.iter().map(|name| name.to_string()).zip(wheres);
        let adaptive = ("adaptive".to_owned(), messages);
        let expected = Vec::from_iter(compatible.chain([adaptive]));
        assert_eq!(efforts(&dialects[0].1), expected);
        let anthropic = Vec::from_iter(efforts(&dialects[2].1).into_iter().map(|(name, _)| name));
        assert_eq!(
            anthropic,
            ["off", "low", "medium", "high", "xhigh", "max", "adaptive"]
        );
    }

    /// The keys of the fields within `record`, its own and its nested records', that have
    /// no label.
    fn unlabelled_in(record: &skyhook_base::decode::Record, found: &mut Vec<String>) {
        use skyhook_base::decode::Shape;
        for field in &record.fields {
            if field.label.is_none() {
                found.push(field.key.clone());
            }
            let mut shape = &field.shape;
            while let Shape::Map { value: inner, .. } | Shape::List { item: inner, .. } = shape {
                shape = inner;
            }
            if let Shape::Record(inner) = shape {
                unlabelled_in(inner, found);
            }
        }
    }

    /// A model inherits only the choices its codec carries. Its own value of each
    /// codec-bound setting changes what a codec that carries it sends and is refused
    /// by every other, an empty value too, so none is admitted and left unsent; its own
    /// null is refused only where the codec carries the setting's values but not its null.
    #[tokio::test]
    async fn a_model_inherits_only_what_its_codec_carries() {
        use super::super::CodecSetting;
        use crate::provider::dialect::tests::{ROOT, request};
        let text = format!(
            "providers:\n  local:\n    dialect: openrouter\n    base_url: {ROOT}\n    \
             explicit_caching: true\n    reasoning_summary: detailed\n    output_limit: null\n    \
             models:\n      responses: {{model: r, codec: responses, max_context: 4096, max_output: 512}}\n      \
             messages: {{model: m, codec: messages, max_context: 4096, max_output: 512}}\n"
        );
        let built = build(&text);
        let [responses, messages] = &built[..] else {
            panic!("two models")
        };
        let responses = responses.provider.sent(request()).await.unwrap().body;
        assert_eq!(responses["reasoning"]["summary"], "detailed");
        assert_eq!(responses["prompt_cache_options"]["mode"], "explicit");
        assert!(responses.get("max_output_tokens").is_none(), "{responses}");
        let messages = messages.provider.sent(request()).await.unwrap().body;
        assert_eq!(messages["max_tokens"], 16);
        assert!(messages.get("reasoning").is_none(), "{messages}");

        let model = |codec: CodecName, own: &str| {
            format!(
                "providers:\n  local:\n    dialect: compatible\n    base_url: {ROOT}\n    models:\n      \
                 local: {{model: m, codec: {codec}, max_context: 4096, max_output: 512{own}}}\n"
            )
        };
        for setting in CodecSetting::ALL {
            let key = setting.as_str();
            let value = match setting {
                CodecSetting::ReasoningSummary => "concise",
                CodecSetting::AccessPrograms => "{cyber: standard}",
                CodecSetting::ExplicitCaching => "true",
                CodecSetting::OutputLimit => "limit_field",
                CodecSetting::ReasoningReplay => "replay_field",
                CodecSetting::ToolStream => "stream_field",
            };
            let carriers = setting.carriers();
            let at = format!("`providers.local.models.local.{key}`: ");
            for codec in CodecName::ALL {
                let case = format!("{key} on {codec}");
                let given = model(codec, &format!(", {key}: {value}"));
                if carriers.values.contains(&codec) {
                    let without = replayed(&model(codec, "")).await;
                    assert_ne!(replayed(&given).await, without, "{case} is left unsent");
                } else {
                    let refused = error(&given);
                    assert!(refused.contains(&at), "{case}: {refused}");
                }
                let null = model(codec, &format!(", {key}: null"));
                if carriers.values.contains(&codec) && !carriers.null.contains(&codec) {
                    let refused = error(&null);
                    assert!(refused.contains(&at), "{case} null: {refused}");
                } else {
                    assert!(Config::from_yaml(&null).is_ok(), "{case} null");
                }
                // A value that asks for nothing is still a value.
                let empty = match setting {
                    CodecSetting::ExplicitCaching => Some("false"),
                    CodecSetting::AccessPrograms => Some("{}"),
                    _ => None,
                };
                if let Some(empty) = empty {
                    let empty = model(codec, &format!(", {key}: {empty}"));
                    if carriers.values.contains(&codec) {
                        assert!(Config::from_yaml(&empty).is_ok(), "{case} empty");
                    } else {
                        let refused = error(&empty);
                        assert!(refused.contains(&at), "{case} empty: {refused}");
                    }
                }
            }
        }
    }

    /// The body the `local` model sends for a turn that replays reasoning and a call.
    async fn replayed(text: &str) -> Value {
        use crate::provider::{
            codec::common::{
                self,
                tests::{tool_result, user},
            },
            http::tests::chat_request,
        };
        use serde_json::json;
        use skyhook_display::provider::protocol::{
            AssistantItem, Binding, Message, ReplayFormat, ToolCall,
        };
        let built = build(text);
        let provider = &built[0].provider;
        let plan = json!({"text": "plan"});
        let replay = common::replay(
            ReplayFormat::ChatText,
            "m",
            &provider.scope,
            plan,
            Binding::Free,
        );
        let call = ToolCall::new("call_a", "lookup", json!({})).unwrap();
        let assistant = Message::Assistant(vec![
            AssistantItem::reasoning("r", 0, "plan", Some(replay)),
            AssistantItem::tool_call("c", 1, call),
        ]);
        let result = tool_result("call_a", "lookup", json!({}), vec![], false);
        let request = chat_request("m", vec![user("find"), assistant, result]);
        provider.sent(request).await.unwrap().body
    }

    /// Each model is served with its own settings: one caps output under
    /// `max_tokens` and replays no reasoning, the other keeps the entry's.
    #[tokio::test]
    async fn model_settings_specialise_the_provider_per_model() {
        use crate::provider::{
            codec::common::{
                self,
                tests::{tool_result, user},
            },
            http::tests::chat_request,
        };
        use serde_json::json;
        use skyhook_display::provider::protocol::{
            AssistantItem, Binding, Message, ReplayFormat, ToolCall,
        };
        let text = LOCAL.replace(
            "        max_output: 512\n",
            "        max_output: 512\n      strict:\n        model: strict-model\n        max_context: 4096\n        max_output: 512\n        reasoning_replay: null\n        output_limit: max_tokens\n",
        );
        let mut requests = Vec::new();
        for entry in &build(&text) {
            let model = entry.profile.model.as_str();
            let format = ReplayFormat::ChatText;
            let plan = json!({"text":"plan"});
            let replay = common::replay(format, model, &entry.provider.scope, plan, Binding::Free);
            let call = ToolCall::new("call_a", "lookup", json!({})).unwrap();
            let assistant = Message::Assistant(vec![
                AssistantItem::reasoning("r", 0, "plan", Some(replay)),
                AssistantItem::tool_call("c", 1, call),
            ]);
            let result = tool_result("call_a", "lookup", json!({}), vec![], false);
            let request = chat_request(model, vec![user("find"), assistant, result]);
            requests.push(entry.provider.sent(request).await.unwrap().body);
        }
        let sent = |request: &Value, field: &str| request.get(field).is_some();
        let replayed = |request: &Value| sent(&request["messages"][1], "reasoning_content");
        let [local, strict] = &requests[..] else {
            panic!("{requests:?}")
        };
        assert_eq!(
            (&local["model"], &strict["model"]),
            (&json!("local-model"), &json!("strict-model"))
        );
        assert!(sent(local, "max_completion_tokens") && !sent(local, "max_tokens"));
        assert!(sent(strict, "max_tokens") && !sent(strict, "max_completion_tokens"));
        assert!(replayed(local) && !replayed(strict));
    }

    const PROXY: &str = r#"
providers:
  local:
    dialect: litellm
    base_url: http://127.0.0.1:11434/v1
    api_key: virtual-key
    tags: [shared]
    image_limits: {max_bytes: 1000000}
    models:
      openai:
        model: openai-alias
        codec: responses
        upstream: openai
        tags: []
        image_limits: {max_edge: 2000}
        max_context: 4096
        max_output: 512
      anthropic:
        model: anthropic-alias
        codec: messages
        upstream: anthropic
        max_context: 4096
        max_output: 512
"#;

    fn roundtrip(text: &str) -> Config {
        let config = Config::from_yaml(text).unwrap();
        let reparsed = Config::from_yaml(&config.to_yaml().unwrap()).unwrap();
        assert_eq!(
            serde_json::to_value(&reparsed.providers["local"]).unwrap(),
            serde_json::to_value(&config.providers["local"]).unwrap()
        );
        reparsed
    }

    #[test]
    fn required_request_fields_may_be_supplied_only_by_models() {
        let config = roundtrip(PROXY);
        let entry = &config.providers["local"];
        let ProviderSettings::Litellm(models) = &entry.settings else {
            panic!("LiteLLM fixture");
        };
        assert_eq!(models.defaults.request.codec, Setting::Inherit);
        assert_eq!(models.defaults.dialect.upstream, Setting::Inherit);
        let admitted = entry.admit().unwrap();
        assert_eq!(
            admitted.models()["openai"].wire.codec.name(),
            CodecName::Responses
        );
        assert_eq!(
            admitted.models()["anthropic"].wire.codec.name(),
            CodecName::Messages
        );
        // Image limits merge per limit over the dialect's.
        let images = |model: &str| admitted.models()[model].wire.images;
        assert_eq!(images("openai"), ImageLimits::new::<2000, 1_000_000>());
        let max_bytes = ImageLimits::new::<1, 1_000_000>().max_bytes;
        let max_edge = compatible::IMAGES.max_edge;
        assert_eq!(
            images("anthropic"),
            ImageLimits {
                max_edge,
                max_bytes
            }
        );
        // Limits other than the dialect's partition sealed replay; its own do not.
        let scope = |text: &str| {
            let admitted = Config::from_yaml(text).unwrap().providers["local"].admit();
            admitted.unwrap().models()["anthropic"].wire.scope.clone()
        };
        let unset = PROXY.replace("    image_limits: {max_bytes: 1000000}\n", "");
        let max_bytes = u64::from(compatible::IMAGES.max_bytes).to_string();
        assert_ne!(scope(PROXY), scope(&unset));
        assert_eq!(scope(&unset), scope(&PROXY.replace("1000000", &max_bytes)));
        // A limit beyond what the session stores or a JPEG holds is refused.
        for (limit, over) in [("1000000", "8388609"), ("2000", "65536")] {
            let refused = error(&PROXY.replace(limit, over));
            assert!(refused.contains("must be 1 through"), "{refused}");
        }
        for (field, value) in [("codec", "responses"), ("upstream", "openai")] {
            let missing = PROXY.replace(&format!("        {field}: {value}\n"), "");
            let refused = error(&missing);
            assert!(
                refused.ends_with(&format!(
                    "`providers.local`: missing required setting `{field}` (needed by model \
                     `openai`); set it here or on each model"
                )),
                "{refused}"
            );
            let supplied = with(&missing, &format!("    {field}: {value}"));
            assert!(roundtrip(&supplied).into_runtime().is_ok());
        }
    }

    #[test]
    fn models_refuse_connection_fields_and_foreign_settings() {
        for field in [
            "dialect: compatible",
            "base_url: https://example.com/v1",
            "api_key: key",
            "headers: {x-title: other}",
            "startup_timeout_secs: 30",
            "read_idle_timeout_secs: 30",
            "auth_url: https://auth.example.com",
            "upstream: openai",
            "unknown_setting: true",
        ] {
            let refused = error(&LOCAL.replace(
                "max_output: 512",
                &format!("max_output: 512\n        {field}"),
            ));
            assert!(
                refused.contains("providers.local")
                    && refused.contains("models.local")
                    && refused.contains(field.split_once(':').unwrap().0),
                "{field}: {refused}"
            );
        }
    }

    #[tokio::test]
    async fn one_credential_command_is_shared_across_model_codecs_and_contexts() {
        use crate::provider::dialect::tests::request;
        const MESSAGES: &str = "
      messages:
        model: messages-model
        codec: messages
        max_context: 4096
        max_output: 512
";
        let directory = tempfile::tempdir().unwrap();
        let count = directory.path().join("count");
        let command = format!("printf x >> '{}'; printf shared-key", count.display());
        let command = serde_json::to_string(&command).unwrap();
        let text = format!(
            "{}{}",
            with(LOCAL, &format!("    api_key: {{command: {command}}}")),
            &MESSAGES[1..]
        );
        let models = build(&text);
        // Each request opens a context of its own.
        for _ in 0..2 {
            let mut sent = Vec::new();
            for model in &models {
                let mut request = request();
                request.model = model.profile.model.clone();
                sent.push(model.provider.sent(request).await.unwrap());
            }
            let [chat, messages] = &sent[..] else {
                unreachable!()
            };
            assert_eq!(chat.endpoint.path(), "/v1/chat/completions");
            assert_eq!(chat.header("authorization"), ["Bearer shared-key"]);
            assert!(chat.header("x-api-key").is_empty());
            assert_eq!(messages.endpoint.path(), "/v1/messages");
            assert_eq!(messages.header("x-api-key"), ["shared-key"]);
            assert_eq!(messages.header("anthropic-version"), ["2023-06-01"]);
            assert!(messages.header("authorization").is_empty());
        }
        assert_eq!(std::fs::read(&count).unwrap(), b"x");
    }

    /// A model's own upstream and tags scope signed history apart from the
    /// entry's, and its tags replace the entry's on the wire.
    #[tokio::test]
    async fn litellm_model_upstream_and_tags_scope_signed_chat_history() {
        use crate::provider::dialect::tests::request;
        const SIBLINGS: &str = "
      other_tags:
        model: local-model
        max_context: 4096
        max_output: 512
        tags: [tenant-b]
      other_upstream:
        model: local-model
        max_context: 4096
        max_output: 512
        upstream: bedrock
      openai:
        model: local-model
        max_context: 4096
        max_output: 512
        upstream: openai
";
        let proxy = LOCAL.replace("dialect: compatible", "dialect: litellm");
        let proxy = with(&proxy, "    upstream: anthropic\n    tags: [tenant-a]");
        let text = format!("{proxy}{}", &SIBLINGS[1..]);
        let config = Config::from_yaml(&text).unwrap();
        let admitted = config.providers["local"].admit().unwrap();
        let scopes: Vec<_> = (admitted.models().values())
            .map(|model| &model.wire.scope)
            .collect();
        for other in &scopes[1..] {
            assert_ne!(scopes[0], *other);
        }
        let models = build(&text);
        let tags = async |model: &BuiltModel| {
            let sent = model.provider.sent(request()).await.unwrap();
            sent.header("x-litellm-tags").join(",")
        };
        assert_eq!(tags(&models[0]).await, "tenant-a");
        assert_eq!(tags(&models[1]).await, "tenant-b");
    }

    /// Request settings reach the body on every codec a dialect speaks: the service
    /// tier leads it; a Responses model asks for its dialect's summary unless it
    /// chooses another or null; a cache lifetime rides wherever the vendor marks
    /// breakpoints, and OpenRouter's Responses asks for automatic caching unless
    /// explicit caching is selected.
    #[tokio::test]
    async fn request_settings_reach_every_dialect_and_codec() {
        use crate::provider::dialect::tests::{ROOT, request};
        use serde_json::json;
        /// Every prompt-cache field in the body, as `{field: value}`.
        fn caching(value: &Value, found: &mut Vec<Value>) {
            match value {
                Value::Object(fields) => {
                    for (key, value) in fields {
                        match key.as_str() {
                            "cache_control"
                            | "prompt_cache_breakpoint"
                            | "prompt_cache_options" => {
                                found.push(json!({key: value}));
                            }
                            _ => caching(value, found),
                        }
                    }
                }
                Value::Array(items) => items.iter().for_each(|item| caching(item, found)),
                _ => {}
            }
        }
        let hour = json!({"cache_control": {"type": "ephemeral", "ttl": "1h"}});
        let automatic = json!({"cache_control": {"type": "ephemeral"}});
        let explicit = json!({"prompt_cache_options": {"mode": "explicit"}});
        let breakpoint = json!({"prompt_cache_breakpoint": {"mode": "explicit"}});
        // Per entry: its dialect and fields, then each model's codec and fields, the
        // summary it asks for, and the prompt-cache fields it sends, if checked.
        let entries = [
            (
                "compatible",
                "",
                vec![
                    ("chat_completions", "", None, Some(vec![])),
                    ("responses", "", Some("auto"), Some(vec![])),
                    (
                        "responses",
                        "reasoning_summary: concise",
                        Some("concise"),
                        None,
                    ),
                    ("responses", "reasoning_summary: null", None, None),
                    ("messages", "", None, None),
                ],
            ),
            (
                "openai",
                "",
                vec![
                    ("chat_completions", "", None, Some(vec![])),
                    (
                        "chat_completions",
                        "explicit_caching: true",
                        None,
                        Some(vec![breakpoint.clone(), explicit.clone()]),
                    ),
                    ("responses", "", Some("auto"), Some(vec![])),
                    (
                        "responses",
                        "explicit_caching: true",
                        Some("auto"),
                        Some(vec![breakpoint.clone(), explicit.clone()]),
                    ),
                    ("responses", "reasoning_summary: null", None, None),
                ],
            ),
            (
                "anthropic",
                "cache_ttl: 1h",
                vec![("messages", "", None, Some(vec![hour.clone()]))],
            ),
            (
                "litellm",
                "upstream: openai",
                vec![
                    ("chat_completions", "", None, None),
                    ("responses", "", Some("auto"), None),
                    (
                        "responses",
                        "reasoning_summary: detailed",
                        Some("detailed"),
                        None,
                    ),
                    ("messages", "", None, None),
                ],
            ),
            (
                "openrouter",
                "",
                vec![
                    (
                        "chat_completions",
                        "cache_ttl: 1h",
                        None,
                        Some(vec![hour.clone()]),
                    ),
                    (
                        "chat_completions",
                        "explicit_caching: true",
                        None,
                        Some(vec![automatic.clone(), explicit.clone()]),
                    ),
                    (
                        "responses",
                        "cache_ttl: 1h",
                        Some("auto"),
                        Some(vec![hour.clone()]),
                    ),
                    (
                        "responses",
                        "reasoning_summary: null",
                        None,
                        Some(vec![automatic]),
                    ),
                    (
                        "responses",
                        "explicit_caching: true",
                        Some("auto"),
                        Some(vec![breakpoint, explicit]),
                    ),
                    ("messages", "cache_ttl: 1h", None, Some(vec![hour])),
                ],
            ),
        ];
        for (dialect, fields, models) in &entries {
            let text: String = models
                .iter()
                .enumerate()
                .map(|(index, (codec, fields, ..))| {
                    format!(
                        "      m{index}:\n        model: m{index}\n        codec: {codec}\n        max_context: 4096\n        max_output: 512\n        {fields}\n"
                    )
                })
                .collect();
            let text = format!(
                "providers:\n  local:\n    dialect: {dialect}\n    base_url: {ROOT}\n    api_key: k\n    service_tier: priority\n    {fields}\n    models:\n{text}"
            );
            let built = build(&text);
            assert_eq!(built.len(), models.len());
            for (model, (codec, fields, summary, expected_caching)) in built.iter().zip(models) {
                let body = model.provider.sent(request()).await.unwrap().body;
                let case = format!("{dialect} {codec} {fields}");
                let object = body.as_object().unwrap();
                assert_eq!(object.keys().next().unwrap(), "service_tier", "{case}");
                assert_eq!(body["service_tier"], "priority", "{case}");
                let sent_summary = body.pointer("/reasoning/summary");
                assert_eq!(sent_summary, summary.map(Value::from).as_ref(), "{case}");
                if let Some(expected) = expected_caching {
                    let mut found = Vec::new();
                    caching(&body, &mut found);
                    found.sort_by_key(Value::to_string);
                    found.dedup();
                    assert_eq!(&found, expected, "{case}");
                }
            }
        }
    }
}
