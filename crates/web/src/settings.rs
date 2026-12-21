//! A configuration entry as the rows of a form, drawn from what its document's schema says
//! the entry may hold and from the value the entry writes: one setting per row, its control
//! by the kind of value it takes, only the states it has, what leaving it out gives as its
//! placeholder, nothing that does not apply under the values written beside it, the rows
//! laid out in the groups, tabs and folds the schema orders, and a secret offered its
//! sources only where the schema offers them. A front end draws the rows and turns what a
//! person does to one into an [`Edit`] of the entry's value at the row's path; no kind of
//! entry has rows of its own.

use serde_json::{Map, Value};
use skyhook_base::decode::{
    Applies, Field, Group, LeftOut, Named, Names, Record, SecretSource, Segment, Shape, Sources,
    Tagged, Variant, Writing, kept_place, kept_secret, moved_secret,
};
use skyhook_base::enums::NamedEnum as _;
use skyhook_display::config::row::{InvalidName, Name};

/// The keys that lead from the entry's value to a row's.
pub type Path = Vec<String>;

/// An entry's rows as the schema lays them out: those shown before every group, its tabs,
/// and its folds.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Form {
    pub rows: Vec<Setting>,
    pub tabs: Vec<Tab>,
    pub folds: Vec<Fold>,
}

/// A group shown as a tab: its rows, then its folds.
#[derive(Clone, Debug, PartialEq)]
pub struct Tab {
    pub label: String,
    pub rows: Vec<Setting>,
    pub folds: Vec<Fold>,
}

/// A group folded under its label.
#[derive(Clone, Debug, PartialEq)]
pub struct Fold {
    pub label: String,
    pub rows: Vec<Setting>,
}

/// What a tab says beside its label.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Note {
    /// How many entries its table holds.
    Count(usize),
    /// How many of its settings are written.
    Set(usize),
}

/// How many of `rows` are written by choice: a setting that must be written is what the
/// entry is, not a choice made of it.
fn written(rows: &[Setting]) -> usize {
    (rows.iter())
        .filter(|row| !row.required && matches!(row.state, State::Set | State::Null))
        .count()
}

impl Form {
    /// Every setting of the form, those of the entries it holds among them.
    pub fn settings(&self) -> impl Iterator<Item = &Setting> {
        let tabs = self.tabs.iter().flat_map(|tab| {
            tab.rows
                .iter()
                .chain(tab.folds.iter().flat_map(|fold| &fold.rows))
        });
        let folds = self.folds.iter().flat_map(|fold| &fold.rows);
        let rows: Box<dyn Iterator<Item = &Setting>> =
            Box::new(self.rows.iter().chain(tabs).chain(folds));
        rows.flat_map(|row| {
            let within: Box<dyn Iterator<Item = &Setting>> = match &row.control {
                Control::Entries { entries, .. } => {
                    Box::new(entries.iter().flat_map(|(_, form)| form.settings()))
                }
                Control::Table { entries, .. } => Box::new(entries.iter().flat_map(|entry| {
                    (entry.cells.iter().flatten()).chain(entry.overrides.iter().map(|(_, row)| row))
                })),
                _ => Box::new(std::iter::empty()),
            };
            std::iter::once(row).chain(within)
        })
    }

    /// The form without the setting at `path`, which its holder fixes.
    #[must_use]
    pub fn without(mut self, path: &[String]) -> Self {
        let keep = |row: &Setting| row.path != path;
        self.rows.retain(keep);
        for tab in &mut self.tabs {
            tab.rows.retain(keep);
            (tab.folds.iter_mut()).for_each(|fold| fold.rows.retain(keep));
        }
        (self.folds.iter_mut()).for_each(|fold| fold.rows.retain(keep));
        self
    }

    /// The path of the setting what is at `path` is of: the deepest that leads to it. The
    /// entry as a whole is of none.
    #[must_use]
    pub fn place(&self, path: &[String]) -> Option<&Path> {
        (self.settings())
            .map(|row| &row.path)
            .filter(|held| !held.is_empty() && path.starts_with(held))
            .max_by_key(|held| held.len())
    }
}

impl Fold {
    /// How many of its settings the entry writes.
    pub fn set(&self) -> usize {
        written(&self.rows)
    }
}

impl Tab {
    /// What the tab says beside its label: a table's count of entries, or how many of its
    /// settings are written.
    pub fn note(&self) -> Note {
        match &self.rows[..] {
            [
                Setting {
                    control: Control::Table { entries, .. },
                    ..
                },
            ] => Note::Count(entries.len()),
            rows => Note::Set(written(rows) + self.folds.iter().map(Fold::set).sum::<usize>()),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Setting {
    pub path: Path,
    pub label: String,
    pub state: State,
    /// Nothing is a choice of its own, in place of what leaving it out gives.
    pub nullable: bool,
    /// It must be written: leaving it out is refused, so nothing offers to clear it.
    pub required: bool,
    pub control: Control,
}

/// What the entry writes for a setting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    /// Nothing, and leaving it out gives it what it takes.
    Left,
    /// Nothing, where it must be written.
    Needed,
    Set,
    /// Nothing, written as a choice of its own.
    Null,
}

/// A name a value may be, the words for it, those words in a word where a table or a title
/// names it, and what offers it where not the core.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Choice {
    pub name: String,
    pub label: String,
    pub short: Option<String>,
    pub group: Option<String>,
}

impl Choice {
    /// Always show the written reference, even if it is no longer offered.
    pub fn references<'a>(
        names: impl Iterator<Item = &'a str>,
        written: Option<&str>,
    ) -> Vec<Self> {
        let mut choices = Vec::from_iter(names.map(Self::named));
        if let Some(written) = written.filter(|name| !choices.iter().any(|held| held.name == *name))
        {
            choices.insert(0, Self::named(written));
        }
        choices
    }

    /// A name offered as its own words.
    fn named(name: &str) -> Self {
        Self {
            name: name.to_owned(),
            label: name.to_owned(),
            short: None,
            group: None,
        }
    }
}

/// The entries a setting naming another entry may name, by what it names: the models
/// configured where the form is drawn, the targets and machines a target there may name,
/// and those of them it may jump through.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Offered {
    pub models: Vec<String>,
    pub targets: Vec<String>,
    pub jumps: Vec<String>,
}

impl Offered {
    /// The names offered of what `names` names, but, of targets, `own`, the entry's own
    /// name, and `written` among them where it is none of them, so a name configured no
    /// more is shown as it is written.
    fn choices(&self, names: Names, own: &str, written: Option<&str>) -> Vec<Choice> {
        let (offered, own) = match names {
            Names::Model => (&self.models, None),
            Names::Target => (&self.targets, Some(own)),
            Names::Jump => (&self.jumps, Some(own)),
        };
        let offered = offered.iter().filter(|name| Some(name.as_str()) != own);
        Choice::references(offered.map(String::as_str), written)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Control {
    /// The entry's own name; what is typed here is an [`Edit::Rename`] at the row's path.
    Name(String),
    Text {
        text: String,
        placeholder: Option<String>,
        number: bool,
        writing: Writing,
    },
    /// One of the options; `left` names what leaving it out gives, an option of its own.
    Select {
        value: Option<String>,
        options: Vec<Choice>,
        left: String,
    },
    Toggle {
        on: bool,
    },
    /// Any of the options, each checked or not.
    Checks {
        options: Vec<(Choice, bool)>,
    },
    /// Items written one by one, each of one of the kinds where it has kinds; `mono` where
    /// they are words a machine reads, as a command's are, else names people read.
    List {
        items: Vec<Item>,
        kinds: Vec<Choice>,
        placeholder: Option<String>,
        mono: bool,
    },
    Secret(Secret),
    /// Which of the options the value is, each of which brings rows of its own after this
    /// one; what is chosen is written as [`choose`] writes it.
    Choose {
        value: Option<String>,
        options: Vec<Choice>,
    },
    /// One of the options, where those named in `texts` also take a text, which `text`
    /// is where one of them is chosen; written as [`either`] writes it. `left` names what
    /// leaving it out gives, an option of its own.
    Either {
        value: Option<String>,
        options: Vec<Choice>,
        texts: Vec<String>,
        text: Option<String>,
        left: String,
    },
    /// A record sent or not as a whole, its own rows following it while it is sent: sent
    /// as `left` says, or not at all.
    Whole {
        left: String,
    },
    /// Words by name, `key` what the names are and `called` one of them, as a person adds
    /// one; where `ordered`, in an order a person sets; and the names offered, where each
    /// names another entry.
    Texts {
        key: String,
        called: Option<String>,
        keys: Option<Vec<Choice>>,
        entries: Vec<(String, String)>,
        ordered: bool,
        /// How each value is written.
        writing: Writing,
    },
    /// Secrets by name, `key` what the names are.
    Secrets {
        key: String,
        entries: Vec<(String, Secret)>,
    },
    /// Entries by name, each a form of its own.
    Entries {
        key: String,
        called: Option<String>,
        entries: Vec<(String, Form)>,
    },
    /// Entries by name as a table: each row its columns, the rest of its settings
    /// overrides, shown once written or asked for; and the names offered, where each names
    /// another entry.
    Table {
        called: Option<String>,
        keys: Option<Vec<Choice>>,
        columns: Vec<Head>,
        entries: Vec<TableEntry>,
    },
    /// A value this form does not edit, as it is written, and what is said under it.
    Fixed {
        text: String,
        beneath: Option<String>,
    },
    /// Words this form does not edit, which lead to where what they name is shown.
    Link {
        text: String,
        href: String,
    },
}

impl Control {
    /// A value this form does not edit, with nothing said under it.
    #[must_use]
    pub fn fixed(text: String) -> Self {
        Self::Fixed {
            text,
            beneath: None,
        }
    }
}

/// A column of a table of entries: its key, its heading, and what its cells hold.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Head {
    pub key: String,
    pub label: String,
    pub fit: Fit,
}

/// What a column's cells hold, which says how wide it is drawn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fit {
    Name,
    Text,
    Number,
    /// One of the names offered: `short` where each is a word of eight letters at most.
    Choice {
        short: bool,
    },
    Check,
}

impl Fit {
    fn of(shape: &Shape) -> Self {
        let short = |names: &[Named]| {
            (names.iter())
                .all(|named| named.label.as_ref().unwrap_or(&named.name).chars().count() <= 8)
        };
        match shape {
            Shape::Integer { .. } => Self::Number,
            Shape::Bool => Self::Check,
            Shape::Enum(names) | Shape::Open(names) => Self::Choice {
                short: short(names),
            },
            Shape::OneOf(_) | Shape::Either(_) => Self::Choice { short: false },
            _ => Self::Text,
        }
    }
}

/// An entry of a table: its cells, one per column (its name first), each the column's
/// setting where it applies; and its other settings, each with the group it is offered in.
#[derive(Clone, Debug, PartialEq)]
pub struct TableEntry {
    pub name: String,
    pub cells: Vec<Option<Setting>>,
    pub overrides: Vec<(Option<String>, Setting)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Item {
    pub kind: Option<String>,
    pub text: String,
}

/// What a secret is read from: a text, or words given one by one, as a command's are.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Read {
    Text(String),
    Words(Vec<String>),
}

impl Default for Read {
    fn default() -> Self {
        Self::Text(String::new())
    }
}

/// A secret as its entry writes it: typed here, or read from one of its sources.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Secret {
    /// The source it is read from; none is a value typed here.
    pub source: Option<SecretSource>,
    /// What it is read from, or the value typed since it was read; a value written before
    /// is never read back.
    pub read: Read,
    /// The draft keeps the value written before, which reads as no more than that.
    pub kept: bool,
    /// What an emptied field writes to keep a value: the draft's own where it keeps one,
    /// else the entry's as saved, where that keeps one here.
    pub keeps: Option<Value>,
    /// It is an entry of a mapping by name, which an emptied value leaves in place.
    pub named: bool,
    /// The sources it may be read from in this entry.
    pub sources: Vec<Source>,
}

/// A source a secret may be read from: its kind, its words, and whether what it reads is
/// words given one by one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Source {
    pub kind: SecretSource,
    pub label: String,
    pub words: bool,
}

/// A change to the entry's value at a row's path.
#[derive(Clone, Debug, PartialEq)]
pub enum Edit {
    Put(Value),
    /// Leave it out.
    Clear,
    /// Give the entry at the path, of a mapping of entries, this name.
    Rename(String),
}

/// Why a name is not given.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Unnamed {
    #[error("A name is needed.")]
    Empty,
    #[error(transparent)]
    Invalid(#[from] InvalidName),
    #[error("Another entry has this name.")]
    Taken,
}

/// Only document rows use the display protocol's name. Nested mappings (headers,
/// environment variables, etc.) have their own rules.
pub fn entry_name(
    raw: &str,
    current: Option<&str>,
    taken: impl FnOnce(&Name) -> bool,
) -> Result<Name, Unnamed> {
    if raw.is_empty() {
        return Err(Unnamed::Empty);
    }
    let name = raw.parse::<Name>()?;
    if current != Some(raw) && taken(&name) {
        return Err(Unnamed::Taken);
    }
    Ok(name)
}

/// Whether `name` may be given to a nested entry beside those `held` names.
fn name<'a>(name: &str, mut held: impl Iterator<Item = &'a str>) -> Result<(), Unnamed> {
    match name.trim().is_empty() {
        true => Err(Unnamed::Empty),
        false if held.any(|held| held == name) => Err(Unnamed::Taken),
        false => Ok(()),
    }
}

/// The rows of the entry `name`, which `record` describes, which writes `value` and was
/// saved as `saved` (null where it is not saved yet): its
/// name, at the empty path, and its tag in the group the record shows its own rows in,
/// then its settings, each that names another entry offered those `offered` names.
#[must_use]
pub fn form(record: &Record, name: &str, value: &Value, saved: &Value, offered: &Offered) -> Form {
    let empty = Map::new();
    let scope = Scope {
        record,
        map: value.as_object().unwrap_or(&empty),
        outer: None,
        saved,
        own: name,
        offered,
    };
    let mut rows = scope.rows(&[]);
    rows.insert(0, (tagged(record), name_row(Vec::new(), name)));
    lay(record, rows)
}

/// The columns of a table of the entries `record` describes: their names, headed `key`,
/// then the fields the record names as its columns.
#[must_use]
pub fn heads(record: &Record, key: &str) -> Vec<Head> {
    let name = Head {
        key: String::new(),
        label: key.to_owned(),
        fit: Fit::Name,
    };
    let columns = record.columns.iter().filter_map(|column| {
        let field = record.field(column)?;
        Some(Head {
            key: column.clone(),
            label: field.label.clone().unwrap_or_else(|| column.clone()),
            fit: Fit::of(&field.shape),
        })
    });
    let kind = kinds(record).map(|tag| Head {
        key: tag.key.clone(),
        label: tag.label.clone().unwrap_or_else(|| tag.key.clone()),
        fit: Fit::Choice {
            short: (tag.variants.iter()).all(|variant| {
                variant
                    .label
                    .as_ref()
                    .unwrap_or(&variant.name)
                    .chars()
                    .count()
                    <= 8
            }),
        },
    });
    std::iter::once(name).chain(columns).chain(kind).collect()
}

/// The tag of `record` where its entries are of several kinds, which a table of them shows
/// in a column of its own unless one of the record's own names it.
fn kinds(record: &Record) -> Option<&Tagged> {
    let tag = record.tag.as_ref()?;
    (tag.variants.len() > 1 && !record.columns.contains(&tag.key)).then_some(tag)
}

/// The words of each of `record`'s columns, as its entry `value` writes them, a choice's in
/// a word where it has one, and whether they are words a machine reads, drawn in its face.
#[must_use]
pub fn cells(record: &Record, value: &Value) -> Vec<(String, bool)> {
    let empty = Map::new();
    let scope = Scope {
        record,
        map: value.as_object().unwrap_or(&empty),
        outer: None,
        saved: &Value::Null,
        own: "",
        offered: &Offered::default(),
    };
    let cell = |column: &String| {
        let setting = scope.projected(column);
        let row = setting.as_ref();
        let mono = row.is_some_and(|row| {
            matches!(
                row.control,
                Control::Text {
                    writing: Writing::Machine,
                    number: false,
                    ..
                }
            )
        });
        let words = |row: &Setting| match &row.control {
            Control::Select {
                value: Some(value),
                options,
                ..
            } => (options.iter().find(|option| option.name == *value))
                .and_then(|option| option.short.clone())
                .unwrap_or_else(|| row.words()),
            _ => row.words(),
        };
        (row.map(words).unwrap_or_default(), mono)
    };
    let kind = kinds(record).map(|tag| &tag.key);
    record.columns.iter().chain(kind).map(cell).collect()
}

/// A document's single setting as written, without laying out the rest of the form.
pub fn setting(record: &Record, key: &str, value: &Value, offered: &Offered) -> Option<Setting> {
    Scope {
        record,
        map: value.as_object()?,
        outer: None,
        saved: value,
        own: "",
        offered,
    }
    .projected(key)
}

/// A new entry's value: its tag written where the record offers one variant alone.
#[must_use]
fn fresh(record: &Record) -> Value {
    let mut value = Map::new();
    if let Some(tag) = &record.tag
        && let [only] = &tag.variants[..]
    {
        value.insert(tag.key.clone(), Value::String(only.name.clone()));
    }
    Value::Object(value)
}

/// What kind of entry `record` describes `value` as: the words of the variant its tag
/// chooses, or else of the record its first field of several records holds; none where
/// its tag offers one variant alone, which every entry of it is.
#[must_use]
pub fn kind(record: &Record, value: &Value) -> Option<String> {
    if let Some(tag) = &record.tag {
        if let [_] = &tag.variants[..] {
            return None;
        }
        let chosen = value.get(&tag.key).and_then(Value::as_str)?;
        let variant = tag.variants.iter().find(|variant| variant.name == chosen)?;
        let words = variant.short.as_ref().or(variant.label.as_ref());
        return Some(words.unwrap_or(&variant.name).clone());
    }
    record.fields.iter().find_map(|field| match &field.shape {
        Shape::OneOf(choices) if records(choices) => {
            let held = value.get(&field.key).and_then(Value::as_object)?;
            let chosen = held.keys().next()?;
            let choice = choices.iter().find(|choice| choice.name == *chosen)?;
            Some(choice.label.clone())
        }
        _ => None,
    })
}

/// Make `edit` to `value`, an entry `record` describes, at `path`; then leave out what the
/// entry no longer holds, such as the fields of a variant it no longer chooses. A rename
/// onto a name held beside it, or to none, is not made.
pub(crate) fn apply(
    record: &Record,
    value: &mut Value,
    path: &[String],
    edit: Edit,
) -> Result<(), Unnamed> {
    if !value.is_object() {
        *value = Value::Object(Map::new());
    }
    let Some((last, within)) = path.split_last() else {
        return Ok(());
    };
    let mut at = &mut *value;
    for key in within {
        let map = at
            .as_object_mut()
            .expect("a row's path leads through mappings");
        at = map
            .entry(key.clone())
            .or_insert_with(|| Value::Object(Map::new()));
        if !at.is_object() {
            *at = Value::Object(Map::new());
        }
    }
    let map = at
        .as_object_mut()
        .expect("a row's path leads through mappings");
    match edit {
        Edit::Put(next) => {
            map.insert(last.clone(), next);
        }
        Edit::Clear => {
            map.shift_remove(last);
        }
        Edit::Rename(to) => {
            name(
                &to,
                map.keys().filter(|key| *key != last).map(String::as_str),
            )?;
            rename(map, last, to);
        }
    }
    prune(record, value);
    Ok(())
}

/// A mapping's order can be significant. Move the value, not its neighbours.
fn rename(map: &mut Map<String, Value>, from: &str, to: String) {
    if let Some(index) = map.keys().position(|key| key == from) {
        let value = map.shift_remove(from).expect("the key at this position");
        map.shift_insert(index, to, value);
    }
}

/// An entry as it is edited: the value it writes, and the value it was saved with, which a
/// field emptied goes back to where it kept a secret. A kept secret is read by the server
/// at its place in what the row holds, so one whose pair is renamed names the place it was
/// kept at.
#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    value: Value,
    saved: Value,
}

impl Entry {
    /// An entry as it was saved.
    #[must_use]
    pub fn saved(value: Value) -> Self {
        Self {
            saved: value.clone(),
            value,
        }
    }

    /// A new entry, which keeps nothing.
    #[must_use]
    pub fn fresh(record: &Record) -> Self {
        Self {
            value: fresh(record),
            saved: Value::Null,
        }
    }

    #[must_use]
    pub fn value(&self) -> &Value {
        &self.value
    }

    /// The entry `name`'s rows, `record` describing it, each that names another entry
    /// offered those `offered` names.
    #[must_use]
    pub fn form(&self, record: &Record, name: &str, offered: &Offered) -> Form {
        form(record, name, &self.value, &self.saved, offered)
    }

    /// Make `edit` at `path`, as [`apply`] does. An entry of a mapping renamed keeps each
    /// secret it kept, which then names where it was kept; one left out is not what another
    /// renamed onto its name goes back to.
    pub fn apply(&mut self, record: &Record, path: &[String], edit: Edit) -> Result<(), Unnamed> {
        let renamed = match &edit {
            Edit::Rename(to) => Some(to.clone()),
            Edit::Put(_) | Edit::Clear => None,
        };
        let cleared = matches!(edit, Edit::Clear);
        apply(record, &mut self.value, path, edit)?;
        let Some((last, around)) = path.split_last() else {
            return Ok(());
        };
        let saved = within_mut(&mut self.saved, around).and_then(Value::as_object_mut);
        match renamed {
            Some(to) => {
                let place = extend(around, &to);
                if let Some(at) = within_mut(&mut self.value, &place) {
                    moved(at, path, &place);
                }
                if let Some(saved) = saved {
                    if let Some(held) = saved.get_mut(last) {
                        moved(held, path, &place);
                    }
                    if *last != to {
                        saved.shift_remove(&to);
                        rename(saved, last, to);
                    }
                }
            }
            None if cleared => drop(saved.and_then(|saved| saved.shift_remove(last))),
            None => {}
        }
        Ok(())
    }
}

/// `value`, moved from the place `was` within its entry to `now`: each kept secret within it
/// keeps the value of the place it was kept at, which it names unless that is where it is.
fn moved(value: &mut Value, was: &[String], now: &[String]) {
    let keys = |path: &[String]| Vec::from_iter(path.iter().cloned().map(Segment::Key));
    if let Some(from) = kept_place(value, &keys(was)) {
        *value = match from == keys(now) {
            true => kept_secret(),
            false => moved_secret(&from),
        };
        return;
    }
    if let Value::Object(map) = value {
        for (key, held) in map {
            moved(held, &extend(was, key), &extend(now, key));
        }
    }
}

/// Whether `value` keeps a secret's value rather than writing one.
fn keeps(value: &Value) -> bool {
    kept_place(value, &[]).is_some()
}

/// What `value` holds at `path`, to change.
fn within_mut<'a>(value: &'a mut Value, path: &[String]) -> Option<&'a mut Value> {
    path.iter().try_fold(value, |at, key| at.get_mut(key))
}

/// What a person typing `text` into a text row writes: nothing for no text, a number where
/// the row takes one and the text is one.
#[must_use]
pub fn typed(number: bool, text: &str) -> Edit {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Edit::Clear;
    }
    match trimmed.parse::<u64>() {
        Ok(n) if number => Edit::Put(Value::from(n)),
        _ => Edit::Put(Value::String(text.to_owned())),
    }
}

/// What choosing the option `name` of a [`Control::Choose`] writes: the option, holding
/// nothing yet.
#[must_use]
pub fn choose(name: &str) -> Edit {
    let mut chosen = Map::new();
    chosen.insert(name.to_owned(), Value::Object(Map::new()));
    Edit::Put(Value::Object(chosen))
}

/// What a [`Control::Either`] whose `texts` take a text writes for the option `name`
/// with `text`: an option that takes a text as a mapping of it, any other as its name.
#[must_use]
pub fn either(texts: &[String], name: &str, text: &str) -> Edit {
    match texts.iter().any(|taking| taking == name) {
        true => {
            let mut chosen = Map::new();
            chosen.insert(name.to_owned(), Value::String(text.to_owned()));
            Edit::Put(Value::Object(chosen))
        }
        false if name.is_empty() => Edit::Clear,
        false => Edit::Put(Value::String(name.to_owned())),
    }
}

impl Secret {
    /// What writing `read` from `source` (none: a value typed here) writes. A field
    /// emptied keeps the value kept before, or the one the entry was saved with; an
    /// entry of a mapping emptied stays, by its name, with nothing typed.
    #[must_use]
    pub fn written(&self, source: Option<SecretSource>, read: Read) -> Edit {
        match (source, read) {
            (None, Read::Text(text)) if text.is_empty() => match (&self.keeps, self.named) {
                (Some(keeps), _) => Edit::Put(keeps.clone()),
                (None, true) => Edit::Put(Value::String(text)),
                (None, false) => Edit::Clear,
            },
            (None, Read::Text(text)) => Edit::Put(Value::String(text)),
            (None, Read::Words(words)) => Edit::Put(Value::String(words.join(" "))),
            (Some(source), read) => {
                let read = match read {
                    Read::Text(text) => Value::String(text),
                    Read::Words(words) => Value::from(words),
                };
                let mut sourced = Map::new();
                sourced.insert(source.as_str().to_owned(), read);
                Edit::Put(Value::Object(sourced))
            }
        }
    }

    /// What is read from `source`, or typed here, before anything is.
    #[must_use]
    pub fn blank(&self, source: Option<SecretSource>) -> Read {
        let words = (self.sources.iter()).any(|held| Some(held.kind) == source && held.words);
        match words {
            true => Read::Words(Vec::new()),
            false => Read::Text(String::new()),
        }
    }

    /// The source in a word, as one who reads the entry sees where its secret comes from.
    fn named(source: SecretSource) -> &'static str {
        match source {
            SecretSource::Env => "Environment variable",
            SecretSource::Command => "Command",
            SecretSource::File => "File",
        }
    }

    /// What the field asks for where the secret is read from `source`, or typed here.
    #[must_use]
    pub fn asks(source: Option<SecretSource>) -> &'static str {
        match source {
            None => "Value",
            Some(SecretSource::Env) => "Variable name",
            Some(SecretSource::Command) => "Command",
            Some(SecretSource::File) => "Path",
        }
    }
}

impl Setting {
    /// Whether the setting says nothing: no words, where leaving it out gives none; no
    /// secret; no item, no entry, nothing checked, written so or left out.
    #[must_use]
    pub fn holds_nothing(&self) -> bool {
        match &self.control {
            Control::Text {
                text, placeholder, ..
            } => self.state == State::Left && text.is_empty() && placeholder.is_none(),
            Control::Secret(secret) => {
                secret.source.is_none() && !secret.kept && secret.read == Read::Text(String::new())
            }
            Control::Checks { options } => !options.iter().any(|(_, on)| *on),
            Control::List { items, .. } => items.is_empty(),
            Control::Texts { entries, .. } => entries.is_empty(),
            Control::Secrets { entries, .. } => entries.is_empty(),
            Control::Entries { entries, .. } => entries.is_empty(),
            _ => false,
        }
    }

    /// The setting in words, as one who reads the entry but does not write it sees it.
    #[must_use]
    pub fn words(&self) -> String {
        let listed = |words: Vec<String>| match words.is_empty() {
            true => "None".to_owned(),
            false => words.join(", "),
        };
        let label = |options: &[Choice], value: &str| {
            (options.iter())
                .find(|option| option.name == value)
                .map_or_else(|| value.to_owned(), |option| option.label.clone())
        };
        match &self.control {
            Control::Name(name)
            | Control::Fixed { text: name, .. }
            | Control::Link { text: name, .. } => name.clone(),
            Control::Text {
                text, placeholder, ..
            } => match text.is_empty() {
                false => text.clone(),
                true => placeholder.clone().unwrap_or_else(|| "None".to_owned()),
            },
            Control::Select {
                value,
                options,
                left,
            } => match value {
                Some(value) => label(options, value),
                None => left.clone(),
            },
            Control::Toggle { on } => if *on { "On" } else { "Off" }.to_owned(),
            Control::Checks { options } => listed(
                (options.iter())
                    .filter(|(_, on)| *on)
                    .map(|(option, _)| option.label.clone())
                    .collect(),
            ),
            // Words a machine reads, as a command's, read as they are run: one after another.
            Control::List { items, mono, .. } if *mono && !items.is_empty() => (items.iter())
                .map(|item| item.text.as_str())
                .collect::<Vec<_>>()
                .join(" "),
            Control::List { items, .. } => {
                listed(items.iter().map(|item| item.text.clone()).collect())
            }
            Control::Secret(secret) => secret.words(),
            Control::Choose { value, options } => value
                .as_deref()
                .map_or_else(|| "None".to_owned(), |value| label(options, value)),
            Control::Either {
                value,
                options,
                text,
                ..
            } => match (value, text) {
                (None, _) => "None".to_owned(),
                (Some(value), None) => label(options, value),
                (Some(value), Some(text)) => format!("{} {text}", label(options, value)),
            },
            Control::Whole { left } => match self.state {
                State::Null => "None".to_owned(),
                _ => left.clone(),
            },
            Control::Texts { entries, .. } => listed(
                entries
                    .iter()
                    .map(|(name, text)| format!("{name}: {text}"))
                    .collect(),
            ),
            Control::Secrets { entries, .. } => {
                listed(entries.iter().map(|(name, _)| name.clone()).collect())
            }
            Control::Entries { entries, .. } => {
                listed(entries.iter().map(|(name, _)| name.clone()).collect())
            }
            Control::Table { entries, .. } => {
                listed(entries.iter().map(|entry| entry.name.clone()).collect())
            }
        }
    }
}

impl Secret {
    /// The secret in words: where it is read from, or that a value is written.
    pub fn words(&self) -> String {
        let read = match &self.read {
            Read::Text(text) => text.clone(),
            Read::Words(words) => words.join(" "),
        };
        match self.source {
            // Where it is read from alone, where what it names is concealed.
            Some(source) if read.is_empty() => Self::named(source).to_owned(),
            Some(source) => format!("{}: {read}", Self::named(source)),
            None if self.kept || !read.is_empty() => "Set".to_owned(),
            None => "None".to_owned(),
        }
    }
}

impl Item {
    /// The item as a list writes it.
    #[must_use]
    pub fn value(&self) -> Value {
        match &self.kind {
            None => Value::String(self.text.clone()),
            Some(kind) => {
                let mut map = Map::new();
                map.insert(kind.clone(), Value::String(self.text.clone()));
                Value::Object(map)
            }
        }
    }
}

/// The row of an entry's name, at the entry's own path.
fn name_row(path: Path, name: &str) -> Setting {
    Setting {
        path,
        label: "Name".to_owned(),
        state: if name.is_empty() {
            State::Needed
        } else {
            State::Set
        },
        nullable: false,
        required: true,
        control: Control::Name(name.to_owned()),
    }
}

/// The rows, each with its group, laid out as `record` orders its groups: those of no
/// group first, then each tab with its folds, then the folds of no tab; a group the record
/// orders nowhere is a fold after them; a group with no row is not shown.
fn lay(record: &Record, rows: Vec<(Option<String>, Setting)>) -> Form {
    let mut form = Form::default();
    let mut held: Vec<(String, Vec<Setting>)> = Vec::new();
    for (group, row) in rows {
        match group {
            None => form.rows.push(row),
            Some(group) => match held.iter_mut().find(|(label, _)| *label == group) {
                Some((_, rows)) => rows.push(row),
                None => held.push((group, vec![row])),
            },
        }
    }
    let mut take = |label: &str| {
        let at = held.iter().position(|(held, _)| held == label)?;
        Some(held.remove(at).1)
    };
    // A group the record orders is a tab, and one it orders within another a fold of
    // that tab.
    let mut within: Vec<(String, Fold)> = Vec::new();
    for Group {
        label,
        within: around,
    } in &record.groups
    {
        let Some(rows) = take(label) else {
            continue;
        };
        match around {
            None => form.tabs.push(Tab {
                label: label.clone(),
                rows,
                folds: Vec::new(),
            }),
            Some(tab) => within.push((
                tab.clone(),
                Fold {
                    label: label.clone(),
                    rows,
                },
            )),
        }
    }
    for (tab, fold) in within {
        match form.tabs.iter_mut().find(|held| held.label == tab) {
            Some(tab) => tab.folds.push(fold),
            None => form.folds.push(fold),
        }
    }
    let unordered = held.into_iter().map(|(label, rows)| Fold { label, rows });
    form.folds.extend(unordered);
    form
}

/// The group an entry's name leads: its tag's, which names what kind of entry it is.
fn tagged(record: &Record) -> Option<String> {
    record.tag.as_ref().and_then(|tag| tag.group.clone())
}

/// A record's value, and the records and values around it, which a field that applies
/// under another key's values, or takes another record's field, reads.
#[derive(Clone, Copy)]
struct Scope<'a> {
    record: &'a Record,
    map: &'a Map<String, Value>,
    outer: Option<&'a Scope<'a>>,
    /// The value the entry was saved with.
    saved: &'a Value,
    /// The entry's own name, which none of its settings names.
    own: &'a str,
    offered: &'a Offered,
}

fn records(choices: &[skyhook_base::decode::Choice]) -> bool {
    (choices.iter()).all(|choice| matches!(choice.shape, Shape::Record(_)))
}

/// Whether two values write the same, the entries of each mapping in the same order: where
/// a mapping's order says something, the same entries reordered are another value.
#[must_use]
pub fn alike(one: &Value, other: &Value) -> bool {
    match (one, other) {
        (Value::Object(one), Value::Object(other)) => {
            one.len() == other.len()
                && (one.iter().zip(other))
                    .all(|((key, held), (other_key, other))| key == other_key && alike(held, other))
        }
        (Value::Array(one), Value::Array(other)) => {
            one.len() == other.len()
                && (one.iter().zip(other)).all(|(held, other)| alike(held, other))
        }
        _ => one == other,
    }
}

/// What `value` holds at `path`.
fn within<'a>(value: &'a Value, path: &[String]) -> Option<&'a Value> {
    path.iter().try_fold(value, |at, key| at.get(key))
}

fn extend(path: &[String], key: &str) -> Path {
    let mut path = path.to_vec();
    path.push(key.to_owned());
    path
}

/// A value as a person reads it where it is written for them: a text as itself, any other
/// value as it is written.
fn shown(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

impl<'a> Scope<'a> {
    /// The fields the record describes under the variant its value chooses: the variant's,
    /// which say what the entry is, then its own.
    fn fields(&self) -> impl Iterator<Item = &'a Field> {
        self.variant()
            .into_iter()
            .flat_map(|variant| &variant.record.fields)
            .chain(&self.record.fields)
    }

    fn variant(&self) -> Option<&'a Variant> {
        let tag = self.record.tag.as_ref()?;
        let chosen = self.map.get(&tag.key).and_then(Value::as_str)?;
        tag.variants.iter().find(|variant| variant.name == chosen)
    }

    fn field(&self, key: &str) -> Option<&'a Field> {
        self.fields().find(|field| field.key == key)
    }

    /// The value `key` takes here: written here, else around it, else what leaving it out
    /// gives; none where nothing says.
    fn read(&self, key: &str) -> Option<String> {
        if let Some(value) = self.map.get(key).and_then(Value::as_str) {
            return Some(value.to_owned());
        }
        let defaulted = || match self.field(key).map(|field| &field.left_out) {
            Some(LeftOut::Default(Value::String(value))) => Some(value.clone()),
            _ => None,
        };
        match self.outer.and_then(|outer| outer.read(key)) {
            Some(outer) => Some(outer),
            None => defaulted(),
        }
    }

    /// Whether what `applies` describes applies here; and whether its null does.
    fn applies(&self, applies: Option<&Applies>) -> (bool, bool) {
        let Some(applies) = applies else {
            return (true, true);
        };
        match self.read(&applies.key) {
            // What is not known to rule a setting out leaves it in.
            None => (true, true),
            Some(value) => {
                let applied = applies.values.contains(&value);
                let null = (applies.null.as_ref()).is_none_or(|null| null.contains(&value));
                (applied, applied && null)
            }
        }
    }

    /// A scope within this one, of its entry, its record and value to be given.
    fn within(&'a self) -> Self {
        Self {
            outer: Some(self),
            ..*self
        }
    }

    fn named(&self, names: &[Named]) -> Vec<Choice> {
        (names.iter())
            .filter(|named| self.applies(named.applies.as_ref()).0)
            .map(|named| Choice {
                name: named.name.clone(),
                label: named.label.clone().unwrap_or_else(|| named.name.clone()),
                short: named.short.clone(),
                group: named.group.clone(),
            })
            .collect()
    }

    /// What the record around this one gives `key` where this one leaves it out, in its
    /// words: the field of the same key there, written or left to its default.
    fn inherited(&self, key: &str) -> Option<String> {
        let word = self.record.inherits.as_ref()?;
        let outer = self.outer?;
        let field = outer.field(key);
        let value =
            outer
                .map
                .get(key)
                .cloned()
                .or_else(|| match field.map(|field| &field.left_out) {
                    Some(LeftOut::Default(value)) => Some(value.clone()),
                    _ => None,
                })?;
        let words = match (field.map(|field| &field.shape), &value) {
            (Some(Shape::Enum(names) | Shape::Open(names)), Value::String(name)) => (names.iter())
                .find(|named| named.name == *name)
                .and_then(|named| named.label.clone())
                .unwrap_or_else(|| name.clone()),
            _ => shown(&value),
        };
        Some(format!("{word} · {words}"))
    }

    fn tag(&self, path: &[String]) -> Option<Setting> {
        let tag = self
            .record
            .tag
            .as_ref()
            .filter(|tag| tag.variants.len() > 1)?;
        let field = Field {
            key: tag.key.clone(),
            label: tag.label.clone(),
            group: None,
            left_out: LeftOut::Refused,
            null: false,
            applies: None,
            shape: Shape::Enum(
                (tag.variants.iter())
                    .map(|variant| Named {
                        label: variant.label.clone(),
                        short: variant.short.clone(),
                        ..Named::new(&variant.name)
                    })
                    .collect(),
            ),
            text: Writing::Machine,
        };
        Some(self.setting(&field, path))
    }

    /// A single setting at this level without projecting siblings or laying out a form.
    fn projected(&self, key: &str) -> Option<Setting> {
        if self.record.tag.as_ref().is_some_and(|tag| tag.key == key) {
            return self.tag(&[]);
        }
        let field = self.field(key)?;
        let (applies, null) = self.applies(field.applies.as_ref());
        if !applies {
            return None;
        }
        self.row(field, &[], null)
    }

    fn row(&self, field: &Field, path: &[String], null: bool) -> Option<Setting> {
        if matches!(field.shape, Shape::Record(_)) && !field.null {
            return None;
        }
        let mut row = self.setting(field, path);
        row.nullable &= null;
        Some(row)
    }

    /// The rows of the record's fields that apply here, each with its group: the tag's
    /// first, where there is a choice of variant, then the fields'. A record's own fields
    /// are rows of the record's group; a record sent or not as a whole leads them with a
    /// row of its own, and while it is not sent shows nothing more.
    fn rows(&self, path: &[String]) -> Vec<(Option<String>, Setting)> {
        let mut rows = Vec::new();
        if let Some(tag) = self.tag(path) {
            rows.push((tagged(self.record), tag));
        }
        for field in self.fields() {
            let (applied, null) = self.applies(field.applies.as_ref());
            if !applied {
                continue;
            }
            let group = || field.group.clone();
            if let Some(row) = self.row(field, path, null) {
                rows.push((group(), row));
            }
            let held = self.map.get(&field.key);
            let (record, value, within) = match &field.shape {
                Shape::Record(inner) if !field.null || held != Some(&Value::Null) => {
                    (inner, held, extend(path, &field.key))
                }
                Shape::OneOf(choices) if records(choices) => {
                    let Some((name, value)) = held
                        .and_then(Value::as_object)
                        .and_then(|map| map.iter().next())
                    else {
                        continue;
                    };
                    let Some(Shape::Record(inner)) = choices
                        .iter()
                        .find(|choice| choice.name == *name)
                        .map(|choice| &choice.shape)
                    else {
                        continue;
                    };
                    let within = extend(&extend(path, &field.key), name);
                    (inner, Some(value), within)
                }
                _ => continue,
            };
            let empty = Map::new();
            let scope = Scope {
                record,
                map: value.and_then(Value::as_object).unwrap_or(&empty),
                ..self.within()
            };
            for (inner, row) in scope.rows(&within) {
                rows.push((inner.or_else(group), row));
            }
        }
        rows
    }

    fn setting(&self, field: &Field, path: &[String]) -> Setting {
        let written = self.map.get(&field.key);
        let required = match &field.left_out {
            LeftOut::Refused => true,
            LeftOut::RefusedWith(with) => with.iter().any(|key| self.map.contains_key(key)),
            LeftOut::Allowed | LeftOut::Elsewhere | LeftOut::Default(_) => false,
        };
        let state = match written {
            Some(Value::Null) => State::Null,
            Some(_) => State::Set,
            None if required => State::Needed,
            None => State::Left,
        };
        let left = Left {
            default: match &field.left_out {
                LeftOut::Default(value) => Some(value),
                _ => None,
            },
            required,
            elsewhere: field.left_out == LeftOut::Elsewhere,
            inherited: self.inherited(&field.key),
        };
        let at = extend(path, &field.key);
        Setting {
            label: field.label.clone().unwrap_or_else(|| field.key.clone()),
            state,
            nullable: field.null,
            required,
            control: self.control(&field.shape, field.text, written, &left, &at),
            path: at,
        }
    }

    fn control(
        &self,
        shape: &Shape,
        writing: Writing,
        written: Option<&Value>,
        left: &Left<'_>,
        at: &Path,
    ) -> Control {
        let text = || {
            written
                .filter(|value| !value.is_null())
                .map(shown)
                .unwrap_or_default()
        };
        match shape {
            Shape::Text => Control::Text {
                text: text(),
                placeholder: left.placeholder(),
                number: false,
                writing,
            },
            Shape::Names(names) => {
                let value = written.and_then(Value::as_str);
                let options = self.offered.choices(*names, self.own, value);
                Control::Select {
                    left: left.option(&options),
                    value: value.map(str::to_owned),
                    options,
                }
            }
            Shape::Integer { .. } => Control::Text {
                text: text(),
                placeholder: left.placeholder(),
                number: true,
                writing: Writing::Machine,
            },
            Shape::Bool => Control::Toggle {
                on: (written.or(left.default))
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            },
            Shape::Enum(names) | Shape::Open(names) => {
                let options = self.named(names);
                Control::Select {
                    left: left.option(&options),
                    value: written.and_then(Value::as_str).map(str::to_owned),
                    options,
                }
            }
            Shape::List { item, .. } => match item.as_ref() {
                Shape::Enum(names) | Shape::Open(names) => {
                    let held = written.or(left.default).and_then(Value::as_array);
                    let has = |name: &str| held.is_some_and(|held| held.iter().any(|v| v == name));
                    Control::Checks {
                        options: (self.named(names).into_iter())
                            .map(|choice| {
                                let checked = has(&choice.name);
                                (choice, checked)
                            })
                            .collect(),
                    }
                }
                item => list(item, written, left.placeholder()),
            },
            Shape::Either(shapes) => self.either(shapes, written, left),
            Shape::OneOf(choices) if records(choices) => Control::Choose {
                value: (written.and_then(Value::as_object))
                    .and_then(|held| held.keys().next().cloned()),
                options: (choices.iter())
                    .map(|choice| Choice {
                        label: choice.label.clone(),
                        ..Choice::named(&choice.name)
                    })
                    .collect(),
            },
            Shape::OneOf(_) => list(shape, written, left.placeholder()),
            Shape::Secret(sources) => {
                Control::Secret(secret(sources, written, within(self.saved, at), false))
            }
            Shape::Map {
                key: named,
                names,
                value,
                ordered,
                called,
            } => {
                let key = named.clone().unwrap_or_else(|| "Name".to_owned());
                let entries = written.and_then(Value::as_object).into_iter().flatten();
                let keys = names.map(|names| self.offered.choices(names, self.own, None));
                match value.as_ref() {
                    Shape::Text => Control::Texts {
                        key,
                        called: called.clone(),
                        keys,
                        entries: entries
                            .map(|(name, value)| (name.clone(), shown(value)))
                            .collect(),
                        ordered: *ordered,
                        writing,
                    },
                    Shape::Secret(sources) => Control::Secrets {
                        key,
                        entries: entries
                            .map(|(name, value)| {
                                let saved = within(self.saved, &extend(at, name));
                                (name.clone(), secret(sources, Some(value), saved, true))
                            })
                            .collect(),
                    },
                    Shape::Record(record) => {
                        self.entries(record, (key, called.clone(), keys), entries, at)
                    }
                    _ => Control::fixed(written.map(shown).unwrap_or_default()),
                }
            }
            // A record within one it falls back to is that one's until sent as nothing.
            Shape::Record(_) => Control::Whole {
                left: match (&self.record.inherits, self.outer) {
                    (Some(word), Some(_)) => format!("{word}'s"),
                    _ => "Default".to_owned(),
                },
            },
        }
    }

    /// An `either` this form edits: a list where one of the shapes is a list, or a choice
    /// of names where one is an enum, some of whose options take a text where another is
    /// a mapping of texts by name.
    fn either(&self, shapes: &[Shape], written: Option<&Value>, left: &Left<'_>) -> Control {
        if let Some(Shape::List { item, .. }) = shapes
            .iter()
            .find(|shape| matches!(shape, Shape::List { .. }))
        {
            return list(item, written, left.placeholder());
        }
        let names = shapes.iter().find_map(|shape| match shape {
            Shape::Enum(names) | Shape::Open(names) => Some(self.named(names)),
            _ => None,
        });
        let taking = shapes.iter().find_map(|shape| match shape {
            Shape::OneOf(choices) if choices.iter().all(|choice| choice.shape == Shape::Text) => {
                Some(choices)
            }
            _ => None,
        });
        let (Some(mut options), Some(taking)) = (names, taking) else {
            return Control::fixed(written.map(shown).unwrap_or_default());
        };
        let texts = Vec::from_iter(taking.iter().map(|choice| choice.name.clone()));
        options.extend(taking.iter().map(|choice| Choice {
            label: choice.label.clone(),
            ..Choice::named(&choice.name)
        }));
        let (value, text) = match written {
            Some(Value::String(name)) => (Some(name.clone()), None),
            Some(Value::Object(map)) => match map.iter().next() {
                Some((name, text)) => (Some(name.clone()), Some(shown(text))),
                None => (None, None),
            },
            _ => (None, None),
        };
        Control::Either {
            left: left.option(&options),
            value,
            options,
            texts,
            text,
        }
    }

    /// A mapping of records by name: a table where the record names its columns, else a
    /// form for each entry.
    fn entries<'b>(
        &self,
        record: &Record,
        (key, called, keys): (String, Option<String>, Option<Vec<Choice>>),
        entries: impl Iterator<Item = (&'b String, &'b Value)>,
        at: &Path,
    ) -> Control {
        let empty = Map::new();
        let drawn = entries.map(|(name, value)| {
            let scope = Scope {
                record,
                map: value.as_object().unwrap_or(&empty),
                ..self.within()
            };
            let within = extend(at, name);
            let mut head = name_row(within.clone(), name);
            head.label.clone_from(&key);
            (name.clone(), head, scope.rows(&within), within)
        });
        if record.columns.is_empty() {
            let entries = drawn
                .map(|(name, head, mut rows, _)| {
                    rows.insert(0, (tagged(record), head));
                    (name, lay(record, rows))
                })
                .collect();
            return Control::Entries {
                key,
                called,
                entries,
            };
        }
        let columns = heads(record, &key);
        let entries = drawn
            .map(|(name, head, rows, within)| {
                // Each setting goes to its own column or to the panel, never
                // to a neighbour's column when a setting does not apply.
                let mut cells = vec![None; columns.len()];
                cells[0] = Some(head);
                let mut overrides = Vec::new();
                for (group, row) in rows {
                    let key = row.path.get(within.len());
                    let column = columns.iter().position(|head| Some(&head.key) == key);
                    match column {
                        Some(index) => cells[index] = Some(row),
                        None => overrides.push((group, row)),
                    }
                }
                TableEntry {
                    name,
                    cells,
                    overrides,
                }
            })
            .collect();
        Control::Table {
            called,
            keys,
            columns,
            entries,
        }
    }
}

/// The name a new entry of a mapping is added under: of one whose names are those `keys`
/// offers, the first that none of `names` holds, none where each is held; of one whose
/// names are free, `fallback` numbered past them.
pub fn unused(keys: Option<&[Choice]>, names: &[String], fallback: &str) -> Option<String> {
    if let Some(keys) = keys {
        let free = keys.iter().find(|key| !names.contains(&key.name));
        return free.map(|free| free.name.clone());
    }
    let mut n = names.len() + 1;
    while names.contains(&format!("{fallback}{n}")) {
        n += 1;
    }
    Some(format!("{fallback}{n}"))
}

/// What leaving a field out gives, as a placeholder or a choice of its own says it.
struct Left<'a> {
    default: Option<&'a Value>,
    required: bool,
    /// The value around it gives it, or else it is refused.
    elsewhere: bool,
    /// What the record around it gives it, in that record's words.
    inherited: Option<String>,
}

impl Left<'_> {
    fn placeholder(&self) -> Option<String> {
        match (self.required, &self.inherited, self.default) {
            (true, ..) => Some("Required".to_owned()),
            (false, Some(inherited), _) => Some(inherited.clone()),
            (false, None, Some(default)) if !default.is_null() => Some(shown(default)),
            _ => None,
        }
    }

    /// The option that leaves a choice out, in the words of what it then takes.
    fn option(&self, options: &[Choice]) -> String {
        let label = |value: &Value| {
            let value = shown(value);
            (options.iter())
                .find(|option| option.name == value)
                .map_or(value, |option| option.label.clone())
        };
        match (self.required, &self.inherited, self.default) {
            (true, ..) => "Required".to_owned(),
            (false, Some(inherited), _) => inherited.clone(),
            (false, None, Some(default)) => format!("Default · {}", label(default)),
            (false, None, None) if self.elsewhere => "Not set".to_owned(),
            (false, None, None) => "Default".to_owned(),
        }
    }
}

/// A list of items of `item`, written as `written` writes it: a list, or one item alone.
fn list(item: &Shape, written: Option<&Value>, placeholder: Option<String>) -> Control {
    let kinds = match item {
        Shape::OneOf(choices) => (choices.iter())
            .map(|choice| Choice {
                label: choice.label.clone(),
                ..Choice::named(&choice.name)
            })
            .collect(),
        _ => Vec::new(),
    };
    let one = |value: &Value| match value {
        Value::String(text) => Some(Item {
            kind: None,
            text: text.clone(),
        }),
        Value::Object(map) => map.iter().next().map(|(kind, text)| Item {
            kind: Some(kind.clone()),
            text: shown(text),
        }),
        _ => None,
    };
    let items = match written {
        Some(Value::Array(items)) => items.iter().filter_map(one).collect(),
        Some(value) => one(value).into_iter().collect(),
        None => Vec::new(),
    };
    Control::List {
        items,
        kinds,
        placeholder,
        mono: true,
    }
}

/// A secret as `written` writes it, offered the sources the schema offers wherever its
/// entry is: those it offers only on a machine its writer owns wait for the row to say so.
fn secret(
    sources: &Sources,
    written: Option<&Value>,
    saved: Option<&Value>,
    named: bool,
) -> Secret {
    let offered = match sources {
        Sources::Any(choices) => &choices[..],
        Sources::None | Sources::Bound(_) => &[][..],
    };
    let sources = (offered.iter())
        .map(|choice| {
            Source {
                kind: choice.name,
                label: choice.label.clone(),
                // A source that may also be read from one text takes words as a list all the same.
                words: match &choice.shape {
                    Shape::List { .. } => true,
                    Shape::Either(shapes) => shapes
                        .iter()
                        .any(|shape| matches!(shape, Shape::List { .. })),
                    _ => false,
                },
            }
        })
        .collect();
    let kept = |value: Option<&Value>| value.filter(|value| keeps(value)).cloned();
    let typed = |text: String| Secret {
        source: None,
        read: Read::Text(text),
        kept: false,
        keeps: kept(saved),
        named,
        sources: Vec::new(),
    };
    let secret = match written {
        Some(Value::String(text)) => typed(text.clone()),
        Some(value) if keeps(value) => Secret {
            kept: true,
            keeps: kept(written),
            ..typed(String::new())
        },
        Some(Value::Object(map)) => match map.iter().next() {
            Some((source, read)) => Secret {
                source: SecretSource::parse(source),
                read: match read {
                    Value::Array(words) => Read::Words(words.iter().map(shown).collect()),
                    // Where it is read from shown with what it names concealed.
                    Value::Bool(true) => Read::Text(String::new()),
                    other => Read::Text(shown(other)),
                },
                ..typed(String::new())
            },
            None => typed(String::new()),
        },
        _ => typed(String::new()),
    };
    Secret { sources, ..secret }
}

/// Leave out of `value` each key `record` does not describe under the variant it chooses.
fn prune(record: &Record, value: &mut Value) {
    let Some(map) = value.as_object_mut() else {
        return;
    };
    let chosen = (record.tag.as_ref()).and_then(|tag| {
        let name = map.get(&tag.key).and_then(Value::as_str)?;
        tag.variants.iter().find(|variant| variant.name == name)
    });
    let fields: Vec<&Field> = (record.fields.iter())
        .chain(
            chosen
                .into_iter()
                .flat_map(|variant| &variant.record.fields),
        )
        .collect();
    let tag_key = record.tag.as_ref().map(|tag| tag.key.as_str());
    map.retain(|key, _| {
        Some(key.as_str()) == tag_key || fields.iter().any(|field| field.key == *key)
    });
    for field in fields {
        let Some(held) = map.get_mut(&field.key) else {
            continue;
        };
        match &field.shape {
            Shape::Record(inner) => prune(inner, held),
            Shape::OneOf(choices) => {
                for (name, chosen) in held.as_object_mut().into_iter().flatten() {
                    let choice = choices.iter().find(|choice| choice.name == *name);
                    if let Some(Shape::Record(inner)) = choice.map(|choice| &choice.shape) {
                        prune(inner, chosen);
                    }
                }
            }
            Shape::Map { value: inner, .. } => {
                if let (Shape::Record(inner), Some(entries)) =
                    (inner.as_ref(), held.as_object_mut())
                {
                    for entry in entries.values_mut() {
                        prune(inner, entry);
                    }
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use skyhook_base::decode::{Choice, SourceChoice, Tagged};

    use super::*;

    fn field(key: &str, left_out: LeftOut, shape: Shape) -> Field {
        Field {
            key: key.to_owned(),
            label: Some(key.to_uppercase()),
            group: None,
            left_out,
            null: false,
            applies: None,
            shape,
            text: Writing::Machine,
        }
    }

    fn grouped(group: &str, field: Field) -> Field {
        Field {
            group: Some(group.to_owned()),
            ..field
        }
    }

    fn names(names: &[&str]) -> Shape {
        Shape::Enum(names.iter().map(|name| Named::new(name)).collect())
    }

    fn group(label: &str, within: Option<&str>) -> Group {
        Group {
            label: label.to_owned(),
            within: within.map(str::to_owned),
        }
    }

    /// A provider-like entry: its connection a tab holding its name, its dialect and a
    /// folded time-out; a codec that decides where a summary applies; models in a table of
    /// their own tab whose settings fall back to the entry's.
    fn provider() -> Record {
        let command = Shape::List {
            item: Box::new(Shape::Text),
            empty: false,
        };
        let sourced = Shape::Secret(Sources::Any(vec![
            SourceChoice::new(SecretSource::Env, "Environment variable", Shape::Text),
            SourceChoice::new(SecretSource::Command, "Command", command),
        ]));
        let mut summary = grouped(
            "Requests",
            field("summary", LeftOut::Allowed, names(&["auto", "short"])),
        );
        summary.null = true;
        summary.applies = Some(Applies {
            key: "codec".to_owned(),
            values: vec!["responses".to_owned()],
            null: None,
        });
        let model = Record {
            fields: vec![
                field("model", LeftOut::Refused, Shape::Text),
                field(
                    "codec",
                    LeftOut::Elsewhere,
                    names(&["responses", "messages"]),
                ),
                summary.clone(),
            ],
            columns: vec!["model".to_owned(), "codec".to_owned()],
            inherits: Some("Provider".to_owned()),
            ..Record::default()
        };
        let tls = Shape::Either(vec![
            names(&["system", "off"]),
            Shape::OneOf(vec![Choice::new("fingerprint", "Fingerprint", Shape::Text)]),
        ]);
        let edge = field("edge", LeftOut::Allowed, Shape::Integer { min: 1, max: 9 });
        let limits = Shape::Record(Record {
            fields: vec![edge],
            ..Record::default()
        });
        let mut limits = grouped("Requests", field("limits", LeftOut::Allowed, limits));
        limits.null = true;
        let models = Shape::Map {
            key: Some("Display name".to_owned()),
            names: None,
            value: Box::new(Shape::Record(model)),
            ordered: false,
            called: Some("model".to_owned()),
        };
        let wait = Shape::Integer { min: 1, max: 600 };
        let both = names(&["responses", "messages"]);
        let url = grouped("Connection", field("url", LeftOut::Refused, Shape::Text));
        Record {
            fields: vec![
                grouped("Connection", field("key", LeftOut::Allowed, sourced)),
                grouped("Timeouts", field("wait", LeftOut::Default(json!(30)), wait)),
                grouped("Connection", field("codec", LeftOut::Elsewhere, both)),
                grouped("Connection", field("tls", LeftOut::Allowed, tls)),
                summary,
                limits,
                grouped(
                    "Models",
                    field("models", LeftOut::Default(json!({})), models),
                ),
            ],
            tag: Some(Tagged {
                key: "dialect".to_owned(),
                label: Some("Service".to_owned()),
                variants: vec![
                    Variant {
                        name: "open".to_owned(),
                        label: Some("Open".to_owned()),
                        short: None,
                        record: Record {
                            fields: vec![url],
                            ..Record::default()
                        },
                    },
                    Variant {
                        name: "hosted".to_owned(),
                        label: None,
                        short: None,
                        record: Record::default(),
                    },
                ],
                group: Some("Connection".to_owned()),
            }),
            groups: vec![
                group("Models", None),
                group("Connection", None),
                group("Timeouts", Some("Connection")),
                group("Requests", None),
            ],
            ..Record::default()
        }
    }

    fn keys<'a>(rows: impl IntoIterator<Item = &'a Setting>) -> Vec<String> {
        let last = |row: &Setting| row.path.last().cloned().unwrap_or_default();
        rows.into_iter().map(last).collect()
    }

    /// A variant with its words in a word is offered by its words, and named by the word
    /// where a table or a title names it.
    #[test]
    fn a_variant_is_offered_by_its_label_and_named_by_its_short_one() {
        let mut record = provider();
        let open = &mut record.tag.as_mut().unwrap().variants[0];
        (open.label, open.short) = (Some("An open service".into()), Some("Open".into()));
        let value = json!({"dialect": "open"});
        let drawn = form(&record, "p", &value, &Value::Null, &Offered::default());
        let dialect = drawn.settings().find(|row| row.path == ["dialect"]);
        let Some(Control::Select { options, .. }) = dialect.map(|row| &row.control) else {
            panic!("a choice");
        };
        assert_eq!(options[0].label, "An open service");
        assert_eq!(kind(&record, &value).as_deref(), Some("Open"));
        let cells = cells(&record, &value);
        assert_eq!(cells.last().map(|(words, _)| words.as_str()), Some("Open"));
    }

    /// A setting naming another entry is offered the entries configured but its own, and a
    /// name it writes that is configured no more besides, a jump those it may jump through;
    /// a mapping's names, the entries configured.
    #[test]
    fn a_setting_naming_an_entry_is_offered_those_configured() {
        let via = field("via", LeftOut::Allowed, Shape::Names(Names::Jump));
        let origin = field("origin", LeftOut::Allowed, Shape::Names(Names::Target));
        let children = Shape::Map {
            key: None,
            names: Some(Names::Model),
            value: Box::new(Shape::Text),
            ordered: true,
            called: None,
        };
        let record = Record {
            fields: vec![via, origin, field("children", LeftOut::Allowed, children)],
            ..Record::default()
        };
        let offered = Offered {
            models: vec!["a/x".to_owned()],
            targets: vec!["db".to_owned(), "desk".to_owned(), "jump".to_owned()],
            jumps: vec!["db".to_owned(), "jump".to_owned()],
        };
        let value = json!({"via": "gone", "children": {"a/x": "Hint"}});
        let drawn = form(&record, "db", &value, &Value::Null, &offered);
        let control = |key: &str| {
            (drawn.settings())
                .find(|row| row.path == [key])
                .map(|row| row.control.clone())
        };
        let Some(Control::Select { options, .. }) = control("via") else {
            panic!("a choice");
        };
        let named = Vec::from_iter(options.iter().map(|option| option.name.as_str()));
        assert_eq!(named, ["gone", "jump"]);
        let Some(Control::Select { options, .. }) = control("origin") else {
            panic!("a choice");
        };
        let named = Vec::from_iter(options.iter().map(|option| option.name.as_str()));
        assert_eq!(named, ["desk", "jump"]);
        let Some(Control::Texts {
            keys: Some(keys), ..
        }) = control("children")
        else {
            panic!("words by the models they name");
        };
        assert_eq!(
            Vec::from_iter(keys.iter().map(|key| key.name.as_str())),
            ["a/x"]
        );
        // A model is offered to an entry of its name: only a target names itself.
        let drawn = form(&record, "a/x", &json!({}), &Value::Null, &offered);
        let children = drawn.settings().find(|row| row.path == ["children"]);
        let Some(Control::Texts {
            keys: Some(keys), ..
        }) = children.map(|row| &row.control)
        else {
            panic!("words by the models they name");
        };
        assert_eq!(keys[0].name, "a/x");
    }

    /// A new entry of a mapping whose names are offered takes the first that no entry
    /// holds, and none is added once each is held; one of free names takes the fallback
    /// numbered past those it holds.
    #[test]
    fn a_new_entry_takes_the_first_free_name_offered() {
        let keys = [super::Choice::named("a/x"), super::Choice::named("a/y")];
        let held = |names: &[&str]| Vec::from_iter(names.iter().map(|name| (*name).to_owned()));
        let unused = |keys, names: &[&str]| unused(keys, &held(names), "child-");
        assert_eq!(unused(Some(&keys), &["a/x"]).as_deref(), Some("a/y"));
        assert_eq!(unused(Some(&keys), &["a/x", "a/y"]), None);
        assert_eq!(unused(None, &["child-2"]).as_deref(), Some("child-3"));
    }

    /// A mapping's entries in another order are another value; the same, alike.
    #[test]
    fn a_reordered_mapping_is_another_value() {
        let written = json!({"children": {"a": "1", "b": "2"}});
        assert!(alike(&written, &json!({"children": {"a": "1", "b": "2"}})));
        assert!(!alike(&written, &json!({"children": {"b": "2", "a": "1"}})));
    }

    #[test]
    fn an_entry_is_laid_out_as_its_schema_orders_it() {
        let value = json!({
            "dialect": "open", "codec": "responses", "wait": 90,
            "key": {"command": ["sh", "-c", "echo a b"]},
            "tls": {"fingerprint": "AB"},
            "limits": null,
            "models": {"m1": {"model": "x", "summary": "auto"}}
        });
        let drawn = form(&provider(), "p", &value, &Value::Null, &Offered::default());
        let tabs = Vec::from_iter(drawn.tabs.iter().map(|tab| tab.label.as_str()));
        assert_eq!(tabs, ["Models", "Connection", "Requests"]);
        // The name and the tag lead the tab the record shows its own rows in; the
        // variant's fields come before the record's own.
        let connection = &drawn.tabs[1];
        assert_eq!(
            keys(&connection.rows),
            ["", "dialect", "url", "key", "codec", "tls"]
        );
        assert_eq!(connection.folds[0].label, "Timeouts");
        assert_eq!(connection.note(), Note::Set(4));
        // A sourced command's words stay words; an either of names and a text is a
        // choice that takes the text.
        let Control::Secret(key) = &connection.rows[3].control else {
            panic!("a secret");
        };
        let words = vec!["sh".into(), "-c".into(), "echo a b".into()];
        assert_eq!(key.read, Read::Words(words));
        assert_eq!(
            key.blank(Some(SecretSource::Command)),
            Read::Words(Vec::new())
        );
        assert_eq!(key.blank(None), Read::Text(String::new()));
        // Read, not written: a secret says where it is read from, a choice its words.
        assert_eq!(connection.rows[3].words(), "Command: sh -c echo a b");
        assert_eq!(connection.rows[5].words(), "Fingerprint AB");
        assert!(matches!(
            &connection.rows[5].control,
            Control::Either { value: Some(v), text: Some(t), .. } if v == "fingerprint" && t == "AB"
        ));
        // A record sent or not as a whole has its row, and nothing more while not sent.
        let requests = &drawn.tabs[2];
        assert_eq!(keys(&requests.rows), ["summary", "limits"]);
        assert_eq!(requests.rows[1].state, State::Null);
        // Models are a table: their columns, and their other settings as overrides that
        // fall back to the entry's.
        let Control::Table {
            columns,
            entries,
            called,
            ..
        } = &drawn.tabs[0].rows[0].control
        else {
            panic!("a table");
        };
        assert_eq!(called.as_deref(), Some("model"));
        let heads = Vec::from_iter(columns.iter().map(|head| head.label.as_str()));
        assert_eq!(heads, ["Display name", "MODEL", "CODEC"]);
        assert_eq!(drawn.tabs[0].note(), Note::Count(1));
        let Some(Setting {
            control: Control::Select { left, .. },
            ..
        }) = &entries[0].cells[2]
        else {
            panic!("a codec");
        };
        assert_eq!(left, "Provider · responses");
        assert_eq!(
            keys(entries[0].overrides.iter().map(|(_, row)| row)),
            ["summary"]
        );
        // What is refused is of the deepest setting that leads to it; the entry as a whole
        // is of none.
        let at = |path: &[&str]| Vec::from_iter(path.iter().map(|key| (*key).to_owned()));
        let summary = at(&["models", "m1", "summary"]);
        assert_eq!(drawn.place(&summary), Some(&summary));
        assert_eq!(
            drawn.place(&at(&["key", "command", "0"])),
            Some(&at(&["key"]))
        );
        assert_eq!(drawn.place(&at(&["dialect2"])), None);
        // A setting that does not apply under the codec written is not drawn.
        let hosted = json!({"dialect": "hosted", "codec": "messages"});
        let other = form(&provider(), "p", &hosted, &Value::Null, &Offered::default());
        assert_eq!(keys(&other.tabs[2].rows), ["limits", "edge"]);
        let wait = &other.tabs[1].folds[0].rows[0];
        assert!(matches!(
            &wait.control,
            Control::Text { placeholder: Some(p), number: true, .. } if p == "30"
        ));
        // A table of entries heads their names and the record's columns, and each entry
        // reads as its columns' words.
        let Some(Shape::Map { value: model, .. }) =
            provider().field("models").map(|field| field.shape.clone())
        else {
            panic!("models by name");
        };
        let Shape::Record(model) = *model else {
            panic!("a model");
        };
        let labels = Vec::from_iter(
            super::heads(&model, "Name")
                .into_iter()
                .map(|head| head.label),
        );
        assert_eq!(labels, ["Name", "MODEL", "CODEC"]);
        let entry = json!({"model": "x", "codec": "messages"});
        assert_eq!(
            cells(&model, &entry),
            [("x".to_owned(), true), ("messages".to_owned(), false)]
        );
    }

    #[test]
    fn an_edit_writes_at_its_path_and_a_rename_never_loses_an_entry() {
        let record = provider();
        let models = json!({"A": {"model": "1"}, "AB": {"model": "2"}, "Z": {"model": "3"}});
        let mut value = json!({"dialect": "open", "url": "u", "models": models});
        let at = |name: &str| vec!["models".to_owned(), name.to_owned()];
        let onto = Edit::Rename("A".into());
        assert_eq!(
            apply(&record, &mut value, &at("AB"), onto),
            Err(Unnamed::Taken)
        );
        let blank = Edit::Rename(" ".into());
        assert_eq!(
            apply(&record, &mut value, &at("AB"), blank),
            Err(Unnamed::Empty)
        );
        apply(&record, &mut value, &at("A"), Edit::Rename("C".into())).unwrap();
        let renamed = json!({"C": {"model": "1"}, "AB": {"model": "2"}, "Z": {"model": "3"}});
        assert!(alike(&value["models"], &renamed));
        apply(&record, &mut value, &at("C"), Edit::Clear).unwrap();
        let kept = json!({"AB": {"model": "2"}, "Z": {"model": "3"}});
        assert!(alike(&value["models"], &kept));
        apply(&record, &mut value, &["wait".to_owned()], typed(true, "45")).unwrap();
        assert_eq!(value["wait"], json!(45));
        let hosted = Edit::Put(json!("hosted"));
        apply(&record, &mut value, &["dialect".to_owned()], hosted).unwrap();
        assert!(value.get("url").is_none());
        let mut one = record.tag.clone().unwrap();
        one.variants.truncate(1);
        let single = Record {
            tag: Some(one),
            ..Record::default()
        };
        assert_eq!(fresh(&single), json!({"dialect": "open"}));
        // Of a tag offering one variant, every entry is that kind, which nothing names.
        assert_eq!(kind(&single, &json!({"dialect": "open"})), None);
        assert_eq!(
            kind(&record, &json!({"dialect": "open"})).as_deref(),
            Some("Open")
        );
    }

    /// A form's holder may fix a setting, which the form then leaves out wherever it shows.
    #[test]
    fn a_form_leaves_out_what_its_holder_fixes() {
        let record = provider();
        let value = json!({"dialect": "open", "url": "http://a"});
        let drawn = form(&record, "p", &value, &Value::Null, &Offered::default());
        let has = |form: &Form| form.settings().any(|row| row.path == ["dialect"]);
        assert!(has(&drawn));
        assert!(!has(&drawn.without(&["dialect".to_owned()])));
    }

    /// A column of a choice among short words is drawn narrow; one with any longer name, wide.
    #[test]
    fn a_choice_of_short_words_is_narrow() {
        let named = |name: &str| Named {
            name: name.to_owned(),
            label: None,
            short: None,
            applies: None,
            group: None,
        };
        let short = Shape::Enum(vec![named("low"), named("high")]);
        let long = Shape::Enum(vec![named("low"), named("chat_completions")]);
        assert_eq!(Fit::of(&short), Fit::Choice { short: true });
        assert_eq!(Fit::of(&long), Fit::Choice { short: false });
    }

    #[test]
    fn a_secret_is_written_as_typed_or_read_and_a_kept_value_stays_kept() {
        let kept = secret(&Sources::Any(Vec::new()), Some(&kept_secret()), None, false);
        assert!(kept.kept);
        let empty = Read::Text(String::new());
        assert_eq!(kept.written(None, empty.clone()), Edit::Put(kept_secret()));
        let typed = Read::Text("new".into());
        assert_eq!(kept.written(None, typed), Edit::Put(json!("new")));
        let words = Read::Words(vec!["sh".into(), "-c".into(), "echo a b".into()]);
        let read = json!({"command": ["sh", "-c", "echo a b"]});
        let command = Some(SecretSource::Command);
        assert_eq!(kept.written(command, words), Edit::Put(read));
        let env = vec![SourceChoice::new(
            SecretSource::Env,
            "Environment variable",
            Shape::Text,
        )];
        let value = secret(&Sources::Bound(env), Some(&json!("v")), None, false);
        assert!(value.sources.is_empty());
        assert_eq!(value.written(None, empty.clone()), Edit::Clear);
        // A key saved kept, typed over and emptied again, is kept as it was saved; a header
        // saved kept the same, and one never saved stays by its name with nothing typed.
        let record = provider();
        let saved = json!({"dialect": "hosted", "key": kept_secret()});
        let mut draft = saved.clone();
        let at = |key: &str| vec![key.to_owned()];
        apply(&record, &mut draft, &at("key"), Edit::Put(json!("x"))).unwrap();
        let drawn = form(&record, "p", &draft, &saved, &Offered::default());
        let Some(Control::Secret(typed_over)) = drawn
            .settings()
            .find(|row| row.path == at("key"))
            .map(|row| row.control.clone())
        else {
            panic!("a secret");
        };
        assert!(!typed_over.kept);
        let edit = typed_over.written(None, empty.clone());
        apply(&record, &mut draft, &at("key"), edit).unwrap();
        assert_eq!(draft, saved);
        let headers = Sources::Any(Vec::new());
        let saved = json!({"kept": kept_secret()});
        let typed = secret(&headers, Some(&json!("x")), saved.get("kept"), true);
        assert_eq!(typed.written(None, empty.clone()), Edit::Put(kept_secret()));
        let fresh = secret(&headers, Some(&json!("x")), saved.get("new"), true);
        assert_eq!(fresh.written(None, empty.clone()), Edit::Put(json!("")));
        // A pair renamed keeps its secret, naming where it was kept, which an emptied field
        // goes back to too, however often it is renamed; given its name back it keeps it in
        // place; one removed is not what another renamed onto its name goes back to.
        let headers = Shape::Map {
            key: Some("Header".to_owned()),
            names: None,
            value: Box::new(Shape::Secret(Sources::Any(Vec::new()))),
            ordered: false,
            called: None,
        };
        let record = Record {
            fields: vec![field("headers", LeftOut::Allowed, headers)],
            ..Record::default()
        };
        let saved = json!({"headers": {"H1": kept_secret(), "H2": kept_secret()}});
        let at = |name: &str| vec!["headers".to_owned(), name.to_owned()];
        let drawn = |entry: &Entry, name: &str| {
            let drawn = entry.form(&record, "e", &Offered::default());
            let row = drawn
                .settings()
                .find(|row| row.path == ["headers"])
                .cloned();
            let Some(Control::Secrets { entries, .. }) = row.map(|row| row.control) else {
                panic!("headers");
            };
            entries
                .into_iter()
                .find(|(held, _)| held == name)
                .unwrap()
                .1
        };
        let emptied =
            |entry: &Entry, name: &str| drawn(entry, name).written(None, Read::Text(String::new()));
        let mut entry = Entry::saved(saved.clone());
        entry.apply(&record, &at("H1"), Edit::Clear).unwrap();
        entry
            .apply(&record, &at("H2"), Edit::Rename("H1".into()))
            .unwrap();
        let from =
            |name: &str| moved_secret(&[Segment::Key("headers".into()), Segment::Key(name.into())]);
        assert_eq!(entry.value()["headers"], json!({"H1": from("H2")}));
        assert!(drawn(&entry, "H1").kept);
        entry
            .apply(&record, &at("H1"), Edit::Put(json!("typed")))
            .unwrap();
        assert_eq!(emptied(&entry, "H1"), Edit::Put(from("H2")));
        let mut entry = Entry::saved(saved);
        entry
            .apply(&record, &at("H2"), Edit::Rename("X".into()))
            .unwrap();
        entry
            .apply(&record, &at("X"), Edit::Rename("Y".into()))
            .unwrap();
        assert_eq!(entry.value()["headers"]["Y"], from("H2"));
        entry
            .apply(&record, &at("Y"), Edit::Rename("H2".into()))
            .unwrap();
        assert_eq!(entry.value()["headers"]["H2"], kept_secret());
        assert!(drawn(&entry, "H2").kept);
        assert_eq!(emptied(&entry, "H1"), Edit::Put(kept_secret()));
        entry
            .apply(&record, &at("H1"), Edit::Rename("Z".into()))
            .unwrap();
        entry
            .apply(&record, &at("Z"), Edit::Put(json!("typed")))
            .unwrap();
        entry
            .apply(&record, &at("Z"), Edit::Rename("H1".into()))
            .unwrap();
        assert_eq!(entry.value()["headers"]["H1"], json!("typed"));
        // The same of a secret within an entry of a mapping, renamed and given its name back.
        let server = Record {
            fields: vec![field(
                "token",
                LeftOut::Allowed,
                Shape::Secret(Sources::Any(Vec::new())),
            )],
            ..Record::default()
        };
        let record = Record {
            fields: vec![field(
                "servers",
                LeftOut::Allowed,
                Shape::Map {
                    key: None,
                    names: None,
                    value: Box::new(Shape::Record(server)),
                    ordered: false,
                    called: None,
                },
            )],
            ..Record::default()
        };
        let token = |entry: &Entry, name: &str| {
            let drawn = entry.form(&record, "e", &Offered::default());
            let row = drawn
                .settings()
                .find(|row| row.path == ["servers", name, "token"])
                .cloned();
            let Some(Control::Secret(secret)) = row.map(|row| row.control) else {
                panic!("token");
            };
            secret
        };
        let mut entry = Entry::saved(json!({"servers": {"a": {"token": kept_secret()}}}));
        let at = |name: &str| vec!["servers".to_owned(), name.to_owned()];
        entry
            .apply(&record, &at("a"), Edit::Rename("b".into()))
            .unwrap();
        let was = ["servers", "a", "token"].map(|key| Segment::Key(key.into()));
        assert!(token(&entry, "b").kept);
        assert_eq!(entry.value()["servers"]["b"]["token"], moved_secret(&was));
        entry
            .apply(&record, &at("b"), Edit::Rename("a".into()))
            .unwrap();
        assert_eq!(entry.value()["servers"]["a"]["token"], kept_secret());
        // One cleared is not what a field typed in its place and emptied goes back to.
        let record = provider();
        let mut entry = Entry::saved(json!({"dialect": "hosted", "key": kept_secret()}));
        entry
            .apply(&record, &["key".to_owned()], Edit::Clear)
            .unwrap();
        entry
            .apply(&record, &["key".to_owned()], Edit::Put(json!("x")))
            .unwrap();
        let drawn = entry.form(&record, "p", &Offered::default());
        let Some(Control::Secret(key)) = (drawn.settings())
            .find(|row| row.path == ["key"])
            .map(|row| row.control.clone())
        else {
            panic!("a secret");
        };
        assert_eq!(key.written(None, Read::Text(String::new())), Edit::Clear);
    }
}
