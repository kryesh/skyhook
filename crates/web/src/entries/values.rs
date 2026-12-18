//! The values of a layer edited together. One request saves the changed
//! rows, each over the revision it had when it was first edited.

use std::collections::BTreeMap;
use std::sync::Arc;

use indexmap::IndexMap;
use serde_json::{Map, Value};
use skyhook_base::decode::{Layer, Shape};
use skyhook_display::config::effective::{EffectiveEntry, Shown};
use skyhook_display::config::row::{Name, Row};

use super::{Change, Changing, Edits, Expected, Written, origin};
use crate::settings::{self, Edit, Unnamed};

/// The value `key` of the document's top level.
pub fn top(key: &Name) -> Row {
    Row::Value {
        machine: None,
        key: key.clone(),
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
}

impl Field {
    fn value(&self) -> Option<&Value> {
        if self.edits.typed == 0 {
            self.read.as_ref()
        } else {
            self.typed.as_ref()
        }
    }

    fn set(&mut self, value: Option<Value>) {
        self.edits.typed += 1;
        self.typed = value;
        self.settle();
    }

    fn settle(&mut self) {
        // Returning to the old value during a save is itself an edit over the
        // submitted value. Only compare with the baseline once the answer is known.
        if self.edits.submitted.is_none()
            && (self.edits.typed == 0 || same(self.read.as_ref(), self.typed.as_ref()))
        {
            self.revert();
        }
    }

    fn revert(&mut self) {
        self.edits.submitted = None;
        self.edits.typed = 0;
        self.typed = None;
        self.edits.expected.clone_from(&self.at);
    }

    fn saved(&mut self, change: Change, at: Expected) {
        // Before the push, acknowledge locally. Don't treat the acknowledged
        // value as a push: the subscription may still be several writes behind.
        self.edits.saved(at.clone());
        if self.edits.past.last() == Some(&self.at) {
            self.at = at;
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
    pub refused: Option<(String, bool)>,
}

/// The very changes sent in one request. Reverting or changing layers retires
/// that request, even if a subsequent draft submits the same changes.
#[derive(Clone, Debug)]
pub struct SentValues {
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
            if field.edits.typed != 0 || field.read.is_some() || !field.edits.past.is_empty() {
                self.rows.insert(row, field);
            }
        }
    }

    pub fn value(&self, row: &Row) -> Option<&Value> {
        self.rows.get(row)?.value()
    }

    pub fn set(&mut self, row: Row, value: Option<Value>) {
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
                if to == *name {
                    return Ok(());
                }
                let target = row.renamed(to.parse().map_err(|_| Unnamed::Empty)?);
                if self.value(&target).is_some() {
                    return Err(Unnamed::Taken);
                }
                // Keep the original slot for revert, the new name just before it.
                let Some(value) = self.value(&row).cloned() else {
                    return Ok(());
                };
                self.set(row.clone(), None);
                let mut renamed = self.rows.shift_remove(&target).unwrap_or_default();
                renamed.set(Some(value));
                let place = self.rows.get_index_of(&row).expect("the renamed row");
                self.rows.shift_insert(place, target, renamed);
            }
        }
        Ok(())
    }

    /// Leave out all the rows of this form.
    pub fn clear(&mut self) {
        for field in self.rows.values_mut() {
            if field.value().is_some() {
                field.set(None);
            }
        }
    }

    pub fn dirty(&self) -> bool {
        self.rows.values().any(|field| field.edits.typed != 0)
    }

    pub fn save(&mut self, overwrite: bool) -> Option<Arc<SentValues>> {
        if self.saving.is_some() {
            return None;
        }
        let mut changes = Vec::new();
        for (row, field) in &mut self.rows {
            if field.edits.typed == 0 {
                continue;
            }
            field.edits.submit(field.at.clone());
            changes.push(Changing {
                row: row.clone(),
                change: field.typed.clone().map_or(Change::Delete, Change::Put),
                expected: (!overwrite).then(|| field.edits.expected.clone()),
            });
        }
        if changes.is_empty() {
            return None;
        }
        let sent = Arc::new(SentValues {
            layer: self.layer,
            changes,
        });
        self.saving = Some(sent.clone());
        self.refused = None;
        Some(sent)
    }

    /// A delete leaves no written revision, so the next edit expects absence.
    pub fn answer(&mut self, sent: Arc<SentValues>, answer: Result<Vec<Written>, (String, bool)>) {
        if self
            .saving
            .take_if(|held| Arc::ptr_eq(held, &sent))
            .is_none()
        {
            return;
        }
        let mut revisions = BTreeMap::new();
        match answer {
            Ok(written) => revisions.extend(written.into_iter().map(|w| (w.row, w.revision))),
            Err(refused) => self.refused = Some(refused),
        }
        for change in Arc::unwrap_or_clone(sent).changes {
            let field = self.rows.get_mut(&change.row).expect("a submitted row");
            if self.refused.is_some() {
                field.edits.submitted = None;
                field.settle();
            } else {
                let at = revisions
                    .remove(&change.row)
                    .map_or(Expected::Absent, Expected::Revision);
                field.saved(change.change, at);
            }
        }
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
            if field.edits.expected != field.at && field.edits.submitted.is_none() {
                field.revert();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use skyhook_display::config::Revision;
    use skyhook_display::config::effective::Origin;

    use super::super::tests::written;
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
                    let save = draft.save(false).unwrap();
                    assert!(draft.save(false).is_none());
                    if latest != sent {
                        draft.set(row.clone(), latest.map(Value::from));
                    }
                    if push_first {
                        draft.follow(Layer::User, |_| true, &pushed);
                    }
                    draft.answer(save, Ok(written.clone().into_iter().collect()));
                    assert_eq!(
                        draft.table(&section).get("x"),
                        latest.map(Value::from).as_ref()
                    );
                    draft.follow(
                        Layer::User,
                        |_| true,
                        if push_first { &pushed } else { &held },
                    );
                    let next = draft.save(false);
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
        let row = top(&"max_child_depth".parse().unwrap());
        for switch in [false, true] {
            let mut draft = ValuesDraft::default();
            draft.set(row.clone(), Some(json!(1)));
            let first = draft.save(false).unwrap();
            if switch {
                draft.follow(Layer::System, |_| true, &[]);
                draft.follow(Layer::User, |_| true, &[]);
            } else {
                draft.revert();
            }
            draft.set(row.clone(), Some(json!(2)));
            let second = draft.save(false).unwrap();
            draft.answer(first, Err(("late".into(), true)));
            assert_eq!(draft.refused, None);
            assert!(draft.save(false).is_none());
            draft.answer(
                second,
                Ok(vec![Written {
                    row: row.clone(),
                    revision: revision("2"),
                }]),
            );
            assert!(!draft.dirty());
            assert_eq!(draft.value(&row), Some(&json!(2)));
        }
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
        let save = draft.save(false).unwrap();
        assert_eq!(save.changes.len(), 2);
        assert_eq!(
            save.changes[0].expected,
            Some(Expected::Revision(revision("1")))
        );
        draft.answer(save, Err(("stale".into(), true)));
        let overwrite = draft.save(true).unwrap();
        assert!(overwrite.changes.iter().all(|c| c.expected.is_none()));
        draft.answer(overwrite, Err(("refused".into(), false)));
        draft.reload();
        assert_eq!(
            draft.save(false).unwrap().changes,
            [Changing {
                row: row("y"),
                change: Change::Delete,
                expected: Some(Expected::Revision(revision("2")))
            }]
        );
    }
}
