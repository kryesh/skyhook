//! Flat model declarations. Partial settings retain inheritance until admission.

use serde::{Serialize, Serializer};
use serde_json::{Map, Value, json};
use skyhook_base::decode::{Applies, Decode, Named, Record, Shape};

use super::{ModelError, Placements, Wire};
use crate::config::object;
use crate::provider::{
    codec::{Cache, Codec, CyberAccessProgram, ReasoningSummary, effort_levels, path},
    settings::{Carriers, Nullable, Patch},
};
use skyhook_base::{
    enums::NamedEnum,
    newtype::{Blank, nonblank},
    string_newtype,
};
use skyhook_display::provider::{
    CodecName,
    model::{Effort, ModelProfile},
};
use skyhook_media::{ImageBytes, ImageEdge, ImageLimits};

string_newtype! {
    /// A service tier's wire ID. Catalogs may advertise tiers unknown to this client.
    pub struct ServiceTier(Blank) = |value| nonblank("service_tier", value);
}

crate::provider::settings::settings! {
    /// The request settings every dialect shares.
    pub struct Request => RequestPatch {
        @flatten { pub placements: Placements => "Placements" }
        pub codec: CodecName => required, group = "Connection", label = "Codec",
        /// The wire tier ID.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub service_tier: Option<ServiceTier> => default, label = "Service tier",
        /// The summary detail requested in place of the dialect's default; null
        /// requests none.
        #[serde(default, skip_serializing_if = "Nullable::is_default")]
        pub reasoning_summary: Nullable<ReasoningSummary> => default for ReasoningSummary,
            label = "Reasoning summary",
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub access_programs: Option<AccessPrograms> => object(AccessPrograms) for AccessPrograms,
            label = "Access programs",
        /// Cache only at marked stable-prefix breakpoints instead of leaving placement
        /// to the backend.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub explicit_caching: Option<bool> => default for ExplicitCaching,
            label = "Explicit caching",
        /// What the model accepts of each image, in place of the dialect's limits.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub image_limits: Option<ImageLimitSettings> => object(ImageLimitSettings),
            label = "Image limits",
    }
}

crate::provider::settings::settings! {
    #[derive(Default)]
    pub struct AccessPrograms => AccessProgramsPatch {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub cyber: Option<CyberAccessProgram> => default, label = "Cyber access program",
    }
}

crate::provider::settings::settings! {
    /// Per-image limits; a limit left out keeps the dialect's.
    #[derive(Default)]
    pub struct ImageLimitSettings => ImageLimitSettingsPatch {
        /// The longest edge in pixels.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub max_edge: Option<ImageEdge> => optional(ImageEdge), label = "Max image edge",
        /// The encoded size in bytes.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub max_bytes: Option<ImageBytes> => optional(ImageBytes), label = "Max image bytes",
    }
}

/// A request setting that only some codecs carry, spelled as its field.
#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq, NamedEnum)]
#[serde(rename_all = "snake_case")]
pub enum CodecSetting {
    ReasoningSummary,
    AccessPrograms,
    ExplicitCaching,
    OutputLimit,
    ReasoningReplay,
    ToolStream,
}

impl CodecSetting {
    /// The codecs that carry this setting's values and its null.
    pub const fn carriers(self) -> Carriers {
        use CodecName::*;
        match self {
            Self::ReasoningSummary | Self::AccessPrograms => Carriers::on(&[Responses]),
            Self::ExplicitCaching => Carriers::on(&[ChatCompletions, Responses]),
            // Messages always sends an output limit.
            Self::OutputLimit => Carriers::null(&[ChatCompletions, Responses]),
            Self::ReasoningReplay | Self::ToolStream => Carriers::on(&[ChatCompletions]),
        }
    }
}

/// The key a setting only some codecs carry applies by: the model's codec.
pub(crate) const CODEC: &str = "codec";

/// Where a setting applies: under the codecs that carry it.
impl From<CodecSetting> for Applies {
    fn from(setting: CodecSetting) -> Self {
        let Carriers { values, null } = setting.carriers();
        let names = |codecs: &[CodecName]| Vec::from_iter(codecs.iter().map(|c| c.as_str().into()));
        Self {
            key: CODEC.into(),
            values: names(values),
            null: (null != values).then(|| names(null)),
        }
    }
}

impl Request {
    /// The wire conventions with the shared selections applied. Admission has left
    /// out what the codec cannot carry.
    pub(crate) fn apply(&self, mut wire: Wire) -> Wire {
        wire.codec = self.placements.apply(wire.codec);
        if self.explicit_caching == Some(true)
            && let Some(cache) = wire.codec.cache_mut()
        {
            *cache = Cache::Explicit;
        }
        if let Some(limits) = &self.image_limits {
            let images = ImageLimits {
                max_edge: limits.max_edge.unwrap_or(wire.images.max_edge),
                max_bytes: limits.max_bytes.unwrap_or(wire.images.max_bytes),
            };
            // Sealed replay is bound to the images sent with it, which other limits refit.
            if images != wire.images {
                wire.discriminate("image_limits", &images);
                wire.images = images;
            }
        }
        if let Some(tier) = &self.service_tier {
            let field = (const { path("service_tier") }, json!(tier));
            wire.transport.fields.every.push(field);
        }
        let cyber = self
            .access_programs
            .as_ref()
            .and_then(|programs| programs.cyber);
        if let Codec::Responses(dialect) = &mut wire.codec {
            dialect.reasoning_summary = self.reasoning_summary.or(dialect.reasoning_summary);
            dialect.cyber_access_program = cyber;
        }
        wire
    }
}

/// Request settings as a provider or model declares them.
#[derive(Clone, Debug, Default, Decode)]
#[decode(bound = "P: Patch")]
pub struct RequestSettings<P> {
    #[decode(flatten, group = "Requests")]
    pub request: RequestPatch,
    #[decode(flatten, group = "Requests")]
    pub dialect: P,
}

impl<P: Patch> RequestSettings<P> {
    pub(crate) fn fields(&self) -> Map<String, Value> {
        let mut fields = object(&self.dialect);
        fields.extend(object(&self.request));
        fields
    }
}

impl<P: Patch> Serialize for RequestSettings<P> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.fields().serialize(serializer)
    }
}

#[derive(Clone, Debug, Decode)]
#[decode(bound = "P: Patch", describe = "Self::described")]
pub struct ModelSpec<P> {
    #[decode(flatten, group = "Model")]
    pub profile: ModelProfile,
    #[decode(flatten)]
    pub settings: RequestSettings<P>,
}

impl<P: Patch> Serialize for ModelSpec<P> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut fields = object(&self.profile);
        // Omission here is config-only: the shared profile's JSON contract is unchanged.
        fields.retain(|_, value| !value.is_null());
        fields.extend(self.settings.fields());
        fields.serialize(serializer)
    }
}

impl<P> ModelSpec<P> {
    /// Each reasoning effort applies under the codecs that accept it; `reasoning` is the
    /// profile's. A model is a row of its provider's table, its profile and codec the
    /// columns; any other setting it writes overrides its provider's.
    fn described(record: &mut Record) {
        record.columns = ["model", "codec", "max_context", "max_output", "reasoning"]
            .into_iter()
            .chain(["supports_images"])
            .map(String::from)
            .collect();
        record.inherits = Some("Provider".into());
        let accepting = |effort: Effort| Applies {
            key: CODEC.into(),
            values: Vec::from_iter(
                (CodecName::ALL.into_iter())
                    .filter(|&codec| effort_levels(codec).accepts(effort))
                    .map(|codec| codec.as_str().into()),
            ),
            null: None,
        };
        let named = |effort: Effort| Named {
            applies: Some(accepting(effort)),
            ..Named::new(effort.as_str())
        };
        record.field_mut("reasoning").shape = Shape::Enum(Effort::ALL.map(named).into());
    }

    pub(crate) fn validate(&self, wire: &Wire) -> Result<(), ModelError> {
        self.profile.validate_limits()?;
        super::placements::check(&wire.codec, &wire.transport.fields)?;
        let levels = crate::provider::codec::effort_levels(wire.codec.name());
        if let Some(effort) = self.profile.reasoning
            && !levels.accepts(effort)
        {
            return Err(ModelError::Reasoning { effort, levels });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn responses_selections_are_parsed_at_the_boundary() {
        for refused in [
            "service_tier: '  '",
            "service_tier: true",
            "reasoning_summary: brief",
            "explicit_caching: 'true'",
            "access_programs: {cyber: daybreak-blue}",
            "access_programs: {unknown: standard}",
        ] {
            assert!(
                skyhook_config::yaml::parse::<Request>(&format!("codec: responses\n{refused}"))
                    .is_err(),
                "{refused}"
            );
        }
    }
}
