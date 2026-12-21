//! The values of a layer edited together. One request saves the changed
//! rows, each over the revision it had when it was first edited.

use std::collections::BTreeMap;
use std::sync::Arc;

use indexmap::IndexMap;
use serde_json::{Map, Value};
use skyhook_base::decode::{Layer, LeftOut, Record, Shape};
use skyhook_display::config::Revision;
use skyhook_display::config::effective::{EffectiveEntry, Shown};
use skyhook_display::config::row::{Name, Row};

use super::{
    Change, Changing, Edits, Expected, Feedback, Kind, Refusal, Section, Written, models, origin,
    run_with,
};
use crate::settings::{self, Choice, Control, Edit, Form, Offered, Path, Setting, Unnamed};

/// The session defaults, in form order. Each is a separate document row.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum DefaultKey {
    Model,
    Delegation,
    Approvals,
    Depth,
}

impl DefaultKey {
    pub const ALL: [Self; 4] = [Self::Model, Self::Delegation, Self::Approvals, Self::Depth];

    pub fn key(self) -> &'static str {
        match self {
            Self::Model => "default_model",
            Self::Delegation => "default_delegation",
            Self::Approvals => "default_approvals",
            Self::Depth => "max_child_depth",
        }
    }

    pub fn holds(row: &Row) -> bool {
        matches!(row, Row::Value { machine: None, key } if Self::ALL.iter().any(|k| k.key() == key.as_str()))
    }

    fn row(self) -> Row {
        Row::Value {
            machine: None,
            key: self.key().parse().expect("a default key"),
        }
    }
}

/// The entry `name` of the top level's `section`, where `name` may name one.
fn entry(section: &str, name: &str) -> Option<Row> {
    Some(Row::Entry {
        machine: None,
        section: section.parse().ok()?,
        name: name.parse().ok()?,
    })
}

/// The last read (including an acknowledged write) and any typing over it.
#[derive(Debug, Default)]
struct Field {
    read: Option<Value>,
    at: Expected,
    edits: Edits,
    typed: Option<Value>,
    // An invalid spelling cannot key the table: it may even name another row.
    // Keep editing this field at its last usable path until the name is fixed.
    invalid: Option<(String, Unnamed)>,
}

impl Field {
    fn value(&self) -> Option<&Value> {
        if !self.edits.changed() {
            self.read.as_ref()
        } else {
            self.typed.as_ref()
        }
    }

    fn set(&mut self, value: Option<Value>) {
        if value.is_none() {
            self.invalid = None;
        }
        self.edits.edit();
        self.typed = value;
        self.settle();
    }

    fn settle(&mut self) {
        let unchanged = self.invalid.is_none() && same(self.read.as_ref(), self.typed.as_ref());
        if self.edits.settle(&self.at, unchanged) {
            self.typed = None;
        }
    }

    fn revert(&mut self) {
        self.edits.cancel();
        self.invalid = None;
        self.typed = None;
        self.edits.settle(&self.at, true);
    }

    fn saved(&mut self, change: Change, revision: Option<Revision>) {
        // Before the push, acknowledge locally. Don't treat the acknowledged
        // value as a push: the subscription may still be several writes behind.
        self.edits.saved(revision);
        if !self.edits.changed() {
            self.invalid = None;
        }
        if self.edits.past.last() == Some(&self.at) {
            self.at.clone_from(&self.edits.expected);
            self.read = match change {
                Change::Put(value) => Some(value),
                _ => None,
            };
        } else {
            self.edits.past.clear();
        }
        self.settle();
    }

    fn follow(&mut self, read: Option<&Value>, at: Expected) {
        let awaiting = !self.edits.past.is_empty();
        if self.edits.follows(&at) && (self.at != at || awaiting) {
            self.read = read.cloned();
            self.at = at;
            self.settle();
        }
    }
}

fn same(left: Option<&Value>, right: Option<&Value>) -> bool {
    match (left, right) {
        (Some(left), Some(right)) => settings::alike(left, right),
        (None, None) => true,
        _ => false,
    }
}

#[derive(Default)]
pub struct ValuesDraft {
    layer: Layer,
    rows: IndexMap<Row, Field>,
    saving: Option<Arc<SentValues>>,
    pub refused: Option<Feedback<Arc<SentValues>>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ValueAction {
    Save,
    Delete,
    Overwrite,
}

/// The very changes sent in one request. Reverting or changing layers retires
/// that request, even if a subsequent draft submits the same changes.
#[derive(Clone, Debug, PartialEq)]
pub struct SentValues {
    pub deleting: bool,
    pub layer: Layer,
    pub changes: Vec<Changing>,
}

impl ValuesDraft {
    /// Follow the layer's own rows. Keep a row absent from the read while it has
    /// typing or a write the subscription has yet to see.
    pub fn follow(&mut self, layer: Layer, holds: impl Fn(&Row) -> bool, held: &[EffectiveEntry]) {
        if self.layer != layer {
            *self = Self {
                layer,
                ..Self::default()
            };
        }
        let mut unread = std::mem::take(&mut self.rows);
        self.rows.reserve(unread.len());
        for entry in held
            .iter()
            .filter(|e| e.layer == origin(layer) && holds(&e.row))
        {
            let Shown::Written(written) = &entry.shown else {
                continue;
            };
            let at = Expected::Revision(written.revision.clone());
            let mut field = unread
                .get_mut(&entry.row)
                .map(std::mem::take)
                .unwrap_or_default();
            field.follow(Some(&written.value), at);
            self.rows.insert(entry.row.clone(), field);
        }
        // Taken fields are empty. The rest keep their relative order after the
        // rows read from the server, including additions still awaiting a push.
        for (row, mut field) in unread {
            field.follow(None, Expected::Absent);
            if field.edits.changed()
                || field.edits.saving()
                || field.read.is_some()
                || !field.edits.past.is_empty()
            {
                self.rows.insert(row, field);
            }
        }
    }

    /// References use the entries available to this layer. Leaving a personal
    /// default out inherits the shared setting, not the schema's fallback.
    pub fn defaults(&self, record: &Record, held: &[EffectiveEntry]) -> Vec<Setting> {
        DefaultKey::ALL
            .into_iter()
            .filter_map(|key| self.default_setting(key, record, held))
            .collect()
    }

    fn default_setting(
        &self,
        key: DefaultKey,
        record: &Record,
        held: &[EffectiveEntry],
    ) -> Option<Setting> {
        let mut offered = Offered::default();
        if key == DefaultKey::Model {
            offered.models = models(held, self.layer);
        }
        let written = self.value(&key.row());
        let mut values = Map::new();
        if let Some(value) = written {
            values.insert(key.key().to_owned(), value.clone());
        }
        let mut row = settings::setting(record, key.key(), &Value::Object(values), &offered)?;
        if key == DefaultKey::Delegation {
            // The schema describes delegation names as text, unlike model references.
            let items = run_with(&Kind::of(Section::Delegations), self.layer, held);
            let value = written.and_then(Value::as_str);
            row.control = Control::Select {
                options: Choice::references(items.iter().map(|item| item.name.as_str()), value),
                value: value.map(str::to_owned),
                left: String::new(),
            };
        }
        let personal = self.layer == Layer::User;
        match &mut row.control {
            Control::Select { left, options, .. } => {
                if key == DefaultKey::Approvals {
                    for option in options.iter_mut() {
                        if let Some(initial) = option.label.get_mut(..1) {
                            initial.make_ascii_uppercase();
                        }
                    }
                    if let LeftOut::Default(Value::String(default)) =
                        &record.field(key.key())?.left_out
                        && let Some(option) = options.iter().find(|option| option.name == *default)
                    {
                        *left = format!("Default · {}", option.label);
                    }
                } else {
                    *left = "None".to_owned();
                }
                if personal {
                    *left = "Shared".to_owned();
                }
            }
            Control::Text { placeholder, .. } if key == DefaultKey::Depth => {
                row.label = "Delegation depth".to_owned();
                if personal {
                    *placeholder = Some("Shared".to_owned());
                }
            }
            _ => {}
        }
        Some(row)
    }

    pub fn edit_default(&mut self, key: DefaultKey, edit: Edit) {
        match edit {
            Edit::Put(value) => self.set(key.row(), Some(value)),
            Edit::Clear => self.set(key.row(), None),
            Edit::Rename(_) => {}
        }
    }

    fn value(&self, row: &Row) -> Option<&Value> {
        self.rows.get(row)?.value()
    }

    fn set(&mut self, row: Row, value: Option<Value>) {
        self.rows.entry(row).or_default().set(value);
    }

    /// Entries in their order as read, then those added locally, including
    /// additions acknowledged before the subscription reads them.
    pub fn table(&self, section: &Name) -> Map<String, Value> {
        self.rows
            .iter()
            .filter_map(|(row, field)| match row {
                Row::Entry {
                    machine: None,
                    section: held,
                    name,
                } if held == section => Some((name.as_str().to_owned(), field.value()?.clone())),
                _ => None,
            })
            .collect()
    }

    fn invalid_names(&self) -> impl Iterator<Item = ((&str, &str), &str, Unnamed)> {
        self.rows.iter().filter_map(|(row, field)| {
            let (raw, error) = field.invalid.as_ref()?;
            let Row::Entry { section, name, .. } = row else {
                return None;
            };
            Some(((section.as_str(), name.as_str()), raw.as_str(), *error))
        })
    }

    /// Draw the spelling being edited without changing the paths of the table cells.
    pub fn show_names(&self, table: &mut Setting) {
        let Control::Table { entries, .. } = &mut table.control else {
            return;
        };
        for ((section, key), raw, _) in self.invalid_names() {
            if let Some(cell) = entries
                .iter_mut()
                .find(|item| item.name == key)
                .and_then(|item| item.cells.first_mut())
                .and_then(Option::as_mut)
                && cell.path.first().is_some_and(|name| name == section)
            {
                cell.control = Control::Name(raw.to_owned());
            }
        }
    }

    pub fn name_errors(&self) -> Vec<(Path, String)> {
        self.invalid_names()
            .map(|((section, name), _, error)| {
                (vec![section.to_owned(), name.to_owned()], error.to_string())
            })
            .collect()
    }

    /// A table control names the row and then the setting within it. Don't
    /// reconstruct or diff the other entries to edit this one.
    pub fn edit(&mut self, shape: &Shape, path: &[String], edit: Edit) -> Result<(), Unnamed> {
        let [section, name, within @ ..] = path else {
            return Ok(());
        };
        let Some(row) = entry(section, name) else {
            return Ok(());
        };
        if !within.is_empty() {
            if let Some(Shape::Record(record)) = row.shape(shape) {
                let mut value = self.value(&row).cloned().unwrap_or_default();
                settings::apply(record, &mut value, within, edit)?;
                self.set(row, Some(value));
            }
            return Ok(());
        }
        match edit {
            Edit::Put(value) => self.set(row, Some(value)),
            Edit::Clear => self.set(row, None),
            Edit::Rename(to) => {
                let checked = settings::entry_name(&to, Some(name), |target| {
                    self.value(&row.renamed(target.clone())).is_some()
                });
                let Some(field) = self.rows.get_mut(&row) else {
                    return Ok(());
                };
                let Some(value) = field.value().cloned() else {
                    return Ok(());
                };
                let target = match checked {
                    Err(error) => {
                        field.invalid = Some((to, error));
                        field.set(Some(value));
                        return Ok(());
                    }
                    Ok(target) if target.as_str() == name => {
                        field.invalid = None;
                        field.settle();
                        return Ok(());
                    }
                    Ok(target) => row.renamed(target),
                };
                // Keep the original slot for revert, the new name just before it.
                field.set(None);
                let mut renamed = self.rows.shift_remove(&target).unwrap_or_default();
                renamed.set(Some(value));
                let place = self.rows.get_index_of(&row).expect("the renamed row");
                self.rows.shift_insert(place, target, renamed);
            }
        }
        Ok(())
    }

    pub fn dirty(&self) -> bool {
        self.rows.values().any(|field| field.edits.changed())
    }

    pub fn blocked(&self) -> bool {
        self.saving.is_some() || self.rows.values().any(|field| field.invalid.is_some())
    }

    /// Delete the saved rows, not the values being edited. In particular, a
    /// pending rename neither hides the original nor adds a deletion.
    pub fn submit(&mut self, action: ValueAction) -> Option<Arc<SentValues>> {
        let overwrite = match action {
            ValueAction::Overwrite => Some(self.refused.as_ref()?.stale.as_ref()?),
            _ => None,
        };
        let deleting = overwrite.map_or(action == ValueAction::Delete, |sent| sent.deleting);
        if self.saving.is_some() || (!deleting && self.blocked()) {
            return None;
        }
        let mut changes = Vec::new();
        let mut send = |row: &Row, field: &mut Field, change| {
            changes.push(Changing {
                row: row.clone(),
                change,
                expected: field.edits.submit(field.at.clone(), overwrite.is_some()),
            });
        };
        if let Some(sent) = overwrite.filter(|sent| sent.deleting) {
            // A new assignment may have arrived since the deletion was confirmed.
            for change in &sent.changes {
                if let Some(field) = self.rows.get_mut(&change.row).filter(|f| f.read.is_some()) {
                    send(&change.row, field, Change::Delete);
                }
            }
        } else {
            for (row, field) in &mut self.rows {
                if deleting {
                    if field.read.is_some() {
                        send(row, field, Change::Delete);
                    }
                } else if field.edits.changed() {
                    let change = field.typed.clone().map_or(Change::Delete, Change::Put);
                    send(row, field, change);
                }
            }
        }
        if changes.is_empty() {
            // The rows of a stale deletion may all have gone meanwhile.
            if overwrite.is_some() {
                self.refused = None;
            }
            return None;
        }
        let sent = Arc::new(SentValues {
            deleting,
            layer: self.layer,
            changes,
        });
        self.saving = Some(sent.clone());
        self.refused = None;
        Some(sent)
    }

    /// Only a non-stale deletion refusal belongs on the confirmation card.
    pub fn answer(
        &mut self,
        sent: Arc<SentValues>,
        answer: Result<Vec<Written>, Refusal>,
        form: Option<&Form>,
    ) -> Option<String> {
        self.saving.take_if(|held| Arc::ptr_eq(held, &sent))?;
        match answer {
            Ok(written) => {
                let mut revisions: BTreeMap<_, _> =
                    written.into_iter().map(|w| (w.row, w.revision)).collect();
                for change in Arc::unwrap_or_clone(sent).changes {
                    let field = self.rows.get_mut(&change.row).expect("a submitted row");
                    field.saved(change.change, revisions.remove(&change.row));
                }
            }
            Err(refusal) => {
                for change in &sent.changes {
                    let field = self.rows.get_mut(&change.row).expect("a submitted row");
                    field.edits.cancel();
                    field.settle();
                }
                let deleting = sent.deleting;
                let feedback = refusal.feedback(sent, |row, path| {
                    let at = form?.place(path)?;
                    (!deleting && at.len() >= row.path().len()).then(|| at.clone())
                });
                if deleting && feedback.stale.is_none() {
                    return feedback.said;
                }
                self.refused = Some(feedback);
            }
        }
        None
    }

    pub fn revert(&mut self) {
        self.refused = None;
        self.saving = None;
        for field in self.rows.values_mut() {
            field.revert();
        }
    }

    /// Drop edits of stale rows only.
    pub fn reload(&mut self) {
        self.refused = None;
        for field in self.rows.values_mut() {
            if field.edits.expected != field.at && !field.edits.saving() {
                field.revert();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use skyhook_display::config::effective::Origin;

    use super::super::tests::{refusal, written};
    use super::*;

    fn revision(at: &str) -> Revision {
        Revision::new(at.to_owned())
    }

    /// Puts, additions and deletions, with the push before or after the answer.
    /// Whatever the last edit, the next save writes just its difference from
    /// the acknowledged value, over the acknowledged revision.
    #[test]
    fn a_values_save_rebases_the_latest_edit() {
        let section = "models".parse().unwrap();
        let row = entry("models", "x").unwrap();
        let read = |value: Option<u8>, at| {
            value
                .into_iter()
                .map(|v| written(Origin::User, row.clone(), json!(v), at, false))
                .collect::<Vec<_>>()
        };
        for (original, sent) in [(None, Some(2)), (Some(1), None), (Some(1), Some(2))] {
            let held = read(original, "1");
            let pushed = read(sent, "2");
            let written = sent.map(|_| Written {
                row: row.clone(),
                revision: revision("2"),
            });
            let expected = sent.map_or(Expected::Absent, |_| Expected::Revision(revision("2")));
            for latest in [None, Some(1u8), Some(2), Some(3)] {
                for push_first in [false, true] {
                    let mut draft = ValuesDraft::default();
                    draft.follow(Layer::User, |_| true, &held);
                    draft.set(row.clone(), sent.map(Value::from));
                    let save = draft.submit(ValueAction::Save).unwrap();
                    assert!(draft.submit(ValueAction::Save).is_none());
                    if latest != sent {
                        draft.set(row.clone(), latest.map(Value::from));
                    }
                    if push_first {
                        draft.follow(Layer::User, |_| true, &pushed);
                    }
                    draft.answer(save, Ok(written.clone().into_iter().collect()), None);
                    assert_eq!(
                        draft.table(&section).get("x"),
                        latest.map(Value::from).as_ref()
                    );
                    draft.follow(
                        Layer::User,
                        |_| true,
                        if push_first { &pushed } else { &held },
                    );
                    let next = draft.submit(ValueAction::Save);
                    let actual = next.as_ref().map(|next| &next.changes[0]);
                    let expected = (latest != sent).then(|| Changing {
                        row: row.clone(),
                        change: latest.map_or(Change::Delete, |v| Change::Put(json!(v))),
                        expected: Some(expected.clone()),
                    });
                    assert_eq!(actual, expected.as_ref());
                    draft.follow(Layer::User, |_| true, &pushed);
                    assert_eq!(draft.value(&row), latest.map(Value::from).as_ref());
                }
            }
        }
    }

    #[test]
    fn a_form_answer_belongs_to_its_submission() {
        let row = DefaultKey::Depth.row();
        for switch in [false, true] {
            let mut draft = ValuesDraft::default();
            draft.set(row.clone(), Some(json!(1)));
            let first = draft.submit(ValueAction::Save).unwrap();
            if switch {
                draft.follow(Layer::System, |_| true, &[]);
                draft.follow(Layer::User, |_| true, &[]);
            } else {
                draft.revert();
            }
            draft.set(row.clone(), Some(json!(2)));
            let second = draft.submit(ValueAction::Save).unwrap();
            draft.answer(first, Err(refusal("late", true)), None);
            assert_eq!(draft.refused, None);
            assert!(draft.submit(ValueAction::Save).is_none());
            draft.answer(
                second,
                Ok(vec![Written {
                    row: row.clone(),
                    revision: revision("2"),
                }]),
                None,
            );
            assert!(!draft.dirty());
            assert_eq!(draft.value(&row), Some(&json!(2)));
        }
    }

    #[test]
    fn defaults_inherit_by_layer_and_save_changed_rows_together() {
        use skyhook_base::decode::{Field, Named};
        let field = |key: DefaultKey, shape, default| Field {
            key: key.key().to_owned(),
            label: None,
            group: None,
            shape,
            left_out: LeftOut::Default(default),
            null: false,
            applies: None,
            text: Default::default(),
        };
        let record = Record {
            fields: vec![
                field(
                    DefaultKey::Approvals,
                    Shape::Enum(vec![Named::new("allow"), Named::new("ask")]),
                    json!("allow"),
                ),
                field(
                    DefaultKey::Depth,
                    Shape::Integer { min: 0, max: 10 },
                    json!(6),
                ),
            ],
            ..Record::default()
        };
        let held = [
            written(
                Origin::System,
                DefaultKey::Depth.row(),
                json!(3),
                "1",
                false,
            ),
            written(Origin::User, DefaultKey::Depth.row(), json!(1), "2", true),
        ];
        let mut draft = ValuesDraft::default();
        for (layer, hint, left, expected) in [
            (Layer::System, "6", "Default · Allow", "1"),
            (Layer::User, "Shared", "Shared", "2"),
        ] {
            draft.follow(layer, DefaultKey::holds, &held);
            draft.edit_default(DefaultKey::Depth, Edit::Clear);
            let control = |key| draft.default_setting(key, &record, &held).unwrap().control;
            assert!(
                matches!(control(DefaultKey::Depth), Control::Text { placeholder: Some(value), number: true, .. } if value == hint)
            );
            assert!(
                matches!(control(DefaultKey::Approvals), Control::Select { left: label, .. } if label == left)
            );
            draft.edit_default(DefaultKey::Approvals, Edit::Put(json!("ask")));
            let sent = draft.submit(ValueAction::Save).unwrap();
            assert_eq!(sent.layer, layer);
            assert_eq!(
                sent.changes,
                [
                    Changing {
                        row: DefaultKey::Depth.row(),
                        change: Change::Delete,
                        expected: Some(Expected::Revision(revision(expected)))
                    },
                    Changing {
                        row: DefaultKey::Approvals.row(),
                        change: Change::Put(json!("ask")),
                        expected: Some(Expected::Absent)
                    },
                ]
            );
            let mut refused = refusal("invalid configuration", false);
            refused.diagnostics = serde_json::from_value(json!([
                {"key":"max_child_depth", "path":["max_child_depth"], "message":"out of range"},
                {"key":"default_mode", "path":["default_mode"], "message":"unknown mode"},
                {"path":[], "message":"missing provider"}
            ]))
            .unwrap();
            let form = Form {
                rows: draft.defaults(&record, &held),
                ..Form::default()
            };
            draft.answer(sent, Err(refused), Some(&form));
            let feedback = draft.refused.as_ref().unwrap();
            assert_eq!(
                feedback.notes,
                [(
                    vec!["max_child_depth".to_owned()],
                    "out of range".to_owned()
                )]
            );
            assert_eq!(
                feedback.said.as_deref(),
                Some("unknown mode missing provider")
            );
        }
    }

    #[test]
    fn a_product_refusal_names_the_child_and_its_setting() {
        let record: Record = serde_json::from_value(json!({"fields": [{
            "key": "models", "left_out": "allowed", "null": false,
            "shape": {"map": {"value": {"record": {"columns": ["roles"], "fields": [{
                "key": "roles", "left_out": "refused", "null": false,
                "shape": {"list": {"item": "text", "empty": true}}
            }]}}}}
        }]}))
        .unwrap();
        let mut draft = ValuesDraft::default();
        let assignment = json!({"roles": ["unknown"]});
        draft.set(entry("models", "p/m").unwrap(), Some(assignment));
        let form = settings::form(
            &record,
            "",
            &json!({"models": draft.table(&"models".parse().unwrap())}),
            &Value::Null,
            &Offered::default(),
        );
        let save = draft.submit(ValueAction::Save).unwrap();
        let mut refused = refusal("invalid settings", false);
        refused.diagnostics = serde_json::from_value(json!([
            {"section":"models", "name":"p/m", "path":["models", "p/m"], "message":"unknown model"},
            {"section":"models", "name":"p/m", "path":["models", "p/m", "roles", 0], "message":"unknown role"}
        ])).unwrap();
        draft.answer(save, Err(refused), Some(&form));
        let feedback = draft.refused.as_ref().unwrap();
        assert_eq!(feedback.said, None);
        assert_eq!(
            feedback.notes,
            [
                (
                    vec!["models".to_owned(), "p/m".to_owned()],
                    "unknown model".to_owned()
                ),
                (
                    vec!["models".to_owned(), "p/m".to_owned(), "roles".to_owned()],
                    "unknown role".to_owned()
                )
            ]
        );
    }

    #[test]
    fn refusing_a_table_delete_keeps_the_edits_separate_from_the_deletion() {
        let section = "models".parse().unwrap();
        let row = |name| entry("models", name).unwrap();
        let held = [written(Origin::User, row("x"), json!(1), "1", false)];
        let mut draft = ValuesDraft::default();
        draft.follow(Layer::User, |_| true, &held);
        let delete = draft.submit(ValueAction::Delete).unwrap();
        assert_eq!(draft.value(&row("x")), Some(&json!(1)));
        let mut refused = refusal("invalid configuration", false);
        refused.diagnostics = serde_json::from_value(json!([
            {"section":"models", "name":"x", "path":["models", "x"], "message":"still in use"}
        ]))
        .unwrap();
        assert_eq!(
            draft.answer(delete, Err(refused), None).as_deref(),
            Some("still in use")
        );
        assert!(!draft.dirty());
        assert!(draft.submit(ValueAction::Save).is_none());

        draft.set(row("x"), Some(json!(2)));
        draft.set(row("new"), Some(json!(3)));
        let retry = draft.submit(ValueAction::Delete).unwrap();
        assert_eq!(
            retry.changes,
            [Changing {
                row: row("x"),
                change: Change::Delete,
                expected: Some(Expected::Revision(revision("1")))
            }]
        );
        draft.set(row("x"), Some(json!(4)));
        draft.answer(retry, Err(refusal("in use", false)), None);
        assert_eq!(Value::Object(draft.table(&section)), json!({"x":4,"new":3}));
        let save = draft.submit(ValueAction::Save).unwrap();
        assert!(
            save.changes
                .iter()
                .all(|change| matches!(change.change, Change::Put(_)))
        );
        draft.answer(save, Err(refusal("refused", false)), None);

        let delete = draft.submit(ValueAction::Delete).unwrap();
        let changed = [
            written(Origin::User, row("x"), json!(5), "2", false),
            written(Origin::User, row("later"), json!(6), "3", false),
        ];
        draft.follow(Layer::User, |_| true, &changed);
        assert_eq!(
            draft.answer(delete, Err(refusal("changed", true)), None),
            None
        );
        let overwrite = draft.submit(ValueAction::Overwrite).unwrap();
        assert_eq!(
            overwrite.changes,
            [Changing {
                row: row("x"),
                change: Change::Delete,
                expected: None
            }]
        );
        draft.follow(Layer::User, |_| true, &changed[1..]);
        draft.answer(overwrite, Ok(vec![]), None);
        assert_eq!(draft.value(&row("later")), Some(&json!(6)));
        assert_eq!(draft.value(&row("x")), None);
    }

    /// A refusal holds the changes over their first revisions. Reload drops only
    /// stale edits, overwrite writes them without preconditions.
    #[test]
    fn a_table_changes_only_the_rows_edited() {
        let section = "models".parse().unwrap();
        let row = |name| entry("models", name).unwrap();
        let held = [
            written(Origin::System, row("shared"), json!(0), "1", false),
            written(Origin::User, row("x"), json!(1), "1", false),
            written(Origin::User, row("y"), json!(2), "2", false),
        ];
        let mut draft = ValuesDraft::default();
        draft.follow(Layer::User, |_| true, &held);
        let shape = Shape::Record(Default::default());
        let path = |name: &str| ["models".to_owned(), name.to_owned()];
        draft
            .edit(&shape, &path("x"), Edit::Rename("y".into()))
            .unwrap();
        assert_eq!(
            draft.name_errors(),
            [(path("x").to_vec(), Unnamed::Taken.to_string())]
        );
        assert!(draft.dirty());
        assert!(draft.submit(ValueAction::Save).is_none());
        assert!(draft.submit(ValueAction::Overwrite).is_none());
        assert_eq!(draft.value(&row("y")), Some(&json!(2)));
        draft.revert();
        assert!(!draft.blocked());
        assert!(!draft.dirty());
        draft
            .edit(&shape, &path("x"), Edit::Rename("z".into()))
            .unwrap();
        assert!(settings::alike(
            &Value::Object(draft.table(&section)),
            &json!({"z": 1, "y": 2})
        ));
        draft.revert();
        assert!(settings::alike(
            &Value::Object(draft.table(&section)),
            &json!({"x": 1, "y": 2})
        ));
        draft.edit(&shape, &path("x"), Edit::Put(json!(3))).unwrap();
        draft.edit(&shape, &path("y"), Edit::Clear).unwrap();
        let changed = [
            written(Origin::User, row("x"), json!(4), "3", false),
            held[2].clone(),
            written(Origin::User, row("z"), json!(5), "4", false),
        ];
        draft.follow(Layer::User, |_| true, &changed);
        assert_eq!(
            Value::Object(draft.table(&section)),
            json!({"x": 3, "z": 5})
        );
        let save = draft.submit(ValueAction::Save).unwrap();
        assert_eq!(save.changes.len(), 2);
        assert_eq!(
            save.changes[0].expected,
            Some(Expected::Revision(revision("1")))
        );
        draft.answer(save, Err(refusal("stale", true)), None);
        let overwrite = draft.submit(ValueAction::Overwrite).unwrap();
        assert!(overwrite.changes.iter().all(|c| c.expected.is_none()));
        draft.answer(overwrite, Err(refusal("refused", false)), None);
        draft.reload();
        assert_eq!(
            draft.submit(ValueAction::Save).unwrap().changes,
            [Changing {
                row: row("y"),
                change: Change::Delete,
                expected: Some(Expected::Revision(revision("2")))
            }]
        );
    }
}
