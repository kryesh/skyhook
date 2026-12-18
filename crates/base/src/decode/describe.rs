//! What a document may write for a value, as the type that decodes the value describes
//! it, so that a form can be drawn from the description alone.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{Path, Segment};

/// What a document may write for a value.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Shape {
    Record(Record),
    /// A mapping whose one key names which of the choices it holds.
    OneOf(Vec<Choice>),
    /// A value of any one of the shapes, which differ in the kind of value written.
    Either(Vec<Shape>),
    /// A mapping of entries by name; `key` is what people call the names, `names` what
    /// each name names where it names another entry, and `called` one entry, as people add
    /// one. Where `ordered`, the order its entries are written in is part of what it says.
    Map {
        key: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        names: Option<Names>,
        value: Box<Shape>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        ordered: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        called: Option<String>,
    },
    /// A list of items, which holds none only where `empty`.
    List {
        item: Box<Shape>,
        empty: bool,
    },
    Text,
    /// A text that names another entry of the configuration.
    Names(Names),
    Integer {
        min: u64,
        max: u64,
    },
    Bool,
    Enum(Vec<Named>),
    /// An enum of these names and of those the host the value is written for declares
    /// beside them, which [`Shape::declare`] adds.
    Open(Vec<Named>),
    /// A secret: its value written as text, or a mapping whose one key names which of
    /// its sources it is read from. Read back, a value written as text reads as
    /// [`kept_secret`], and a write of that keeps the value it holds.
    Secret(Sources),
}

/// What a text naming another entry names.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Names {
    /// A configured model, as `provider/model`.
    Model,
    /// A target, a machine its host links among them.
    Target,
    /// A target a connection may jump through.
    Jump,
}

/// What a secret may be read from besides its value.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Sources {
    /// Nothing: it is written as its value.
    None,
    /// Any of these.
    Any(Vec<SourceChoice>),
    /// Any of these only in an entry bound to a machine its writer owns, which reads it
    /// as its own.
    Bound(Vec<SourceChoice>),
}

/// Where a secret may be read from besides its value, written as the key of the mapping
/// that names it: the one spelling of those keys, which configuration is read and written by
/// and every front end offers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, crate::enums::NamedEnum)]
#[serde(rename_all = "snake_case")]
pub enum SecretSource {
    /// An environment variable, by its name.
    Env,
    /// What a command prints.
    Command,
    /// A private file, by its path.
    File,
}

/// A source a secret may be read from: which, its words, and the shape of what it reads.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SourceChoice {
    pub name: SecretSource,
    pub label: String,
    pub shape: Shape,
}

impl SourceChoice {
    pub fn new(name: SecretSource, label: &str, shape: Shape) -> Self {
        Self {
            name,
            label: label.to_owned(),
            shape,
        }
    }
}

/// What a secret written as its value reads as in its place, and what a write gives in
/// its place to keep that value: no secret's value is read back.
#[must_use]
pub fn kept_secret() -> Value {
    serde_json::json!({"set": true})
}

/// What a write gives in a secret's place to keep the value the row it replaces holds at
/// `from`, another place within that row: as a pair holding the secret is renamed.
#[must_use]
pub fn moved_secret(from: &[Segment]) -> Value {
    serde_json::json!({"set": true, "from": from})
}

/// A write's secret that keeps a value of the row it replaces.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Kept {
    set: bool,
    #[serde(default)]
    from: Option<Vec<Segment>>,
}

/// Where in the row a write replaces `secret`, written at `path`, keeps its value from:
/// [its own place](kept_secret), or [the one it names](moved_secret); none where it keeps
/// no value.
#[must_use]
pub fn kept_place(secret: &Value, path: &[Segment]) -> Option<Vec<Segment>> {
    let kept = Kept::deserialize(secret).ok().filter(|kept| kept.set)?;
    Some(kept.from.unwrap_or_else(|| path.to_vec()))
}

/// A mapping of fields by key.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Record {
    pub fields: Vec<Field>,
    /// The key whose value chooses the rest of the record's fields.
    pub tag: Option<Tagged>,
    /// The groups of the fields that belong together, in order, each where it sits within
    /// another.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub groups: Vec<Group>,
    /// As an entry of a mapping, which of its fields are the columns of the mapping's
    /// table; every other field overrides what the record around it gives, and is shown
    /// once it is written or asked for.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub columns: Vec<String>,
    /// Each field left out takes the field of the same key of the record around it,
    /// which people call this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inherits: Option<String>,
}

/// A group of a record's fields, by its label, and the group it sits within, if any.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Group {
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub within: Option<String>,
}

/// How a text is written.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Writing {
    /// Words a machine reads: a name, an address, a path, a command.
    #[default]
    Machine,
    /// Words people read, on one line.
    Words,
    /// A document people write, in Markdown, over many lines.
    Document,
}

impl Writing {
    pub fn is_machine(&self) -> bool {
        *self == Self::Machine
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Tagged {
    pub key: String,
    pub label: Option<String>,
    pub variants: Vec<Variant>,
    /// The group the tag belongs to, as a field's does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
}

/// A value of a tag, and the fields it brings.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Variant {
    pub name: String,
    pub label: Option<String>,
    /// Its label in a word, where a table or a title names it, where that differs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub short: Option<String>,
    pub record: Record,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Field {
    pub key: String,
    pub label: Option<String>,
    pub group: Option<String>,
    pub left_out: LeftOut,
    /// Whether null is a choice of its own: nothing, in place of what leaving the field
    /// out would give.
    pub null: bool,
    pub applies: Option<Applies>,
    pub shape: Shape,
    /// How a text the field holds is written.
    #[serde(default, skip_serializing_if = "Writing::is_machine")]
    pub text: Writing,
}

/// What leaving a field out does.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LeftOut {
    /// It is refused: the field is required.
    Refused,
    /// It is refused once any of these fields, read with it, is written.
    RefusedWith(Vec<String>),
    /// The field takes nothing, or what the value around it gives it.
    Allowed,
    /// The field takes what the value around it gives it, and is refused where neither
    /// that value nor each value within this one gives it.
    Elsewhere,
    /// The field takes this value.
    Default(serde_json::Value),
}

impl LeftOut {
    /// A field left out takes `value`, shown where it is written as more than null. A
    /// value with no written form, as a setting left to inherit, shows nothing.
    pub fn taking(value: &impl Serialize) -> Self {
        match serde_json::to_value(value) {
            Ok(serde_json::Value::Null) | Err(_) => Self::Allowed,
            Ok(value) => Self::Default(value),
        }
    }

    /// What leaving out a field of `T` does, without a default of the field's own.
    pub fn absent<T: super::Decode>() -> Self {
        match T::absent() {
            Some(_) => Self::Allowed,
            None => Self::Refused,
        }
    }
}

/// Where a field or a name applies: under the values of the record's `key` that carry a
/// value of it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Applies {
    pub key: String,
    pub values: Vec<String>,
    /// Those that carry a field's null, where they are not `values`.
    pub null: Option<Vec<String>>,
}

/// A name a mapping may hold as its one key, and the value it holds there.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Choice {
    pub name: String,
    pub label: String,
    pub shape: Shape,
}

impl Choice {
    pub fn new(name: &str, label: &str, shape: Shape) -> Self {
        Self {
            name: name.to_owned(),
            label: label.to_owned(),
            shape,
        }
    }
}

/// A name a value may be.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Named {
    pub name: String,
    pub label: Option<String>,
    /// Its label in a word, where a table or a title names it, where that differs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub short: Option<String>,
    pub applies: Option<Applies>,
    /// What offers the name, where it is not the core: a product, by its name for people.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
}

impl Named {
    pub fn new(name: &str) -> Self {
        Self {
            name: name.to_owned(),
            label: None,
            short: None,
            applies: None,
            group: None,
        }
    }
}

impl Shape {
    /// This mapping, its keys called `key`.
    ///
    /// # Panics
    ///
    /// If the shape is no mapping: only a mapping has keys to call anything.
    #[must_use]
    pub fn keyed(self, key: &str) -> Self {
        match self {
            Self::Map {
                names,
                value,
                ordered,
                called,
                ..
            } => Self::Map {
                key: Some(key.to_owned()),
                names,
                value,
                ordered,
                called,
            },
            other => panic!("only a mapping's keys are named, not {other:?}'s"),
        }
    }

    /// This mapping, the order of its entries part of what it says.
    ///
    /// # Panics
    ///
    /// If the shape is no mapping: only a mapping's entries are ordered by name.
    #[must_use]
    pub fn ordered(self) -> Self {
        match self {
            Self::Map {
                key,
                names,
                value,
                called,
                ..
            } => Self::Map {
                key,
                names,
                value,
                ordered: true,
                called,
            },
            other => panic!("only a mapping's entries are ordered, not {other:?}'s"),
        }
    }

    /// This mapping, one entry of it called `called`, as people add one.
    ///
    /// # Panics
    ///
    /// If the shape is no mapping: only a mapping's entries are added by name.
    #[must_use]
    pub fn called(self, called: &str) -> Self {
        match self {
            Self::Map {
                key,
                names,
                value,
                ordered,
                ..
            } => Self::Map {
                key,
                names,
                value,
                ordered,
                called: Some(called.to_owned()),
            },
            other => panic!("only a mapping's entries are called anything, not {other:?}'s"),
        }
    }
}

impl Record {
    /// Take the fields of a group `inner` read from the same mapping, each in `group`
    /// unless it is in one of its own. A record holds one tag, so at most one of the two
    /// has one. What the inner record says of how its groups and fields are shown it adds
    /// where this one says nothing.
    pub fn append(&mut self, inner: Self, group: Option<&str>) {
        debug_assert!(self.tag.is_none() || inner.tag.is_none());
        let grouped = inner.fields.into_iter().map(|mut field| {
            if field.group.is_none() {
                field.group = group.map(str::to_owned);
            }
            field
        });
        self.fields.extend(grouped);
        self.tag = self.tag.take().or(inner.tag);
        let named = Vec::from_iter(self.groups.iter().map(|held| held.label.clone()));
        let new = inner
            .groups
            .into_iter()
            .filter(|group| !named.contains(&group.label));
        self.groups.extend(new);
        self.inherits = self.inherits.take().or(inner.inherits);
        if self.columns.is_empty() {
            self.columns = inner.columns;
        }
    }

    pub fn field(&self, key: &str) -> Option<&Field> {
        self.fields.iter().find(|field| field.key == key)
    }

    /// The field `key`, which a hook refining the description names.
    ///
    /// # Panics
    ///
    /// If the record has no such field: the hook names a field its type does not read.
    pub fn field_mut(&mut self, key: &str) -> &mut Field {
        let field = self.fields.iter_mut().find(|field| field.key == key);
        field.unwrap_or_else(|| panic!("the record describes no field `{key}`"))
    }

    /// The field `key`, taken out of the record.
    ///
    /// # Panics
    ///
    /// As [`Record::field_mut`].
    pub fn take(&mut self, key: &str) -> Field {
        let at = self.fields.iter().position(|field| field.key == key);
        let at = at.unwrap_or_else(|| panic!("the record describes no field `{key}`"));
        self.fields.remove(at)
    }

    /// The record as it holds where its field `key` takes only `values`, and the fields
    /// `withheld` apply under none of them: what applies by `key` under none of them is
    /// left out, and the rest apply under those of them alone; `key` offers only them,
    /// and takes the one where it is alone.
    ///
    /// # Panics
    ///
    /// As [`Record::field_mut`], where the record has no field `key`.
    pub fn narrow(&mut self, key: &str, values: &[&str], withheld: &[&str]) {
        self.field_mut(key);
        self.narrow_within(key, values, withheld);
    }

    fn narrow_within(&mut self, key: &str, values: &[&str], withheld: &[&str]) {
        self.fields.retain_mut(|field| {
            if withheld.contains(&field.key.as_str())
                && (field.applies.as_ref()).is_some_and(|applies| applies.key == key)
            {
                return false;
            }
            if !narrowed(&mut field.applies, &mut field.null, key, values) {
                return false;
            }
            if field.key == key
                && let Shape::Enum(names) = &mut field.shape
            {
                names.retain(|named| values.contains(&named.name.as_str()));
                if let [only] = &names[..] {
                    field.left_out = LeftOut::Default(only.name.as_str().into());
                }
            }
            field.shape.narrow(key, values, withheld);
            true
        });
        for variant in self.tag.iter_mut().flat_map(|tag| &mut tag.variants) {
            variant.record.narrow_within(key, values, withheld);
        }
    }
}

/// Whether what `applies` describes applies under one of `values` of `key`, which it
/// then names alone: none at all where it applies under every one of them. A null no
/// value of them carries is no choice.
fn narrowed(applies: &mut Option<Applies>, null: &mut bool, key: &str, values: &[&str]) -> bool {
    let Some(within) = applies.as_mut().filter(|applies| applies.key == key) else {
        return true;
    };
    let admitted = |value: &String| values.contains(&value.as_str());
    within.values.retain(admitted);
    if let Some(nulls) = &mut within.null {
        nulls.retain(admitted);
        if nulls.is_empty() {
            *null = false;
            within.null = None;
        }
    }
    if within.values.is_empty() {
        return false;
    }
    if within.null.as_ref() == Some(&within.values) {
        within.null = None;
    }
    if within.values.len() == values.len() && within.null.is_none() {
        *applies = None;
    }
    true
}

impl Shape {
    fn narrow(&mut self, key: &str, values: &[&str], withheld: &[&str]) {
        match self {
            Self::Record(record) => record.narrow_within(key, values, withheld),
            Self::Map { value: shape, .. } | Self::List { item: shape, .. } => {
                shape.narrow(key, values, withheld);
            }
            Self::Either(shapes) => {
                for shape in shapes {
                    shape.narrow(key, values, withheld);
                }
            }
            Self::OneOf(choices) => {
                for choice in choices {
                    choice.shape.narrow(key, values, withheld);
                }
            }
            Self::Secret(sources) => {
                for choice in sources.choices_mut() {
                    choice.shape.narrow(key, values, withheld);
                }
            }
            Self::Enum(names) | Self::Open(names) => {
                let mut named_null = false;
                names
                    .retain_mut(|named| narrowed(&mut named.applies, &mut named_null, key, values));
            }
            Self::Text | Self::Names(_) | Self::Integer { .. } | Self::Bool => {}
        }
    }

    /// The shape with `more` offered beside the names of each enum whose host declares
    /// names of its own: what that host accepts.
    pub fn declare(&mut self, more: &[Named]) {
        match self {
            Self::Open(names) => {
                names.extend_from_slice(more);
                *self = Self::Enum(std::mem::take(names));
            }
            Self::Record(record) => record.declare(more),
            Self::Map { value: shape, .. } | Self::List { item: shape, .. } => shape.declare(more),
            Self::Either(shapes) => shapes.iter_mut().for_each(|shape| shape.declare(more)),
            Self::OneOf(choices) => {
                (choices.iter_mut()).for_each(|choice| choice.shape.declare(more));
            }
            Self::Secret(sources) => {
                (sources.choices_mut()).for_each(|choice| choice.shape.declare(more));
            }
            Self::Text | Self::Names(_) | Self::Integer { .. } | Self::Bool | Self::Enum(_) => {}
        }
    }

    /// The shape as it holds in an entry bound to a machine its writer owns: each secret
    /// within it read from its sources only where its entry is so bound.
    pub fn bind(&mut self) {
        match self {
            Self::Secret(sources) => {
                if let Sources::Any(choices) = sources {
                    *sources = Sources::Bound(std::mem::take(choices));
                }
            }
            Self::Record(record) => record.bind(),
            Self::Map { value: shape, .. } | Self::List { item: shape, .. } => shape.bind(),
            Self::Either(shapes) => shapes.iter_mut().for_each(Self::bind),
            Self::OneOf(choices) => choices.iter_mut().for_each(|choice| choice.shape.bind()),
            Self::Text
            | Self::Names(_)
            | Self::Integer { .. }
            | Self::Bool
            | Self::Enum(_)
            | Self::Open(_) => {}
        }
    }

    /// Whether `value`, written as the shape describes, writes a secret as where it is
    /// read from rather than as its value. The walk is the one [`Shape::conceal`] takes,
    /// so `value` is lent mutably, and left as it is.
    pub fn sourced(&self, value: &mut Value) -> bool {
        let mut sourced = false;
        self.secrets(value, &mut Vec::new(), &mut |_, secret| {
            sourced |= !secret.is_string();
        });
        sourced
    }

    /// `value`, written as the shape describes, with each secret it writes as its value
    /// read as [`kept_secret`] in its place.
    pub fn conceal(&self, value: &mut Value) {
        self.secrets(value, &mut Vec::new(), &mut |_, secret| {
            if secret.is_string() {
                *secret = kept_secret();
            }
        });
    }

    /// `value`, written as the shape describes, with each secret read as where it comes
    /// from alone: one written as its value as [`kept_secret`], and one read from a source
    /// as that source's key with `true` in place of what it names, so no value, variable's
    /// name, path or command is read back.
    pub fn conceal_sources(&self, value: &mut Value) {
        self.secrets(value, &mut Vec::new(), &mut |_, secret| match secret {
            Value::Object(source) => (source.values_mut()).for_each(|named| *named = true.into()),
            secret => *secret = kept_secret(),
        });
    }

    /// `value`, a write in place of `held`, with each secret it writes as kept given the
    /// value `held` writes at [the place it keeps](kept_place); else the path within
    /// `value` of each such secret where `held` writes none there.
    pub fn reveal(&self, value: &mut Value, held: Option<&Value>) -> Result<(), Vec<Path>> {
        let mut unheld = Vec::new();
        self.secrets(value, &mut Vec::new(), &mut |path, secret| {
            let Some(from) = kept_place(secret, path) else {
                return;
            };
            let written = held.and_then(|held| within(held, &from));
            match written.filter(|written| written.is_string()) {
                Some(written) => *secret = written.clone(),
                None => unheld.push(Path(path.to_vec())),
            }
        });
        unheld.dedup();
        match unheld.is_empty() {
            true => Ok(()),
            false => Err(unheld),
        }
    }

    /// Call `visit` with each value within `value` that the shape describes as a secret,
    /// and its path from the value `path` leads to `value` from.
    fn secrets(
        &self,
        value: &mut Value,
        path: &mut Vec<Segment>,
        visit: &mut impl FnMut(&[Segment], &mut Value),
    ) {
        let mut step = |segment, shape: &Self, value: &mut Value| {
            path.push(segment);
            shape.secrets(value, path, visit);
            path.pop();
        };
        match (self, value) {
            (Self::Secret(_), secret) => visit(path, secret),
            (Self::Record(record), Value::Object(map)) => record.secrets(map, path, visit),
            (Self::Map { value: shape, .. }, Value::Object(map)) => {
                for (key, value) in map {
                    step(Segment::Key(key.clone()), shape, value);
                }
            }
            (Self::List { item, .. }, Value::Array(items)) => {
                for (index, value) in items.iter_mut().enumerate() {
                    step(Segment::Index(index), item, value);
                }
            }
            (Self::OneOf(choices), Value::Object(map)) => {
                for (key, value) in map {
                    if let Some(choice) = choices.iter().find(|choice| choice.name == *key) {
                        step(Segment::Key(key.clone()), &choice.shape, value);
                    }
                }
            }
            (Self::Either(shapes), value) => {
                for shape in shapes {
                    shape.secrets(value, path, visit);
                }
            }
            _ => {}
        }
    }
}

impl Sources {
    fn choices_mut(&mut self) -> std::slice::IterMut<'_, SourceChoice> {
        match self {
            Self::None => [].iter_mut(),
            Self::Any(choices) | Self::Bound(choices) => choices.iter_mut(),
        }
    }
}

impl Record {
    fn bind(&mut self) {
        for field in &mut self.fields {
            field.shape.bind();
        }
        for variant in self.tag.iter_mut().flat_map(|tag| &mut tag.variants) {
            variant.record.bind();
        }
    }

    fn declare(&mut self, more: &[Named]) {
        for field in &mut self.fields {
            field.shape.declare(more);
        }
        for variant in self.tag.iter_mut().flat_map(|tag| &mut tag.variants) {
            variant.record.declare(more);
        }
    }

    /// [`Shape::secrets`] of a record's mapping: its fields', then those of the variant
    /// its tag chooses.
    fn secrets(
        &self,
        map: &mut serde_json::Map<String, Value>,
        path: &mut Vec<Segment>,
        visit: &mut impl FnMut(&[Segment], &mut Value),
    ) {
        for field in &self.fields {
            if let Some(value) = map.get_mut(&field.key) {
                path.push(Segment::Key(field.key.clone()));
                field.shape.secrets(value, path, visit);
                path.pop();
            }
        }
        let Some(tag) = &self.tag else {
            return;
        };
        let chosen = map.get(&tag.key).and_then(Value::as_str);
        let chosen =
            chosen.and_then(|name| tag.variants.iter().find(|variant| variant.name == name));
        if let Some(variant) = chosen {
            variant.record.secrets(map, path, visit);
        }
    }
}

/// What `value` writes at `path` within it, if anything.
fn within<'a>(value: &'a Value, path: &[Segment]) -> Option<&'a Value> {
    path.iter().try_fold(value, |value, segment| match segment {
        Segment::Key(key) => value.get(key),
        Segment::Index(index) => value.get(index),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A mapping's name for its keys, the order of its entries and what one entry is called
    /// are each kept as the others are given.
    #[test]
    fn a_mapping_keeps_what_it_says_of_its_entries() {
        let map = Shape::Map {
            key: None,
            names: None,
            value: Box::new(Shape::Text),
            ordered: false,
            called: None,
        };
        let described = map.ordered().called("child").keyed("Model");
        let Shape::Map {
            key,
            ordered,
            called,
            ..
        } = described
        else {
            panic!("a mapping");
        };
        assert_eq!(
            (key.as_deref(), ordered, called.as_deref()),
            (Some("Model"), true, Some("child"))
        );
    }
}
