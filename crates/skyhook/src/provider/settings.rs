//! Typed partial settings. Omission inherits; a present value replaces an
//! atomic field, including explicit defaults and null on nullable fields.
//!
//! Every setting but a list reads one way: left out, its default applies; an explicit
//! null sends nothing; a value is used as given. A setting whose default is nothing is an
//! `Option`; one whose default is something is [`Nullable`]; one that cannot be nothing
//! is declared `optional`, which refuses null. A list refuses null: `[]` is its empty
//! value.

use std::fmt::Debug;

use serde::{Serialize, Serializer};
use skyhook_base::decode::{Context, Decode, Fields, Node, Null, Reach, Shape, Value};
use skyhook_display::provider::CodecName;

use crate::provider::dialect::CodecSetting;

pub trait Settings: Sized {
    type Patch: Patch;

    fn resolve(patch: &Self::Patch) -> Result<Self, MissingSetting>;
}

pub trait Patch: Clone + Debug + Default + Serialize + Decode + Fields {
    /// Apply the higher-precedence partial settings without resolving defaults.
    fn overlay(&self, higher: &Self) -> Self;

    /// The choices `codec` carries; the rest are left out. A setting `withheld` names
    /// is carried by no codec.
    fn carried(&self, codec: CodecName, withheld: &[CodecSetting]) -> Self;

    /// The first setting given a choice none of `codecs` can take.
    fn foreign(&self, codecs: &[CodecName], withheld: &[CodecSetting]) -> Option<CodecSetting>;
}

/// The codecs that carry a setting's values, and its null. A codec the setting does
/// not apply to at all takes null, since nothing is what it sends there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Carriers {
    pub values: &'static [CodecName],
    pub null: &'static [CodecName],
}

impl Carriers {
    const NONE: Self = Self::on(&[]);

    /// Carried by `codecs` alone.
    pub const fn on(codecs: &'static [CodecName]) -> Self {
        Self {
            values: codecs,
            null: codecs,
        }
    }

    /// A value carried by every codec; null by `codecs` alone.
    pub const fn null(codecs: &'static [CodecName]) -> Self {
        Self {
            values: &CodecName::ALL,
            null: codecs,
        }
    }

    /// These carriers, or none where the dialect withholds `setting`.
    pub fn unless(self, setting: CodecSetting, withheld: &[CodecSetting]) -> Self {
        if withheld.contains(&setting) {
            Self::NONE
        } else {
            self
        }
    }

    fn carries(self, codec: CodecName, null: bool) -> bool {
        let codecs = if null { self.null } else { self.values };
        codecs.contains(&codec)
    }

    fn admits(self, codec: CodecName, null: bool) -> bool {
        self.carries(codec, null) || (null && !self.values.contains(&codec))
    }
}

/// A setting's choice, which may be an explicit null.
pub trait Choice {
    fn is_null(&self) -> bool;
}

impl<T> Choice for Option<T> {
    fn is_null(&self) -> bool {
        self.is_none()
    }
}

impl<T> Choice for Nullable<T> {
    fn is_null(&self) -> bool {
        matches!(self, Self::Null)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("missing required setting `{name}`")]
pub struct MissingSetting {
    pub name: &'static str,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Setting<T> {
    #[default]
    Inherit,
    Set(T),
}

impl<T> Setting<T> {
    pub fn is_inherit(&self) -> bool {
        matches!(self, Self::Inherit)
    }
}

impl<T: Clone> Setting<T> {
    pub fn overlay(&self, higher: &Self) -> Self {
        match higher {
            Self::Inherit => self.clone(),
            Self::Set(_) => higher.clone(),
        }
    }

    pub fn required(&self, name: &'static str) -> Result<T, MissingSetting> {
        match self {
            Self::Inherit => Err(MissingSetting { name }),
            Self::Set(value) => Ok(value.clone()),
        }
    }

    pub fn optional(&self) -> Option<T> {
        match self {
            Self::Inherit => None,
            Self::Set(value) => Some(value.clone()),
        }
    }

    pub fn or_default(&self) -> T
    where
        T: Default,
    {
        match self {
            Self::Inherit => T::default(),
            Self::Set(value) => value.clone(),
        }
    }
}

impl<T: Choice + Clone> Setting<T> {
    /// This choice where `codec` carries it, else left out.
    pub fn carried(&self, codec: CodecName, carriers: Carriers) -> Self {
        match self {
            Self::Set(choice) if !carriers.carries(codec, choice.is_null()) => Self::Inherit,
            _ => self.clone(),
        }
    }

    /// Whether one of `codecs` can take this choice.
    pub fn admitted(&self, codecs: &[CodecName], carriers: Carriers) -> bool {
        match self {
            Self::Inherit => true,
            Self::Set(choice) => {
                (codecs.iter()).any(|&codec| carriers.admits(codec, choice.is_null()))
            }
        }
    }
}

impl<P: Patch> Setting<Option<P>> {
    pub fn overlay_object(&self, higher: &Self) -> Self {
        match (self, higher) {
            (_, Self::Inherit) => self.clone(),
            (Self::Set(Some(lower)), Self::Set(Some(higher))) => {
                Self::Set(Some(lower.overlay(higher)))
            }
            (_, Self::Set(_)) => higher.clone(),
        }
    }

    pub fn resolve_object<S: Settings<Patch = P>>(&self) -> Result<Option<S>, MissingSetting> {
        match self {
            Self::Inherit | Self::Set(None) => Ok(None),
            Self::Set(Some(patch)) => S::resolve(patch).map(Some),
        }
    }
}

impl<T: Serialize> Serialize for Setting<T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Set(value) => value.serialize(serializer),
            Self::Inherit => Err(serde::ser::Error::custom(
                "inherited settings must be omitted",
            )),
        }
    }
}

/// A null set here overrides what is inherited, so it is distinct from leaving it out.
impl<T: Decode> Decode for Setting<T> {
    const NULL: Null = match T::NULL {
        Null::Refused => Null::Refused,
        Null::LeftOut | Null::Distinct => Null::Distinct,
    };

    fn decode(node: &Node, cx: &mut Context) -> Option<Self> {
        T::decode(node, cx).map(Self::Set)
    }

    fn absent() -> Option<Self> {
        Some(Self::Inherit)
    }

    fn describe(reach: Reach) -> Shape {
        T::describe(reach)
    }
}

/// A setting whose default is something that an explicit null withholds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Nullable<T> {
    #[default]
    Default,
    Null,
    Value(T),
}

impl<T> Nullable<T> {
    pub fn is_default(&self) -> bool {
        matches!(self, Self::Default)
    }

    /// The value sent: `default` unless another value or nothing is chosen.
    pub fn or(&self, default: Option<T>) -> Option<T>
    where
        T: Clone,
    {
        match self {
            Self::Default => default,
            Self::Null => None,
            Self::Value(value) => Some(value.clone()),
        }
    }
}

impl<T: Serialize> Serialize for Nullable<T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Default => Err(serde::ser::Error::custom(
                "default settings must be omitted",
            )),
            Self::Null => serializer.serialize_none(),
            Self::Value(value) => value.serialize(serializer),
        }
    }
}

impl<T: Decode> Decode for Nullable<T> {
    const NULL: Null = Null::Distinct;

    fn decode(node: &Node, cx: &mut Context) -> Option<Self> {
        match node.value {
            Value::Null => Some(Self::Null),
            _ => T::decode(node, cx).map(Self::Value),
        }
    }

    fn absent() -> Option<Self> {
        Some(Self::Default)
    }

    fn describe(reach: Reach) -> Shape {
        T::describe(reach)
    }
}

/// Declare resolved settings and their presence-preserving patch together.
/// `required` has no default; `default` resolves only after overlaying layers.
/// `optional(T)` resolves an `Option<T>` that is `None` only when left out: null is
/// refused. `object(T)` merges a nullable nested settings object field by field. A
/// `@flatten` group shares another settings declaration's fields, shown in the group it
/// may name: `pub placements: Placements => "Placements"`. A field that only some
/// codecs carry names its [`CodecSetting`], which declares them: `for ToolStream`. A field
/// shown in a group of its own names it: `group = "Routing"`. Each
/// field ends with the label people know it by: `label = "Tool stream"`. Field serde
/// attributes describe the resolved form, never the patch.
macro_rules! settings {
    (
        $(#[$attr:meta])* $vis:vis struct $config:ident => $patch:ident {
            $(@flatten { $( $flat_vis:vis $flat:ident: $flat_ty:ty $(=> $group:literal)? ),* $(,)? })?
            $( $(#[$field_attr:meta])* $field_vis:vis $field:ident: $ty:ty
                => $kind:ident $(($inner:ty))?
                $(for $setting:ident)?, $(group = $field_group:literal,)? label = $label:literal ),* $(,)?
        }
    ) => {
        $(#[$attr])*
        #[derive(Clone, Debug, serde::Serialize, PartialEq, Eq, skyhook_base::decode::Decode)]
        $vis struct $config {
            $($(#[serde(flatten)] $(#[decode(group = $group)])? $flat_vis $flat: $flat_ty,)*)?
            $($(#[$field_attr])* #[decode(label = $label $(, group = $field_group)?)] $field_vis $field: $ty,)*
        }

        #[derive(Clone, Debug, Default, serde::Serialize, PartialEq, Eq, skyhook_base::decode::Decode)]
        $vis struct $patch {
            $($(
                #[serde(flatten)]
                $(#[decode(group = $group)])?
                $flat_vis $flat: <$flat_ty as $crate::provider::settings::Settings>::Patch,
            )*)?
            $(
                #[serde(skip_serializing_if = "crate::provider::settings::Setting::is_inherit")]
                #[decode(
                    label = $label,
                    $(group = $field_group,)?
                    left_out = crate::provider::settings::settings!(@left_out $kind)
                    $(, applies = crate::provider::dialect::CodecSetting::$setting)?
                )]
                $field_vis $field: $crate::provider::settings::settings!(@type $ty, $kind $(($inner))?),
            )*
        }

        impl $crate::provider::settings::Patch for $patch {
            fn overlay(&self, _higher: &Self) -> Self {
                Self {
                    $($($flat: $crate::provider::settings::Patch::overlay(&self.$flat, &_higher.$flat),)*)?
                    $($field: $crate::provider::settings::settings!(@overlay self.$field, _higher.$field, $kind $(($inner))?),)*
                }
            }

            fn carried(
                &self,
                _codec: skyhook_display::provider::CodecName,
                _withheld: &[$crate::provider::dialect::CodecSetting],
            ) -> Self {
                Self {
                    $($($flat: $crate::provider::settings::Patch::carried(&self.$flat, _codec, _withheld),)*)?
                    $($field: $crate::provider::settings::settings!(
                        @carried self.$field, _codec, _withheld $(, $setting)?
                    ),)*
                }
            }

            fn foreign(
                &self,
                _codecs: &[skyhook_display::provider::CodecName],
                _withheld: &[$crate::provider::dialect::CodecSetting],
            ) -> Option<$crate::provider::dialect::CodecSetting> {
                None
                    $($(.or_else(|| $crate::provider::settings::Patch::foreign(&self.$flat, _codecs, _withheld)))*)?
                    $($(.or_else(|| {
                        let carriers =
                            $crate::provider::settings::settings!(@carriers _withheld, $setting);
                        let setting = $crate::provider::dialect::CodecSetting::$setting;
                        (!self.$field.admitted(_codecs, carriers)).then_some(setting)
                    }))?)*
            }
        }

        impl $crate::provider::settings::Settings for $config {
            type Patch = $patch;

            fn resolve(_patch: &Self::Patch) -> Result<Self, $crate::provider::settings::MissingSetting> {
                Ok(Self {
                    $($($flat: <$flat_ty as $crate::provider::settings::Settings>::resolve(&_patch.$flat)?,)*)?
                    $($field: $crate::provider::settings::settings!(@resolve _patch.$field, $field, $kind $(($inner))?),)*
                })
            }
        }
    };
    (@type $ty:ty, object($inner:ty)) => {
        $crate::provider::settings::Setting<Option<<$inner as $crate::provider::settings::Settings>::Patch>>
    };
    (@type $ty:ty, optional($inner:ty)) => { $crate::provider::settings::Setting<$inner> };
    (@type $ty:ty, $kind:ident) => { $crate::provider::settings::Setting<$ty> };
    (@left_out required) => { skyhook_base::decode::LeftOut::Elsewhere };
    (@left_out $kind:ident) => { skyhook_base::decode::LeftOut::Allowed };
    (@overlay $lower:expr, $higher:expr, object($inner:ty)) => { $lower.overlay_object(&$higher) };
    (@overlay $lower:expr, $higher:expr, $kind:ident $(($inner:ty))?) => { $lower.overlay(&$higher) };
    (@resolve $value:expr, $field:ident, required) => { $value.required(stringify!($field))? };
    (@resolve $value:expr, $field:ident, optional($inner:ty)) => { $value.optional() };
    (@resolve $value:expr, $field:ident, default) => { $value.or_default() };
    (@resolve $value:expr, $field:ident, object($inner:ty)) => { $value.resolve_object::<$inner>()? };
    (@carried $value:expr, $codec:ident, $withheld:ident) => { $value.clone() };
    (@carried $value:expr, $codec:ident, $withheld:ident, $setting:ident) => {
        $value.carried($codec, $crate::provider::settings::settings!(@carriers $withheld, $setting))
    };
    (@carriers $withheld:ident, $setting:ident) => {
        $crate::provider::dialect::CodecSetting::$setting
            .carriers()
            .unless($crate::provider::dialect::CodecSetting::$setting, $withheld)
    };
}

pub(crate) use settings;

settings! {
    /// Settings for a dialect with no request-specific fields.
    #[derive(Default)]
    pub struct Empty => EmptyPatch {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    settings! {
        struct Example => ExamplePatch {
            name: String => required, label = "Name",
            #[serde(default)]
            enabled: bool => default, label = "Enabled",
            #[serde(default)]
            tags: Vec<String> => default, label = "Tags",
            #[serde(default)]
            tenant: Option<String> => default, label = "Tenant",
            #[serde(default, skip_serializing_if = "Nullable::is_default")]
            level: Nullable<String> => default, label = "Level",
            #[serde(default, skip_serializing_if = "Option::is_none")]
            role: Option<String> => optional(String), label = "Role",
        }
    }

    /// Left out, a setting keeps its default; null sends nothing where nothing is a
    /// choice and is refused where it is not; a value replaces the default; an
    /// unknown field is refused.
    #[test]
    fn left_out_keeps_the_default_null_sends_nothing_and_values_replace_it() {
        let read =
            |yaml: &str| Example::resolve(&skyhook_config::yaml::parse(yaml).unwrap()).unwrap();
        let left_out = read("name: n");
        assert_eq!(left_out.level.or(Some("auto".into())), Some("auto".into()));
        assert_eq!(left_out.role, None);
        let chosen = read("name: n\nlevel: detailed\nrole: user");
        assert_eq!(
            chosen.level.or(Some("auto".into())),
            Some("detailed".into())
        );
        assert_eq!(chosen.role.as_deref(), Some("user"));
        let null = read("name: n\nlevel: null");
        assert_eq!(null.level.or(Some("auto".into())), None);
        assert!(skyhook_config::yaml::parse::<ExamplePatch>("role: null").is_err());
        for input in [
            json!({"enabled": null}),
            json!({"tags": null}),
            json!({"name": null}),
            json!({"unknown": true}),
        ] {
            assert!(crate::tests::decode::<ExamplePatch>(input).is_err());
        }
        // A settings type without fields is an empty object, not an open map.
        assert!(crate::tests::decode::<EmptyPatch>(json!({"extra": 1})).is_err());
        assert_eq!(Empty::resolve(&EmptyPatch::default()).unwrap(), Empty {});
        let lower: ExamplePatch = skyhook_config::yaml::parse("level: null").unwrap();
        let higher: ExamplePatch = skyhook_config::yaml::parse("level: concise").unwrap();
        let merged = Example::resolve(
            &lower
                .overlay(&higher)
                .overlay(&skyhook_config::yaml::parse("name: n").unwrap()),
        )
        .unwrap();
        assert_eq!(merged.level, Nullable::Value("concise".into()));
        for yaml in [
            "level: null\n",
            "level: detailed\nrole: user\n",
            "enabled: false\ntags: []\ntenant: null\n",
        ] {
            let patch: ExamplePatch = skyhook_config::yaml::parse(yaml).unwrap();
            assert_eq!(skyhook_config::yaml::to_string(&patch).unwrap(), yaml);
        }
    }

    #[test]
    fn presence_survives_roundtrip_and_resolution_waits_for_overlay() {
        let lower: ExamplePatch = crate::tests::decode(json!({
            "name": "inherited", "enabled": true, "tags": ["old"], "tenant": "old"
        }))
        .unwrap();
        let explicit = json!({"enabled": false, "tags": [], "tenant": null});
        let higher: ExamplePatch = crate::tests::decode(explicit.clone()).unwrap();
        assert_eq!(serde_json::to_value(&higher).unwrap(), explicit);
        assert_eq!(Example::resolve(&higher).unwrap_err().name, "name");
        let merged = lower.overlay(&higher);
        let resolved = Example::resolve(&merged).unwrap();
        assert_eq!(resolved.name, "inherited");
        assert!(!resolved.enabled);
        assert!(resolved.tags.is_empty());
        assert_eq!(resolved.tenant, None);
        assert_eq!(merged.overlay(&ExamplePatch::default()), merged);
        assert_eq!(
            serde_json::to_value(ExamplePatch::default()).unwrap(),
            json!({})
        );
    }
}
