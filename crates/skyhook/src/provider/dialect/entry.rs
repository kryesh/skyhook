//! Dialect-owned provider declarations, admission, and shared-resource construction.

use std::{fmt::Debug, path::PathBuf, sync::Arc};

use indexmap::IndexMap;
use serde::{Serialize, Serializer};
use serde_json::{Map, Value};
use skyhook_base::decode::{Context, Decode, Fields, Node};

use super::{
    self as dialect, AdmissionError, BuildError, Common, Connection, Dialect, DialectConfig,
    DialectError, Login, ModelError, ModelSpec, Request, RequestSettings, Unset, Wire, anthropic,
    codex, compatible, litellm, openai, openrouter,
};
use crate::config::object;
use crate::provider::{
    dialect::{LoginCommand, LoginStore},
    settings::{Empty, MissingSetting, Patch, Settings},
};
use skyhook_display::identity::HostName;
use skyhook_display::provider::CodecName;
use skyhook_display::provider::{
    ProviderError,
    ProviderErrorKind::Authentication,
    model::{ModelName, ModelProfile, ProviderName},
};

/// Where an entry's credentials come from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum KeySource {
    /// Its `api_key`, if it names one.
    ApiKey,
    /// The host's `auth` commands, which leave no room for an `api_key`.
    Login,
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

#[derive(Clone, Debug, Decode)]
#[decode(bound = "P: Patch, O: ProviderOptions")]
pub struct ProviderModels<P, O> {
    #[decode(flatten)]
    pub options: O,
    #[decode(flatten)]
    pub defaults: RequestSettings<P>,
    #[decode(default)]
    pub models: IndexMap<ModelName, ModelSpec<P>>,
}

impl<P: Patch, O> ProviderModels<P, O> {
    fn fields(&self) -> Map<String, Value>
    where
        O: Serialize,
    {
        let mut fields = object(&self.options);
        fields.extend(self.defaults.fields());
        fields.insert("models".into(), serde_json::to_value(&self.models).unwrap());
        fields
    }

    fn admit<C>(
        &self,
        dialect: Dialect,
        common: &Common,
        home: &ConfigHome,
    ) -> Result<AdmittedEntry<O>, AdmissionError>
    where
        C: Settings<Patch = P> + DialectConfig,
        O: ProviderOptions,
    {
        if O::KEY == KeySource::Login && common.api_key.is_some() {
            return Err(DialectError::ManagedLogin { dialect }.into());
        }
        let connection = common.admit(C::base_url())?;
        let admit = |model: &ModelSpec<P>| -> Result<AdmittedModel, ModelError> {
            let settings = self.defaults.overlay(&model.settings);
            let request = Request::resolve(&settings.request)?;
            let wire = C::resolve(&settings.dialect)?.admit(request.codec)?;
            let wire = request.apply(wire)?;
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
    ($($variant:ident => $module:ident),+ $(,)?) => {
        /// Each variant binds defaults, models, and provider options to one dialect.
        #[derive(Clone, Debug, Decode)]
        #[decode(tag = "dialect", rename_all = "snake_case")]
        pub enum ProviderSettings {
            $($variant(ProviderModels<$module::Patch, $module::Options>)),+
        }

        impl ProviderSettings {
            pub fn dialect(&self) -> Dialect {
                match self { $(Self::$variant(_) => Dialect::$variant),+ }
            }

            /// The model `name` and where it is declared among the entry's models.
            pub(crate) fn model_profile(&self, name: &ModelName) -> Option<(usize, &ModelProfile)> {
                match self {
                    $(Self::$variant(entry) => entry.models.get_full(name).map(|(index, _, model)| (index, &model.profile))),+
                }
            }

            pub(crate) fn model_profile_mut(&mut self, name: &ModelName) -> Option<&mut ModelProfile> {
                match self {
                    $(Self::$variant(entry) => entry.models.get_mut(name).map(|model| &mut model.profile)),+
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
                        AdmittedProvider::$variant(entry.admit::<$module::Config>(Dialect::$variant, common, home)?)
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

            /// The API root: the entry's, else the dialect's own.
            pub(crate) fn root(&self) -> &str {
                match self { $(Self::$variant(entry) => entry.connection.root.as_str().trim_end_matches('/')),+ }
            }

            /// `program` is the host command that manages managed logins.
            pub(crate) fn build(&self, name: &ProviderName, program: &HostName) -> Result<Vec<BuiltModel>, BuildError> {
                match self { $(Self::$variant(entry) => entry.build(name, program)),+ }
            }

            pub(crate) fn login(&self, name: &ProviderName, program: &HostName) -> Result<Option<Login>, ProviderError> {
                match self { $(Self::$variant(entry) => entry.options.login(entry.login_command(name, program), &entry.connection)),+ }
            }
        }

    };
}

providers! {
    Compatible => compatible,
    Openai => openai,
    Anthropic => anthropic,
    Codex => codex,
    Litellm => litellm,
    Openrouter => openrouter,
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
#[decode(check = "RawProviderConfig::admitted")]
pub struct RawProviderConfig {
    #[decode(flatten)]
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

/// Provider-owned construction output, adapted into the host's model catalog.
pub(crate) struct BuiltModel {
    pub name: ModelName,
    pub profile: ModelProfile,
    pub provider: Arc<crate::provider::http::HttpProvider>,
}

impl<O: ProviderOptions> AdmittedEntry<O> {
    fn login_command(&self, name: &ProviderName, program: &HostName) -> LoginCommand {
        LoginCommand {
            program: program.clone(),
            provider: name.clone(),
            home: self.home.clone(),
        }
    }

    fn build(
        &self,
        name: &ProviderName,
        program: &HostName,
    ) -> Result<Vec<BuiltModel>, BuildError> {
        if self.models.is_empty() {
            return Ok(Vec::new());
        }
        let mut resources = dialect::Resources::default();
        let authentication = self
            .options
            .login(self.login_command(name, program), &self.connection)?
            .map(Login::into_headers);
        self.models
            .iter()
            .map(|(model, admitted)| {
                let wire = admitted.wire.clone();
                let credentials = authentication
                    .clone()
                    .unwrap_or_else(|| self.connection.credentials(wire.key));
                let provider =
                    dialect::build(name, wire, &self.connection, credentials, &mut resources)?;
                Ok(BuiltModel {
                    name: model.clone(),
                    profile: admitted.profile.clone(),
                    provider: Arc::new(provider),
                })
            })
            .collect()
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

    /// A root in this process's working directory.
    fn here() -> crate::agent::Root {
        crate::agent::Root::Local(".".into())
    }

    fn builds(text: &str) -> bool {
        let config = Config::from_yaml(text).unwrap();
        config
            .into_runtime()
            .and_then(|runtime| {
                let model = runtime.select_model(&"local/local".parse().unwrap())?;
                crate::agent::HarnessConfig::configured(
                    &model,
                    here(),
                    ".",
                    "test".parse().unwrap(),
                )
            })
            .is_ok()
    }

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

    /// Every model of the `local` entry, built as a harness builds them.
    fn build(text: &str) -> Vec<BuiltModel> {
        let config = Config::from_yaml(text).unwrap();
        let admitted = config.providers["local"].admit().unwrap();
        (admitted.build(&"local".parse().unwrap(), &"skyhook".parse().unwrap())).unwrap()
    }

    #[test]
    fn entries_are_dialect_tagged_and_dump_with_resolved_defaults() {
        assert!(builds(LOCAL));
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
        assert!(builds(&adaptive.replace("adaptive", "high")));
    }

    /// A value missing when the provider is built is reported with its provider.
    #[test]
    fn build_errors_name_the_provider() {
        let field = "    headers: {x-token: {env: SKYHOOK_TEST_UNSET_HEADER}}";
        let error = Config::from_yaml(&with(LOCAL, field))
            .unwrap()
            .into_runtime()
            .and_then(|runtime| {
                let model = runtime.select_model(&"local/local".parse().unwrap())?;
                crate::agent::HarnessConfig::configured(
                    &model,
                    here(),
                    ".",
                    "test".parse().unwrap(),
                )
            })
            .err()
            .unwrap()
            .to_string();
        let expected =
            "provider `local` could not be initialized: its credential could not be read";
        assert!(error.contains(expected), "{error}");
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
