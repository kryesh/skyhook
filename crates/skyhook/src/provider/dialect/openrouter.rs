//! openrouter.ai: Chat with the `reasoning` object, verbatim `reasoning_details`
//! replay (plain `reasoning` for a response without readable details), `cache_control` on
//! content parts, usage on every stream, and `x-session-id` affinity; Messages
//! for Anthropic models; Responses stateless with the same affinity header and a
//! top-level `cache_control`. Chat takes OpenAI's tool-name alphabet, and Chat and
//! Responses strict schemas.
//! Provider routing rides the body and bearer keys authenticate on every codec;
//! attribution headers name Skyhook.

use crate::provider::codec::errors::{ErrorSignals, error_object};
use reqwest::header::HeaderValue;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::json;

use super::{BaseUrl, Dialect, DialectConfig, Wire};
use crate::provider::{
    codec::{
        BodyPath, CacheControl, CacheTtl, Codec, Locations, NonEmpty, StateRole, UnsignedReasoning,
        chat_completions::{self, EmptyContent, NativeReplay, ReasoningReplay, UsageRequest},
        header, messages, path, responses,
    },
    http::{Fields, Transport},
};
use skyhook_display::provider::{CodecName, ProviderErrorKind};

fn chat() -> chat_completions::Dialect {
    chat_completions::Dialect {
        effort: NonEmpty::one(const { path("reasoning.effort") }),
        reasoning_replay: ReasoningReplay::Details(NativeReplay {
            objects: NonEmpty::one(const { path("reasoning_details") }),
            unsigned: UnsignedReasoning::Replayed(Locations::one(const { path("reasoning") })),
        }),
        empty_content: EmptyContent::Null,
        usage_request: UsageRequest::Implicit,
        cache_control: CacheControl::Sent { ttl: None },
        ..chat_completions::Dialect::compatible()
    }
}

/// Moderation names its reasons under `error.metadata`. A 402 during a request
/// is transient when the router says when to retry; without a hint it is
/// exhausted credit.
fn statuses(
    status: Option<u16>,
    native: &serde_json::Value,
    retry_after: Option<Duration>,
) -> Option<ProviderErrorKind> {
    #[derive(Deserialize)]
    struct Metadata {
        reasons: Option<serde_json::Value>,
    }
    #[derive(Deserialize)]
    struct Moderated {
        metadata: Metadata,
    }
    match status? {
        403 => {
            let moderated = Moderated::deserialize(error_object(native)).ok()?;
            moderated
                .metadata
                .reasons
                .map(|_| ProviderErrorKind::InvalidRequest)
        }
        402 => retry_after.map(|_| ProviderErrorKind::Unavailable),
        _ => None,
    }
}

/// The router's canonical error types, which every codec's errors carry.
#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ErrorType {
    ContextLengthExceeded,
    MaxTokensExceeded,
    TokenLimitExceeded,
    StringTooLong,
    Authentication,
    PermissionDenied,
    PaymentRequired,
    RateLimitExceeded,
    ProviderOverloaded,
    ProviderUnavailable,
    InvalidRequest,
    InvalidPrompt,
    NotFound,
    PreconditionFailed,
    PayloadTooLarge,
    Unprocessable,
    ContentPolicyViolation,
    Refusal,
    InvalidImage,
    ImageTooLarge,
    ImageTooSmall,
    UnsupportedImageFormat,
    ImageNotFound,
    ImageDownloadFailed,
    Timeout,
    /// Masked internal errors and upstream ones outside every category say
    /// no more than the status.
    Server,
    Unmapped,
    #[serde(other)]
    Unknown,
}

/// The type where Messages and Responses carry it: in `error`, and beside it.
#[derive(Deserialize)]
struct Typed {
    error_type: ErrorType,
}

/// Chat carries it under `error.metadata`.
#[derive(Deserialize)]
struct Metadata {
    metadata: Typed,
}

impl ErrorType {
    fn kind(self) -> Option<ProviderErrorKind> {
        use ProviderErrorKind::*;
        Some(match self {
            Self::ContextLengthExceeded => ContextWindowExceeded,
            Self::Authentication | Self::PermissionDenied => Authentication,
            Self::PaymentRequired => Billing,
            Self::RateLimitExceeded => RateLimited,
            Self::ProviderOverloaded | Self::ProviderUnavailable => Unavailable,
            Self::Timeout => Timeout,
            Self::MaxTokensExceeded
            | Self::TokenLimitExceeded
            | Self::StringTooLong
            | Self::InvalidRequest
            | Self::InvalidPrompt
            | Self::NotFound
            | Self::PreconditionFailed
            | Self::PayloadTooLarge
            | Self::Unprocessable
            | Self::ContentPolicyViolation
            | Self::Refusal
            | Self::InvalidImage
            | Self::ImageTooLarge
            | Self::ImageTooSmall
            | Self::UnsupportedImageFormat
            | Self::ImageNotFound
            | Self::ImageDownloadFailed => InvalidRequest,
            Self::Server | Self::Unmapped | Self::Unknown => return None,
        })
    }

    fn chat(native: &serde_json::Value) -> Option<ProviderErrorKind> {
        let error = Metadata::deserialize(error_object(native)).ok()?;
        error.metadata.error_type.kind()
    }

    fn messages(native: &serde_json::Value) -> Option<ProviderErrorKind> {
        Typed::deserialize(error_object(native))
            .ok()?
            .error_type
            .kind()
    }

    fn responses(native: &serde_json::Value) -> Option<ProviderErrorKind> {
        Typed::deserialize(native).ok()?.error_type.kind()
    }
}

fn transport(codec: CodecName, routing: Option<&Routing>) -> Transport {
    let errors = match codec {
        CodecName::ChatCompletions => ErrorSignals(|status, native, retry_after| {
            statuses(status, native, retry_after).or_else(|| ErrorType::chat(native))
        }),
        CodecName::Responses => ErrorSignals(|status, native, retry_after| {
            statuses(status, native, retry_after).or_else(|| ErrorType::responses(native))
        }),
        CodecName::Messages => ErrorSignals(|status, native, retry_after| {
            statuses(status, native, retry_after).or_else(|| ErrorType::messages(native))
        }),
    };
    let mut fields = Fields::default();
    if let Some(routing) = routing {
        fields.every = routing.fields();
    }
    if routing.is_none_or(|routing| routing.provider.require_parameters.is_none()) {
        fields
            .constrained
            .push((const { path("provider.require_parameters") }, json!(true)));
    }
    Transport {
        errors,
        fields,
        ..Transport::plain()
    }
}

crate::provider::settings::settings! {
    /// The `provider` preferences object and the `models` fallback list.
    #[derive(Default)]
    pub struct Routing => RoutingPatch {
        @flatten { pub provider: ProviderPreferences }
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub fallback_models: Vec<String> => default, label = "Fallback models",
    }
}

crate::provider::settings::settings! {
    /// The `provider` object. Requests with a response schema default
    /// `require_parameters` to true.
    #[derive(Default)]
    pub struct ProviderPreferences => ProviderPreferencesPatch {
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub order: Vec<String> => default, label = "Order",
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub only: Vec<String> => default, label = "Only",
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub ignore: Vec<String> => default, label = "Ignore",
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub allow_fallbacks: Option<bool> => default, label = "Allow fallbacks",
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub require_parameters: Option<bool> => default, label = "Require parameters",
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub data_collection: Option<DataCollection> => default, label = "Data collection",
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub quantizations: Vec<String> => default, label = "Quantizations",
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub zdr: Option<bool> => default, label = "Zero data retention",
    }
}

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq, skyhook_base::enums::NamedEnum)]
#[serde(rename_all = "snake_case")]
pub enum DataCollection {
    Allow,
    Deny,
}

impl Routing {
    fn fields(&self) -> Vec<(BodyPath, serde_json::Value)> {
        let mut every = Vec::new();
        if self.provider != ProviderPreferences::default() {
            let provider = serde_json::to_value(&self.provider).expect("preferences serialize");
            every.push((const { path("provider") }, provider));
        }
        if !self.fallback_models.is_empty() {
            every.push((const { path("models") }, json!(self.fallback_models)));
        }
        every
    }
}

/// Provider-only options; request settings are declared separately.
pub type Options = crate::provider::settings::Empty;

crate::provider::settings::settings! {
    #[derive(Default)]
    pub struct Config => Patch {
        /// Provider routing preferences and fallback models.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub routing: Option<Routing> => object(Routing), group = "Routing", label = "Routing",
        /// Cache breakpoint lifetime for models that take one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub cache_ttl: Option<CacheTtl> => default, label = "Cache lifetime",
        /// The role runtime state takes: `user` (default) sends it as user content;
        /// `system` needs a server that accepts system messages mid-conversation.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub state_role: Option<StateRole> => optional(StateRole), label = "State role",
    }
}

impl DialectConfig for Config {
    const CODECS: &'static [CodecName] = &CodecName::ALL;

    fn base_url() -> BaseUrl {
        BaseUrl::Default("https://openrouter.ai/api/v1")
    }

    fn admit(&self, codec: CodecName) -> Wire {
        let transport = transport(codec, self.routing.as_ref());
        // Each codec keeps its own family's conventions.
        let openai = |mut codec| {
            super::openai::conventions(&mut codec);
            codec
        };
        let mut codec = match codec {
            CodecName::ChatCompletions => openai(Codec::ChatCompletions(chat())),
            CodecName::Responses => openai(Codec::Responses(responses::Dialect {
                cache_control: CacheControl::Sent { ttl: None },
                unsigned: UnsignedReasoning::Replayed(()),
                ..super::openai::responses()
            })),
            CodecName::Messages => Codec::Messages(messages::Dialect::standard()),
        };
        if let Some(ttl) = codec.cache_ttl_mut() {
            *ttl = self.cache_ttl;
        }
        codec.identity_mut().cache_key = Locations::one(header("x-session-id"));
        let mut wire = Wire::new(
            codec,
            transport,
            Dialect::Openrouter,
            super::compatible::IMAGES,
        );
        wire.state_role(self.state_role, StateRole::User);
        if let Some(routing) = &self.routing {
            wire.discriminate("routing", routing);
        }
        for (name, value) in [
            ("http-referer", "https://github.com/kryesh/skyhook"),
            ("x-openrouter-title", "Skyhook"),
        ] {
            wire.fixed(name, HeaderValue::from_static(value));
        }
        wire
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::dialect::tests::head;
    use crate::provider::dialect::tests::replay_scope;
    use std::assert_matches;

    const CODECS: [CodecName; 3] = [
        CodecName::ChatCompletions,
        CodecName::Responses,
        CodecName::Messages,
    ];

    #[test]
    fn replay_identity_tracks_routing_not_cache_lifetime() {
        for codec in CODECS {
            let scope = |yaml| replay_scope::<Config>(yaml, codec);
            assert_eq!(scope("{}"), scope("cache_ttl: 1h"));
            let routed = scope("routing: {order: [first], fallback_models: [backup]}");
            for other in [
                "{}",
                "routing: {order: [second], fallback_models: [backup]}",
                "routing: {order: [first], fallback_models: [other]}",
                "routing: {order: [first], only: [first], fallback_models: [backup]}",
                "routing: {order: [first], ignore: [second], fallback_models: [backup]}",
            ] {
                assert_ne!(routed, scope(other), "{codec}: {other}");
            }
        }
    }

    #[test]
    fn routing_overlay_is_fieldwise_and_null_resets_the_whole_object() {
        use crate::provider::settings::{Patch as _, Settings};
        use serde_json::json;

        let lower: Patch = crate::tests::decode(json!({"routing": {
            "order": ["first"], "only": ["first", "second"], "allow_fallbacks": true,
            "require_parameters": true, "fallback_models": ["fallback"]
        }}))
        .unwrap();
        let higher_json = json!({"routing": {
            "order": [], "ignore": ["third"], "allow_fallbacks": false, "require_parameters": null
        }});
        let higher: Patch = crate::tests::decode(higher_json.clone()).unwrap();
        assert_eq!(serde_json::to_value(&higher).unwrap(), higher_json);
        let merged = lower.overlay(&higher);
        let config = Config::resolve(&merged).unwrap();
        let routing = config.routing.unwrap();
        assert!(routing.provider.order.is_empty());
        assert_eq!(routing.provider.only, ["first", "second"]);
        assert_eq!(routing.provider.ignore, ["third"]);
        assert_eq!(routing.provider.allow_fallbacks, Some(false));
        assert_eq!(routing.provider.require_parameters, None);
        assert_eq!(routing.fallback_models, ["fallback"]);

        let clear: Patch = crate::tests::decode(json!({"routing": null})).unwrap();
        let cleared = merged.overlay(&clear);
        assert_eq!(Config::resolve(&cleared).unwrap().routing, None);
        let empty: Patch = crate::tests::decode(json!({"routing": {}})).unwrap();
        assert_eq!(
            Config::resolve(&cleared.overlay(&empty)).unwrap().routing,
            Some(Routing::default())
        );
        assert_eq!(lower.overlay(&empty), lower);
        assert!(crate::tests::decode::<Patch>(json!({"routing": {"unknown": 1}})).is_err());
    }

    /// Every codec's body carries the preferences and fallbacks; a response
    /// schema defaults to parameter support, unless routing specifies otherwise.
    #[tokio::test]
    async fn routing_rides_every_codec_body() {
        use crate::provider::dialect::tests::{request, sent};
        use serde_json::json;
        use skyhook_display::provider::protocol::ResponseSchema;
        let parse = |text: &str| skyhook_config::yaml::parse::<Config>(text);
        assert!(parse("routing: {sort: price}").is_err());
        let routed = parse(
            "routing: {order: [a], only: [a, b/turbo], ignore: [c], allow_fallbacks: false, fallback_models: [x/y]}",
        )
        .unwrap();
        let mut constrained = request();
        constrained.response_schema = Some(
            ResponseSchema::new(
                "answer",
                json!({"type":"object","properties":{},"required":[],"additionalProperties":false}),
            )
            .unwrap(),
        );
        // Placements stay clear of the fields routing adds.
        let wire = routed.admit(CodecName::Responses);
        let placed: super::super::Placements =
            skyhook_config::yaml::parse("cache_key: {body: provider.sort}").unwrap();
        let codec = placed.apply(wire.codec);
        assert_matches!(
            super::super::placements::check(&codec, &wire.transport.fields),
            Err(super::super::PlacementError::Reserved { .. })
        );
        for codec in CODECS {
            let body = sent(&routed, codec, "k", request()).await.body;
            assert_eq!(
                body["provider"],
                json!({"order":["a"], "only":["a","b/turbo"], "ignore":["c"], "allow_fallbacks":false}),
                "{codec}"
            );
            assert_eq!(body["models"], json!(["x/y"]), "{codec}");
            let body = sent(&routed, codec, "k", constrained.clone()).await.body;
            assert_eq!(body["provider"]["require_parameters"], true, "{codec}");
            assert_eq!(body["provider"]["only"], json!(["a", "b/turbo"]), "{codec}");
            for (config, required) in [
                (Config::default(), true),
                (parse("routing: {require_parameters: true}").unwrap(), true),
                (
                    parse("routing: {require_parameters: false}").unwrap(),
                    false,
                ),
            ] {
                // Compaction sends a schema on a detached request without tools.
                let mut detached = constrained.clone();
                detached.history_lifetime =
                    skyhook_display::provider::protocol::HistoryLifetime::Detached;
                for request in [constrained.clone(), detached] {
                    let body = sent(&config, codec, "k", request).await.body;
                    assert_eq!(
                        body["provider"],
                        json!({"require_parameters":required}),
                        "{codec}"
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn key_session_and_attribution_ride_every_request() {
        let head = head(&Config::default(), CodecName::ChatCompletions, "sk-or").await;
        assert_eq!(head.header("authorization"), ["Bearer sk-or"]);
        assert_eq!(head.header("x-session-id"), ["ctx"]);
        assert_eq!(head.header("x-openrouter-title"), ["Skyhook"]);
        assert_eq!(head.header("http-referer").len(), 1);
    }

    /// Each codec carries the canonical type in its own place, over HTTP and
    /// mid-stream; it names the kind over the codec's code and the status.
    #[test]
    fn canonical_error_types_name_the_kind_on_every_codec() {
        use crate::provider::dialect::tests::{rejected, streamed};
        use serde_json::json;
        use skyhook_display::provider::ProviderErrorKind::*;
        type Envelope = fn(&str) -> serde_json::Value;
        let chat: Envelope = |kind| json!({"error":{"message":"m","metadata":{"error_type":kind}}});
        let messages: Envelope = |kind| json!({"type":"error","error":{"type":"api_error","message":"m","error_type":kind}});
        let responses: Envelope =
            |kind| json!({"error":{"code":"server_error","message":"m"},"error_type":kind});
        let failed: Envelope = |kind| {
            json!({"type":"response.failed","response":{"status":"failed",
                "error":{"code":"server_error","message":"m"},"error_type":kind}})
        };
        let settings = Config::default();
        for (codec, http, stream) in [
            (CodecName::ChatCompletions, chat, chat),
            (CodecName::Messages, messages, messages),
            (CodecName::Responses, responses, failed),
        ] {
            for (name, kind) in [
                ("authentication", Authentication),
                ("context_length_exceeded", ContextWindowExceeded),
                ("rate_limit_exceeded", RateLimited),
            ] {
                assert_eq!(rejected(&settings, codec, 400, http(name), None), kind);
                assert_eq!(streamed(&settings, codec, stream(name)), kind, "{name}");
            }
        }
        // An unknown type leaves the codec's reading.
        let unknown =
            json!({"type":"error","error":{"type":"rate_limit_error","error_type":"new"}});
        assert_eq!(
            streamed(&settings, CodecName::Messages, unknown),
            RateLimited
        );
    }

    /// Moderation is named by its reasons, and a 403 without them stays an
    /// authentication failure; a 402 is transient only with a retry hint.
    #[test]
    fn moderation_and_retry_hints_name_the_condition() {
        use crate::provider::dialect::tests::rejected;
        use serde_json::json;
        use skyhook_display::provider::ProviderErrorKind;
        use std::time::Duration;
        let chat = CodecName::ChatCompletions;
        let kind = |status, native, hint| rejected(&Config::default(), chat, status, native, hint);
        assert_eq!(
            kind(
                403,
                json!({"error":{"code":403,"message":"flagged","metadata":{"reasons":["x"]}}}),
                None
            ),
            ProviderErrorKind::InvalidRequest
        );
        for native in [
            json!({"error":{"code":403,"message":"forbidden"}}),
            json!({"error":{"code":403,"message":"forbidden","metadata":{"reasons":null}}}),
        ] {
            assert_eq!(kind(403, native, None), ProviderErrorKind::Authentication);
        }
        let hint = Some(Duration::from_secs(3));
        assert_eq!(kind(402, json!({}), hint), ProviderErrorKind::Unavailable);
        assert_eq!(kind(402, json!({}), None), ProviderErrorKind::Billing);
    }
}
