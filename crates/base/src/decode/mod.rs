//! Decoding configuration: one typed walk over a document's [`Node`]s that refuses each
//! bad value where it is written and goes on, so a run reports every refusal at once.
//!
//! A struct derives [`Decode`] and [`Fields`] with [`derive@Decode`]. A type spelled as a
//! string decodes through its `FromStr` with [`decode_from_str!`]; `NamedEnum` and
//! `string_newtype!` types decode that way already. Each type that decodes a value also
//! describes it as a [`Shape`].

use std::fmt;

mod describe;
mod node;
mod std_impls;

pub use describe::{
    Applies, Choice, Field, Group, LeftOut, Named, Names, Record, SecretSource, Shape,
    SourceChoice, Sources, Tagged, Variant, Writing, kept_place, kept_secret, moved_secret,
};
pub use node::{Entry, Map, Node, Number, Source, Value};
pub use skyhook_macros::Decode;

use crate::{enums::NamedEnum, machine::MachineId};

/// One step from a value to one within it: a key, written as text, or an index, as a
/// number.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
#[serde(untagged)]
pub enum Segment {
    Key(String),
    Index(usize),
}

/// The steps from a document's root to a value.
#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct Path(pub Vec<Segment>);

/// `providers.local.models[0]`, or `.` at the root.
impl fmt::Display for Path {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.0.is_empty() {
            return formatter.write_str(".");
        }
        for (index, segment) in self.0.iter().enumerate() {
            match segment {
                Segment::Key(key) if index == 0 => formatter.write_str(key)?,
                Segment::Key(key) => write!(formatter, ".{key}")?,
                Segment::Index(item) => write!(formatter, "[{item}]")?,
            }
        }
        Ok(())
    }
}

/// A refused value: where it is written, its path, and why.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Diagnostic {
    pub at: Source,
    pub path: Path,
    pub message: String,
}

impl Diagnostic {
    /// `` `path`: message ``, the path left out at the root.
    pub fn located(&self) -> String {
        match self.path.0.is_empty() {
            true => self.message.clone(),
            false => format!("`{}`: {}", self.path, self.message),
        }
    }
}

/// `` file:line:column: `path`: message ``.
impl fmt::Display for Diagnostic {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}: {}", self.at, self.located())
    }
}

/// Every refusal of a run, by file and then position.
#[derive(Clone, Debug, Default, PartialEq, Eq, thiserror::Error)]
pub struct Diagnostics(pub Vec<Diagnostic>);

/// One refusal per line.
impl fmt::Display for Diagnostics {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, diagnostic) in self.0.iter().enumerate() {
            if index > 0 {
                formatter.write_str("\n")?;
            }
            diagnostic.fmt(formatter)?;
        }
        Ok(())
    }
}

/// What the process decoding a document may consult on the document's behalf.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Reach {
    /// Its own environment, files and commands: the document is the process's own.
    #[default]
    Process,
    /// Only what the document writes: its author may not have the process read anything
    /// for it.
    Document,
}

/// Who writes a document a host layers, most trusted first: the host's operator, whose
/// entries the session's user may name but neither read nor change, or the session's
/// user. A host whose documents are all its user's own writes each as
/// [`User`](Self::User).
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, NamedEnum,
)]
#[serde(rename_all = "snake_case")]
pub enum Layer {
    System,
    #[default]
    User,
}

/// The walk's place in the document and what it has refused.
#[derive(Debug, Default)]
pub struct Context {
    path: Vec<Segment>,
    diagnostics: Vec<Diagnostic>,
    reach: Reach,
    bound: Vec<Bound>,
}

/// The values within the one `path` leads to, each read on the machine `machine` alone,
/// which its writer owns: that machine reads what they name as it reads its own.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Bound {
    pub path: Path,
    pub machine: MachineId,
}

impl Context {
    /// A walk of a document that may have the process consult what `reach` allows for
    /// a value its user writes, but within each of `bound`.
    pub fn reaching(reach: Reach, bound: Vec<Bound>) -> Self {
        Self {
            reach,
            bound,
            ..Self::default()
        }
    }

    /// The machine the value at the walk's place is read on alone, where it is
    /// [bound](Bound) to one.
    pub fn bound(&self) -> Option<MachineId> {
        let within = |bound: &&Bound| self.path.starts_with(&bound.path.0);
        self.bound.iter().find(within).map(|bound| bound.machine)
    }

    /// What the process may consult for `node`: anything for a value the system's layer
    /// writes, and for one its user writes what the walk allows, or anything where the
    /// value is [bound](Bound) to a machine, which consults it for itself.
    pub fn reach(&self, node: &Node) -> Reach {
        match node.at.layer {
            Layer::System => Reach::Process,
            Layer::User if self.bound().is_some() => Reach::Process,
            Layer::User => self.reach,
        }
    }

    /// Refuse `node` at the walk's place.
    pub fn error(&mut self, node: &Node, message: impl fmt::Display) {
        self.report(&node.at, Vec::new(), message);
    }

    /// Refuse the value `path` leads to from `node`, at the nearest value written.
    pub fn error_within(&mut self, node: &Node, path: Vec<Segment>, message: impl fmt::Display) {
        let at = node.locate(&path).at.clone();
        self.report(&at, path, message);
    }

    fn report(&mut self, at: &Source, within: Vec<Segment>, message: impl fmt::Display) {
        let mut path = self.path.clone();
        path.extend(within);
        self.diagnostics.push(Diagnostic {
            at: at.clone(),
            path: Path(path),
            message: message.to_string(),
        });
    }

    /// Refuse `node` as not the kind of value `expected` names.
    pub fn expected(&mut self, node: &Node, expected: &str) {
        self.error(
            node,
            format_args!("expected {expected}, found {}", node.kind()),
        );
    }

    /// Run `decode` one step further into the document.
    pub fn within<R>(&mut self, segment: Segment, decode: impl FnOnce(&mut Self) -> R) -> R {
        self.path.push(segment);
        let decoded = decode(self);
        self.path.pop();
        decoded
    }

    /// How many refusals the walk has made, to tell whether a value decoded cleanly.
    pub fn refusals(&self) -> usize {
        self.diagnostics.len()
    }

    /// Whether anything refused lies on `path` or within it: what `path` names did not
    /// wholly decode, so a check of it would only repeat that.
    pub fn refused_at(&self, path: &[Segment]) -> bool {
        let related = |refused: &[Segment]| refused.starts_with(path) || path.starts_with(refused);
        self.diagnostics
            .iter()
            .any(|diagnostic| related(&diagnostic.path.0))
    }

    /// `value`, unless anything was refused on the way to it.
    pub fn finish<T>(mut self, value: Option<T>) -> Result<T, Diagnostics> {
        match value {
            Some(value) if self.diagnostics.is_empty() => Ok(value),
            _ => {
                self.diagnostics.sort_by(|first, second| {
                    let place = |at: &Source| (at.file.clone(), at.line, at.column);
                    place(&first.at).cmp(&place(&second.at))
                });
                Err(Diagnostics(self.diagnostics))
            }
        }
    }
}

/// A value decoded from a node of a configuration document.
pub trait Decode: Sized {
    /// Whether the value is a mapping of entries by name, which a later layer of a
    /// document replaces one entry at a time.
    const NAMED: bool = false;

    /// What null decodes as.
    const NULL: Null = Null::Refused;

    /// The value, or `None` once the context holds why not.
    fn decode(node: &Node, cx: &mut Context) -> Option<Self>;

    /// What a field left out decodes as; `None` requires the field.
    fn absent() -> Option<Self> {
        None
    }

    /// What a document whose user's values the process may consult as `reach` allows
    /// may write for the type, null aside.
    fn describe(reach: Reach) -> Shape;
}

/// What null decodes as, for a type.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Null {
    /// Nothing: null is refused.
    Refused,
    /// What leaving the value out decodes as.
    LeftOut,
    /// A value of its own, apart from leaving the value out.
    Distinct,
}

/// A type read from some of a mapping's keys, which a containing type may share.
pub trait Fields: Sized {
    /// The keys `map` may hold for this type; a tag among them can choose the rest.
    fn keys(map: &Map, keys: &mut Vec<&'static str>);

    /// The keys this type always reads whose values are named entries
    /// ([`Decode::NAMED`]).
    fn named(_names: &mut Vec<&'static str>) {}

    /// Add the fields this type reads, as [`Decode::describe`] describes them, to
    /// `record`.
    fn describe_fields(reach: Reach, record: &mut Record);

    /// The value from `map`, the mapping `node` holds. A key this type requires and
    /// `map` lacks is added to `missing`, for the containing mapping to report.
    fn decode_fields(
        node: &Node,
        map: &Map,
        cx: &mut Context,
        missing: &mut Vec<&'static str>,
    ) -> Option<Self>;
}

/// A flattened optional group is present when any of its keys is.
impl<T: Fields> Fields for Option<T> {
    fn keys(map: &Map, keys: &mut Vec<&'static str>) {
        T::keys(map, keys);
    }

    fn named(names: &mut Vec<&'static str>) {
        T::named(names);
    }

    /// The group may be left out whole: a field it requires is refused only beside
    /// another of the group's.
    fn describe_fields(reach: Reach, record: &mut Record) {
        let mut group = Record::default();
        T::describe_fields(reach, &mut group);
        let keys = Vec::from_iter(group.fields.iter().map(|field| field.key.clone()));
        for field in &mut group.fields {
            if field.left_out == LeftOut::Refused {
                let others = keys.iter().filter(|key| **key != field.key).cloned();
                field.left_out = LeftOut::RefusedWith(others.collect());
            }
        }
        record.append(group, None);
    }

    fn decode_fields(
        node: &Node,
        map: &Map,
        cx: &mut Context,
        missing: &mut Vec<&'static str>,
    ) -> Option<Self> {
        let mut keys = Vec::new();
        T::keys(map, &mut keys);
        match keys.iter().any(|key| map.contains(key)) {
            true => T::decode_fields(node, map, cx, missing).map(Some),
            false => Some(None),
        }
    }
}

/// The keys of a mapping decoded as `T` whose values are named entries, which a host
/// layering documents of `T` replaces one entry at a time.
pub fn named_keys<T: Fields>() -> Vec<&'static str> {
    let mut names = Vec::new();
    T::named(&mut names);
    names
}

/// A mapping decoded as `T`: every key it does not take and every key it lacks refused
/// together.
pub fn decode_mapping<T: Fields>(node: &Node, cx: &mut Context) -> Option<T> {
    let Some(map) = node.as_map() else {
        cx.expected(node, "a mapping");
        return None;
    };
    let mut keys = Vec::new();
    T::keys(map, &mut keys);
    let mut seen = Vec::new();
    keys.retain(|key| {
        !seen.contains(key) && {
            seen.push(*key);
            true
        }
    });
    for (key, entry) in map.iter().filter(|(key, _)| !keys.contains(&key.as_str())) {
        let message = format!("unknown field `{key}`, expected one of {}", one_of(&keys));
        cx.within(Segment::Key(key.clone()), |cx| {
            cx.report(&entry.at, Vec::new(), message)
        });
    }
    let mut missing = Vec::new();
    let value = T::decode_fields(node, map, cx, &mut missing);
    match missing[..] {
        [] => {}
        [field] => cx.error(node, format_args!("missing required field `{field}`")),
        _ => cx.error(
            node,
            format_args!("missing required fields {}", one_of(&missing)),
        ),
    }
    value.filter(|_| missing.is_empty())
}

/// The entry `key` of `map` decoded as `T`, `T`'s absence when it is left out, or else
/// added to `missing`.
pub fn field<T: Decode>(
    map: &Map,
    key: &'static str,
    cx: &mut Context,
    missing: &mut Vec<&'static str>,
) -> Option<T> {
    field_with(map, key, cx, missing, T::decode)
}

/// [`field`], the entry decoded by `decode` in place of `T`'s own decoding.
pub fn field_with<T: Decode>(
    map: &Map,
    key: &'static str,
    cx: &mut Context,
    missing: &mut Vec<&'static str>,
    decode: impl FnOnce(&Node, &mut Context) -> Option<T>,
) -> Option<T> {
    match map.get(key) {
        Some(node) => cx.within(Segment::Key(key.to_owned()), |cx| decode(node, cx)),
        None => T::absent().or_else(|| {
            missing.push(key);
            None
        }),
    }
}

/// A string `node` parsed as `T`, its refusal reported at the node.
pub fn parse<T: std::str::FromStr<Err: fmt::Display>>(node: &Node, cx: &mut Context) -> Option<T> {
    let Some(text) = node.as_str() else {
        cx.expected(node, "a string");
        return None;
    };
    text.parse().map_err(|error| cx.error(node, error)).ok()
}

/// `node` decoded as the `W` that `T` converts from, a refused conversion reported at it.
pub fn via<W: Decode, T: TryFrom<W, Error: fmt::Display>>(
    node: &Node,
    cx: &mut Context,
) -> Option<T> {
    let written = W::decode(node, cx)?;
    T::try_from(written)
        .map_err(|error| cx.error(node, error))
        .ok()
}

/// A mapping whose only key names which of `names` it holds, the value decoded by
/// `decode` at that key.
pub fn variant<T>(
    node: &Node,
    cx: &mut Context,
    names: &[&str],
    decode: impl FnOnce(&str, &Node, &mut Context) -> Option<T>,
) -> Option<T> {
    let entry = match node.as_map() {
        Some(map) if map.len() == 1 => map.iter().next(),
        _ => None,
    };
    let Some((key, entry)) = entry else {
        let found = match node.as_map() {
            Some(map) => format!("{} keys", map.len()),
            None => node.kind().to_owned(),
        };
        let names = one_of(names);
        cx.error(
            node,
            format_args!("expected a mapping with exactly one of {names}, found {found}"),
        );
        return None;
    };
    cx.within(Segment::Key(key.clone()), |cx| {
        if names.contains(&key.as_str()) {
            return decode(key, &entry.value, cx);
        }
        let message = format!("unknown variant `{key}`, expected one of {}", one_of(names));
        cx.report(&entry.at, Vec::new(), message);
        None
    })
}

/// Names as a refusal lists what it would accept: `` `a`, `b`, `c` ``.
pub fn one_of<T: fmt::Display>(names: impl IntoIterator<Item = T>) -> String {
    let names = names.into_iter().map(|name| format!("`{name}`"));
    names.collect::<Vec<_>>().join(", ")
}

/// What a refused name could have been instead, as its refusal ends.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Expected<T>(pub Vec<T>);

impl<T: fmt::Display> fmt::Display for Expected<T> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0.is_empty() {
            true => formatter.write_str("and none is configured"),
            false => write!(formatter, "expected one of {}", one_of(&self.0)),
        }
    }
}

/// Decode each type from a string node through its `FromStr`.
#[macro_export]
macro_rules! decode_from_str {
    ($($type:ty),+ $(,)?) => {$(
        impl $crate::decode::Decode for $type {
            fn decode(
                node: &$crate::decode::Node,
                cx: &mut $crate::decode::Context,
            ) -> ::std::option::Option<Self> {
                $crate::decode::parse(node, cx)
            }

            fn describe(_: $crate::decode::Reach) -> $crate::decode::Shape {
                $crate::decode::Shape::Text
            }
        }
    )+};
}

/// `node` as the JSON value it writes.
pub fn json(node: &Node) -> serde_json::Value {
    match &node.value {
        Value::Null => serde_json::Value::Null,
        Value::Bool(value) => (*value).into(),
        Value::Number(Number::Unsigned(value)) => (*value).into(),
        Value::Number(Number::Signed(value)) => (*value).into(),
        Value::Number(Number::Float(value)) => (*value).into(),
        Value::Str(text) => text.as_str().into(),
        Value::Seq(items) => items.iter().map(json).collect(),
        Value::Map(map) => {
            let entries = map
                .iter()
                .map(|(key, entry)| (key.clone(), json(&entry.value)));
            serde_json::Value::Object(entries.collect())
        }
    }
}

/// Decode `$type` as the `$written` it converts from, fallibly or not.
#[macro_export]
macro_rules! decode_via {
    ($type:ty => $written:ty) => {
        impl $crate::decode::Decode for $type {
            const NULL: $crate::decode::Null = <$written as $crate::decode::Decode>::NULL;

            fn decode(
                node: &$crate::decode::Node,
                cx: &mut $crate::decode::Context,
            ) -> ::std::option::Option<Self> {
                $crate::decode::via::<$written, Self>(node, cx)
            }

            fn describe(reach: $crate::decode::Reach) -> $crate::decode::Shape {
                <$written as $crate::decode::Decode>::describe(reach)
            }
        }
    };
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeMap, path::Path, sync::Arc};

    use super::*;

    /// `value` as a document of `file`, each value on the next line in document order.
    fn node(file: &str, value: serde_json::Value) -> Node {
        fn build(value: serde_json::Value, file: &Arc<Path>, line: &mut u64) -> Node {
            *line += 1;
            let at = Source {
                file: Some(file.clone()),
                line: *line,
                column: 1,
                layer: Layer::User,
            };
            let value = match value {
                serde_json::Value::Null => Value::Null,
                serde_json::Value::Bool(value) => Value::Bool(value),
                serde_json::Value::Number(number) => {
                    Value::Number(match (number.as_u64(), number.as_i64(), number.as_f64()) {
                        (Some(value), ..) => Number::Unsigned(value),
                        (_, Some(value), _) => Number::Signed(value),
                        (.., value) => Number::Float(value.unwrap_or_default()),
                    })
                }
                serde_json::Value::String(text) => Value::Str(text),
                serde_json::Value::Array(items) => Value::Seq(Vec::from_iter(
                    items.into_iter().map(|item| build(item, file, line)),
                )),
                serde_json::Value::Object(entries) => {
                    let mut map = Map::default();
                    for (key, value) in entries {
                        let value = build(value, file, line);
                        let at = value.at.clone();
                        map.insert(key, Entry { at, value });
                    }
                    Value::Map(map)
                }
            };
            Node { value, at }
        }
        build(value, &Path::new(file).into(), &mut 0)
    }

    #[derive(Debug, PartialEq, Decode)]
    struct Limits {
        max_context: std::num::NonZeroU64,
        max_output: std::num::NonZeroU64,
    }

    #[derive(Debug, PartialEq, Decode)]
    #[decode(check = "Model::check")]
    struct Model {
        model: String,
        #[serde(flatten)]
        limits: Limits,
        #[serde(default)]
        tags: Vec<String>,
        hint: Option<String>,
        #[decode(source)]
        at: Source,
    }

    impl Model {
        fn check(&mut self, node: &Node, cx: &mut Context) {
            if self.limits.max_output >= self.limits.max_context {
                let path = vec![Segment::Key("max_output".into())];
                cx.error_within(node, path, "max_output must be smaller than max_context");
            }
        }
    }

    #[derive(Debug, PartialEq, Decode)]
    #[decode(tag = "kind")]
    #[serde(rename_all = "snake_case")]
    enum Figure {
        Square(Side),
        Circle { radius: u8 },
    }

    #[derive(Debug, PartialEq, Decode)]
    struct Side {
        side: u8,
    }

    fn decode<T: Decode>(value: serde_json::Value) -> Result<T, Vec<String>> {
        let mut cx = Context::default();
        let decoded = T::decode(&node("f.yaml", value), &mut cx);
        cx.finish(decoded)
            .map_err(|diagnostics| diagnostics.0.iter().map(ToString::to_string).collect())
    }

    #[test]
    fn mappings_take_their_fields_flattened_groups_defaults_and_where_they_are() {
        let model = decode::<Model>(serde_json::json!({
            "model": "m", "max_context": 8, "max_output": 2,
        }))
        .unwrap();
        assert_eq!(model.limits.max_output.get(), 2);
        assert_eq!((model.tags.len(), model.hint), (0, None));
        assert_eq!(model.at.to_string(), "f.yaml:1:1");
        let figures = decode::<Vec<Figure>>(serde_json::json!([
            {"kind": "square", "side": 2}, {"kind": "circle", "radius": 3},
        ]));
        assert_eq!(
            figures.unwrap(),
            [
                Figure::Square(Side { side: 2 }),
                Figure::Circle { radius: 3 }
            ]
        );
    }

    /// One run refuses every bad value, each where it is written, in document order.
    #[test]
    fn every_refusal_is_reported_at_its_value() {
        let refused = decode::<Vec<Model>>(serde_json::json!([
            {"model": "m", "max_context": 2, "max_output": 4, "tagz": []},
            {"model": 1, "hint": "h"},
            {"max_context": 4, "max_output": 2, "model": "m", "tags": ["a", 2]},
        ]))
        .unwrap_err();
        let keys = one_of(["model", "max_context", "max_output", "tags", "hint"]);
        assert_eq!(
            refused,
            [
                "f.yaml:5:1: `[0].max_output`: max_output must be smaller than max_context".into(),
                format!("f.yaml:6:1: `[0].tagz`: unknown field `tagz`, expected one of {keys}"),
                "f.yaml:7:1: `[1]`: missing required fields `max_context`, `max_output`".into(),
                "f.yaml:8:1: `[1].model`: expected a string, found a number".into(),
                "f.yaml:16:1: `[2].tags[1]`: expected a string, found a number".into(),
            ]
        );
        let limits = decode::<Model>(serde_json::json!({
            "model": "m", "max_context": 2, "max_output": 4,
        }));
        assert_eq!(
            limits.unwrap_err(),
            ["f.yaml:4:1: `max_output`: max_output must be smaller than max_context"]
        );
    }

    #[test]
    fn a_tag_chooses_the_keys_its_variant_takes() {
        assert_eq!(
            decode::<Figure>(serde_json::json!({"kind": "circle", "side": 1})).unwrap_err(),
            [
                "f.yaml:1:1: missing required field `radius`",
                "f.yaml:3:1: `side`: unknown field `side`, expected one of `kind`, `radius`",
            ]
        );
        assert_eq!(
            decode::<Figure>(serde_json::json!({"kind": "oval"})).unwrap_err(),
            ["f.yaml:2:1: `kind`: unknown variant `oval`, expected one of `square`, `circle`"]
        );
        assert_eq!(
            decode::<Figure>(serde_json::json!({"side": 1})).unwrap_err(),
            ["f.yaml:1:1: missing required field `kind`"]
        );
    }

    #[derive(Debug, Decode)]
    #[expect(dead_code, reason = "only its description is read")]
    struct Drawing {
        #[decode(label = "Title")]
        title: String,
        #[decode(flatten, group = "Size")]
        limits: Limits,
        #[serde(default)]
        #[decode(label = "Tags")]
        tags: Vec<String>,
        hint: Option<String>,
        #[decode(label = "Layer")]
        layer: Layer,
        #[decode(applies = users())]
        owner: Option<String>,
        #[decode(key_label = "Name")]
        sizes: BTreeMap<String, u8>,
        #[decode(flatten, group = "Frame")]
        frame: Option<Frame>,
        #[decode(flatten)]
        figure: Figure,
    }

    #[derive(Debug, Decode)]
    #[expect(dead_code, reason = "only its description is read")]
    struct Frame {
        width: u8,
        #[serde(default)]
        border: bool,
    }

    fn users() -> Applies {
        let values = vec!["user".into()];
        Applies {
            key: "layer".into(),
            values,
            null: None,
        }
    }

    /// A record describes each field it reads with what leaving it out does, where null
    /// is no choice of its own as leaving it out, a flattened group in its group, one the
    /// record may leave out whole with what it requires once any of it is written, and a
    /// flattened tag by its variants. Narrowed to some values of a key, it keeps what
    /// applies under them, and the key offers them alone.
    #[test]
    fn a_described_record_gives_each_fields_states_default_and_variants() {
        let Shape::Record(mut drawing) = Drawing::describe(Reach::Process) else {
            panic!("a struct is described as a record");
        };
        let field = |key: &str, label: Option<&str>, group: Option<&str>, left_out, shape| {
            let (label, group) = (label.map(Into::into), group.map(Into::into));
            let (key, null, applies) = (String::from(key), false, None);
            Field {
                key,
                label,
                group,
                left_out,
                null,
                applies,
                shape,
                text: Writing::Machine,
            }
        };
        let limit = Shape::Integer {
            min: 1,
            max: u64::MAX,
        };
        let byte = Shape::Integer { min: 0, max: 255 };
        let layers = Shape::Enum(vec![Named::new("system"), Named::new("user")]);
        let text = || Shape::Text;
        let (size, frame, title) = (Some("Size"), Some("Frame"), Some("Title"));
        let tags = Shape::List {
            item: Box::new(text()),
            empty: true,
        };
        let sizes = Shape::Map {
            key: Some("Name".into()),
            names: None,
            value: Box::new(byte.clone()),
            ordered: false,
            called: None,
        };
        let empty = |value| LeftOut::Default(value);
        assert_eq!(
            drawing.fields,
            [
                field("title", title, None, LeftOut::Refused, text()),
                field("max_context", None, size, LeftOut::Refused, limit.clone()),
                field("max_output", None, size, LeftOut::Refused, limit),
                field(
                    "tags",
                    Some("Tags"),
                    None,
                    empty(serde_json::json!([])),
                    tags
                ),
                field("hint", None, None, LeftOut::Allowed, text()),
                field("layer", Some("Layer"), None, LeftOut::Refused, layers),
                Field {
                    applies: Some(users()),
                    ..field("owner", None, None, LeftOut::Allowed, text())
                },
                field("sizes", None, None, LeftOut::Refused, sizes),
                field(
                    "width",
                    None,
                    frame,
                    LeftOut::RefusedWith(vec!["border".into()]),
                    byte
                ),
                field("border", None, frame, empty(false.into()), Shape::Bool),
            ]
        );
        let tag = drawing.tag.as_ref().unwrap();
        let variants = tag.variants.iter().map(|variant| {
            let keys = variant.record.fields.iter().map(|field| field.key.as_str());
            (variant.name.as_str(), Vec::from_iter(keys))
        });
        assert_eq!(tag.key, "kind");
        assert_eq!(
            Vec::from_iter(variants),
            [("square", vec!["side"]), ("circle", vec!["radius"])]
        );
        drawing.narrow("layer", &["system"], &[]);
        assert!(drawing.fields.iter().all(|field| field.key != "owner"));
        let layer = drawing.field_mut("layer");
        assert_eq!(layer.left_out, LeftOut::Default("system".into()));
        assert_eq!(layer.shape, Shape::Enum(vec![Named::new("system")]));
    }

    /// A secret a value writes as its value reads as no more than that it is there, one
    /// written as its source as that source, or with its sources concealed too as that
    /// source's kind alone; a write of what was read is given back the value held in its
    /// place, or at the place it names as a pair holding it is renamed, and one keeping a
    /// secret where none is held is refused there.
    #[test]
    fn a_secret_reads_back_kept_and_a_write_of_that_keeps_the_value_held() {
        let field = |key: &str, shape| Field {
            key: key.into(),
            label: None,
            group: None,
            left_out: LeftOut::Allowed,
            null: false,
            applies: None,
            shape,
            text: Writing::Machine,
        };
        let sources = || {
            vec![SourceChoice::new(
                SecretSource::Env,
                "Environment",
                Shape::Text,
            )]
        };
        let secret = || Shape::Secret(Sources::Any(sources()));
        let headers = Shape::Map {
            key: None,
            names: None,
            value: Box::new(secret()),
            ordered: false,
            called: None,
        };
        let shape = Shape::Record(Record {
            fields: vec![field("key", secret()), field("headers", headers)],
            ..Record::default()
        });
        let held = serde_json::json!({
            "key": "sk-held",
            "headers": {"a": "x-held", "b": {"env": "B"}},
            "note": "plain",
        });
        let mut read = held.clone();
        shape.conceal(&mut read);
        let kept = kept_secret();
        let concealed = serde_json::json!({
            "key": kept,
            "headers": {"a": kept, "b": {"env": "B"}},
            "note": "plain",
        });
        assert_eq!(read, concealed);
        let mut kinds = held.clone();
        shape.conceal_sources(&mut kinds);
        let kinds_only = serde_json::json!({
            "key": kept,
            "headers": {"a": kept, "b": {"env": true}},
            "note": "plain",
        });
        assert_eq!(kinds, kinds_only);
        shape.reveal(&mut read, Some(&held)).unwrap();
        assert_eq!(read, held);
        let mut unheld = concealed.clone();
        unheld["headers"]["c"] = kept;
        let refused = shape.reveal(&mut unheld, Some(&held)).unwrap_err();
        let at = Path(vec![
            Segment::Key("headers".into()),
            Segment::Key("c".into()),
        ]);
        assert_eq!(refused, std::slice::from_ref(&at));
        let mut renamed = concealed.clone();
        let from = |name: &str| [Segment::Key("headers".into()), Segment::Key(name.into())];
        renamed["headers"] = serde_json::json!({"c": moved_secret(&from("a")), "b": {"env": "B"}});
        shape.reveal(&mut renamed, Some(&held)).unwrap();
        assert_eq!(renamed["headers"]["c"], "x-held");
        renamed["headers"]["c"] = moved_secret(&from("gone"));
        assert_eq!(shape.reveal(&mut renamed, Some(&held)).unwrap_err(), [at]);
    }
}
