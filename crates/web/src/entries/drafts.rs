//! The drafts a person edits of a kind's entries: each begun from what the subscription
//! reads of its row, saved over the revision it read, and kept, whichever entry is shown,
//! while it holds what was typed, a save of it is under way or the server refused one. A
//! save's answer finds the draft that was submitted, or nothing: never another begun since.

use std::collections::BTreeMap;

use skyhook_base::decode::{Layer, Record};
use skyhook_display::config::effective::{EffectiveEntry, Shown};
use skyhook_display::config::row::Row;

use super::{
    Change, Changing, Edits, Expected, Feedback, Key, Kind, Owner, Refusal, Shows, Written, items,
    origin,
};
use crate::settings::{self, Edit, Form, Offered, Unnamed};

/// The destination submitted for a save, or a deletion of the saved row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    Save(Row),
    Delete,
}

impl Key {
    fn saved(&self) -> Option<&Row> {
        match self {
            Self::Saved(_, row) => Some(row),
            Self::New(..) => None,
        }
    }

    /// Deletion targets the saved row, not a pending rename.
    pub fn saved_name(&self) -> Option<&str> {
        self.saved().and_then(row_name)
    }

    pub fn writable(&self, admin: bool, held: &[EffectiveEntry]) -> bool {
        match self {
            Self::New(_, layer) => Owner::in_layer(*layer).writes(admin),
            Self::Saved(owner, row) => {
                owner.writes(admin)
                    && held.iter().any(|entry| {
                        entry.row == *row
                            && Owner::of(&entry.layer) == *owner
                            && matches!(entry.shown, Shown::Written(_))
                    })
            }
        }
    }

    /// Check the entire destination layer: even targets with different origins
    /// share a namespace. A built-in is not a row in the system layer.
    pub fn destination(
        &self,
        raw: &str,
        kind: &Kind,
        held: &[EffectiveEntry],
    ) -> Result<Row, Unnamed> {
        let name = settings::entry_name(raw, self.saved_name(), |name| {
            let row = kind.row(name.clone());
            let layer = self.owner().layer().map(origin);
            held.iter()
                .any(|entry| Some(&entry.layer) == layer.as_ref() && entry.row == row)
        })?;
        Ok(match self.saved() {
            Some(saved) => saved.renamed(name),
            None => kind.row(name),
        })
    }
}

/// An entry as it is edited.
#[derive(Clone, Debug, PartialEq)]
pub struct Draft {
    /// Which draft it is: another is begun as an entry is reverted or picked anew.
    pub id: u64,
    pub name: String,
    pub entry: settings::Entry,
    refused: Option<Feedback>,
    edits: Edits,
}

impl Draft {
    fn of(id: u64, entry: &EffectiveEntry, expected: Expected) -> Option<Self> {
        Some(Self {
            id,
            name: row_name(&entry.row)?.to_owned(),
            entry: settings::Entry::saved(super::shown(&entry.shown)?),
            refused: None,
            edits: Edits {
                expected,
                ..Edits::default()
            },
        })
    }

    /// Whether a save of it is under way.
    pub fn saving(&self) -> bool {
        self.edits.saving()
    }

    fn unfinished(&self) -> bool {
        self.saving() || self.edits.changed()
    }

    /// A rename can change while the save is in flight or after its refusal.
    /// Only offer to overwrite the destination that save named.
    pub fn refused(&self) -> Option<&Feedback> {
        self.refused
            .as_ref()
            .filter(|refused| match &refused.stale {
                Some(Action::Save(to)) => row_name(to) == Some(self.name.as_str()),
                _ => true,
            })
    }

    /// The rows of it, `record` describing it, each that names another entry offered those
    /// `offered` names.
    pub fn form(&self, record: &Record, offered: &Offered) -> Form {
        self.entry.form(record, &self.name, offered)
    }

    /// Like a value field, a draft returned to the current read follows that
    /// revision. A rename still changes the row even with identical settings.
    fn settle(&mut self, entry: Option<&EffectiveEntry>, read: &Expected) -> bool {
        let unchanged = self.edits.changed()
            && entry.is_some_and(|entry| {
                row_name(&entry.row) == Some(self.name.as_str())
                    && matches!(&entry.shown, Shown::Written(written)
                    if settings::alike(&written.value, self.entry.value()))
            });
        self.edits.settle(read, unchanged)
    }

    fn edited(&mut self, key: &Key, held: &[EffectiveEntry]) {
        // Until the push catches up, returning to the replaced value is still an edit.
        if self.edits.past.is_empty()
            && let Key::Saved(owner, row) = key
        {
            let (entry, read) = reading(held, row, owner);
            self.settle(entry, &read);
        }
    }
}

/// The entry `held` reads of `row` of `owner`'s, and what a change of that row names of it
/// as read.
fn reading<'a>(
    held: &'a [EffectiveEntry],
    row: &Row,
    owner: &Owner,
) -> (Option<&'a EffectiveEntry>, Expected) {
    let entry = (held.iter()).find(|entry| entry.row == *row && Owner::of(&entry.layer) == *owner);
    let read = match entry.map(|entry| &entry.shown) {
        Some(Shown::Written(written)) => Expected::Revision(written.revision.clone()),
        _ => Expected::Absent,
    };
    (entry, read)
}

fn row_name(row: &Row) -> Option<&str> {
    match row {
        Row::Entry { name, .. } => Some(name.as_str()),
        Row::Value { .. } => None,
    }
}

/// The submitted draft and the action its answer belongs to.
#[derive(Clone, Debug, PartialEq)]
pub struct Saving {
    key: Key,
    draft: u64,
    action: Action,
}

impl Saving {
    /// Only the card of the submitted draft may show a deletion's answer.
    pub fn deletion_shown(&self, drafts: &Drafts) -> bool {
        self.action == Action::Delete
            && drafts
                .open()
                .is_some_and(|(_, draft)| draft.id == self.draft)
    }
}

/// The drafts of a screen, and the one shown.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Drafts {
    drafts: BTreeMap<Key, Draft>,
    open: Option<Key>,
    /// Counts the drafts begun, which names each.
    begun: u64,
}

impl Drafts {
    /// Including drafts put aside to work on another row.
    pub fn unfinished(&self) -> bool {
        self.drafts.values().any(Draft::unfinished)
    }

    pub fn dirty(&self) -> bool {
        self.open()
            .is_some_and(|(key, draft)| key.saved().is_none() || draft.edits.changed())
    }

    /// The draft shown, and which it is.
    pub fn open(&self) -> Option<(&Key, &Draft)> {
        let open = self.open.as_ref()?;
        self.drafts.get_key_value(open)
    }

    pub fn opened(&self) -> Option<&Key> {
        self.open.as_ref()
    }

    /// The drafts of new entries, each with its name as typed.
    pub fn news(&self) -> impl Iterator<Item = (&Key, &str)> {
        (self.drafts.iter())
            .filter(|(key, _)| matches!(key, Key::New(..)))
            .map(|(key, draft)| (key, &*draft.name))
    }

    /// The draft that was submitted as `saving`, where it is kept still.
    fn submitted(&mut self, saving: &Saving) -> Option<&mut Draft> {
        self.drafts
            .get_mut(&saving.key)
            .filter(|draft| draft.id == saving.draft)
    }

    /// Show the draft of `key`: the one kept of it, or one begun from `held` as it reads
    /// it now. Every other draft is kept while it holds what the person typed, a save of it
    /// or what the server refused of one.
    pub fn pick(&mut self, key: Key, held: &[EffectiveEntry]) {
        if !self.drafts.contains_key(&key) {
            let Key::Saved(owner, row) = &key else {
                return;
            };
            let (entry, expected) = reading(held, row, owner);
            let Some(draft) = entry.and_then(|entry| Draft::of(self.begun + 1, entry, expected))
            else {
                return;
            };
            self.begun = draft.id;
            self.drafts.insert(key.clone(), draft);
        }
        self.show(Some(key));
    }

    pub fn add(&mut self, kind: &Kind, layer: Layer, record: &Record) {
        self.begun += 1;
        let key = Key::New(self.begun, layer);
        let draft = Draft {
            id: self.begun,
            name: String::new(),
            entry: kind.fresh(record),
            edits: Edits::default(),
            refused: None,
        };
        self.drafts.insert(key.clone(), draft);
        self.show(Some(key));
    }

    /// Make the new entry shown one of `layer`'s, as what was typed in it stands.
    pub fn reown(&mut self, layer: Layer) {
        let Some(key @ Key::New(_, was)) = self.open.clone() else {
            return;
        };
        if was == layer {
            return;
        }
        // Moving the typing to another layer starts a new draft. A pending
        // answer no longer belongs to it, even if the person switches back.
        let mut draft = self.drafts.remove(&key).expect("the open draft");
        draft.edits.cancel();
        draft.refused = None;
        self.begun += 1;
        draft.id = self.begun;
        let key = Key::New(self.begun, layer);
        self.drafts.insert(key.clone(), draft);
        self.open = Some(key);
    }

    fn show(&mut self, open: Option<Key>) {
        self.open = open;
        self.drafts.retain(|key, draft| {
            Some(key) == self.open.as_ref()
                || draft.unfinished()
                || draft.refused().is_some()
                || !draft.edits.past.is_empty()
        });
    }

    /// Keep the name as typed, even while it cannot be used as a row key.
    pub fn edit(
        &mut self,
        record: &Record,
        path: &[String],
        edit: Edit,
        held: &[EffectiveEntry],
    ) -> Result<(), Unnamed> {
        let Some(key) = &self.open else {
            return Ok(());
        };
        let draft = self.drafts.get_mut(key).expect("the open draft");
        match (path.is_empty(), edit) {
            (true, Edit::Rename(name)) => draft.name = name,
            (_, edit) => draft.entry.apply(record, path, edit)?,
        }
        draft.edits.edit();
        draft.edited(key, held);
        Ok(())
    }

    /// Begin the draft shown again from what `held` reads of its row; one of a new entry
    /// is dropped. A save of the draft under way finds nothing when it is answered.
    pub fn revert(&mut self, held: &[EffectiveEntry]) {
        if let Some(key) = self.open.take() {
            self.drafts.remove(&key);
            self.pick(key, held);
        }
    }

    /// Submit the draft only if its name is usable and there is no save in flight.
    pub fn save(
        &mut self,
        kind: &Kind,
        held: &[EffectiveEntry],
    ) -> Option<(Saving, Layer, Vec<Changing>)> {
        let (key, draft) = self.open()?;
        let to = key.destination(&draft.name, kind, held).ok()?;
        self.submit(Action::Save(to), None)
    }

    pub fn delete(&mut self) -> Option<(Saving, Layer, Vec<Changing>)> {
        if let Some(key @ Key::New(..)) = &self.open {
            self.drafts.remove(key);
            self.show(None);
            return None;
        }
        self.submit(Action::Delete, None)
    }

    pub fn overwrite(&mut self, held: &[EffectiveEntry]) -> Option<(Saving, Layer, Vec<Changing>)> {
        let action = self.open()?.1.refused()?.stale.clone()?;
        self.submit(action, Some(held))
    }

    fn submit(
        &mut self,
        action: Action,
        over: Option<&[EffectiveEntry]>,
    ) -> Option<(Saving, Layer, Vec<Changing>)> {
        let key = self.open.clone()?;
        let draft = self.drafts.get_mut(&key)?;
        if draft.saving() {
            return None;
        }
        let owner = key.owner();
        let layer = owner.layer()?;
        let read = |row: &Row| over.map(|held| reading(held, row, &owner).1);
        let mut changes = Vec::new();
        let (row, change) = match &action {
            Action::Delete => (key.saved()?, Change::Delete),
            Action::Save(to) => (to, Change::Put(draft.entry.value().clone())),
        };
        let rename = match (key.saved(), row) {
            (Some(from), Row::Entry { name, .. }) if from != row => Some((from, name)),
            _ => None,
        };
        let before = match read(row) {
            Some(at) => at,
            None if rename.is_some() => Expected::Absent,
            None => draft.edits.expected.clone(),
        };
        let occupied = before != Expected::Absent;
        let mut expected = draft.edits.submit(before, over.is_some());
        // Conditions apply before the whole batch. Overwriting moves only
        // a surviving source, first clearing an occupied destination.
        if let Some((from, name)) = rename
            && read(from) != Some(Expected::Absent)
        {
            if occupied {
                changes.push(Changing {
                    row: row.clone(),
                    change: Change::Delete,
                    expected: None,
                });
            }
            changes.push(Changing {
                row: from.clone(),
                change: Change::Rename(name.clone()),
                expected,
            });
            expected = over.is_none().then_some(Expected::Absent);
        }
        changes.push(Changing {
            row: row.clone(),
            change,
            expected,
        });
        draft.refused = None;
        let saving = Saving {
            key,
            draft: draft.id,
            action,
        };
        Some((saving, layer, changes))
    }

    /// Advance the submitted draft to the row and revision it wrote. A delete
    /// leaves nothing to keep.
    pub fn saved(&mut self, saving: Saving, written: &[Written], held: &[EffectiveEntry]) {
        if self.submitted(&saving).is_none() {
            return;
        }
        let mut draft = self
            .drafts
            .remove(&saving.key)
            .expect("the submitted draft");
        let next = match saving.action {
            Action::Delete => None,
            Action::Save(to) => {
                if saving.key.saved() != Some(&to) {
                    draft.edits.past.clear();
                }
                let revision = written
                    .iter()
                    .find(|written| written.row == to)
                    .map(|w| w.revision.clone());
                draft.edits.saved(revision);
                let key = Key::Saved(saving.key.owner(), to);
                self.drafts.insert(key.clone(), draft);
                Some(key)
            }
        };
        if self.open.as_ref() == Some(&saving.key) {
            self.open = next;
        }
        self.follow(held);
    }

    /// Only a non-stale deletion error belongs on the confirmation card.
    pub fn refused(
        &mut self,
        saving: &Saving,
        refusal: Refusal,
        record: Option<&Record>,
        held: &[EffectiveEntry],
    ) -> Option<String> {
        let draft = self.submitted(saving)?;
        draft.edits.cancel();
        draft.edited(&saving.key, held);
        let form = record
            .filter(|_| saving.action != Action::Delete && !refusal.diagnostics.is_empty())
            .map(|record| draft.form(record, &Offered::default()));
        let refused = refusal.feedback(saving.action.clone(), |row, path| {
            let Action::Save(to) = &saving.action else {
                return None;
            };
            if row != to && Some(row) != saving.key.saved() {
                return None;
            }
            form.as_ref()?.place(path.get(row.path().len()..)?).cloned()
        });
        if saving.action == Action::Delete && refused.stale.is_none() {
            self.follow(held);
            return refused.said;
        }
        draft.refused = Some(refused);
        None
    }

    /// Keep typing when a scope change hides the selected entry. Once the
    /// schema is ready, prefer a writable row to a built-in or read-only one.
    pub fn list(
        &mut self,
        kind: &Kind,
        shows: &Shows,
        admin: bool,
        ready: bool,
        held: &[EffectiveEntry],
    ) {
        if let Some(Key::Saved(owner, _)) = self.opened()
            && !shows.holds(owner)
        {
            self.show(None);
        }
        self.follow(held);
        if ready && self.opened().is_none() {
            let rows = items(kind, shows, held);
            let writable = rows.iter().find(|item| {
                item.key.owner().writes(admin) && matches!(item.entry.shown, Shown::Written(_))
            });
            if let Some(first) = writable.or(rows.first()) {
                self.pick(first.key.clone(), held);
            }
        }
    }

    /// Follow clean rows, even across revision-only changes and removals.
    /// Acknowledged saves stand until the subscription passes the replaced revisions.
    pub fn follow(&mut self, held: &[EffectiveEntry]) {
        self.drafts.retain(|key, draft| {
            let Key::Saved(owner, row) = key else {
                return true;
            };
            let (entry, read) = reading(held, row, owner);
            if !draft.edits.follows(&read)
                || draft.refused().is_some()
                || !draft.settle(entry, &read)
            {
                return true;
            }
            let Some(entry) = entry else {
                return false;
            };
            if let Some(again) = Draft::of(draft.id, entry, read) {
                *draft = again;
            }
            true
        });
        if self.open().is_none() {
            self.open = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};
    use skyhook_display::config::Revision;
    use skyhook_display::config::effective::Origin;

    use super::super::{
        Section, Tab,
        tests::{refusal, written},
    };
    use super::*;

    /// A server's address, and a secret of it.
    fn record() -> Record {
        let field = |key: &str, shape: Value| json!({"key": key, "label": key, "group": null, "left_out": "allowed", "null": false, "applies": null, "shape": shape});
        let fields = [
            field("url", json!("text")),
            field("token", json!({"secret": {"any": []}})),
        ];
        serde_json::from_value(json!({"fields": fields, "tag": null})).expect("a record")
    }

    fn row(machine: Option<&str>, name: &str) -> Row {
        Row::Entry {
            machine: machine.map(|machine| machine.parse().unwrap()),
            section: "mcp".parse().unwrap(),
            name: name.parse().unwrap(),
        }
    }

    fn entry(layer: Origin, row: Row, url: &str, revision: &str) -> EffectiveEntry {
        written(layer, row, json!({"url": url}), revision, false)
    }

    /// What a save's answer says it wrote: the entry `name` at `revision`.
    fn wrote(name: &str, revision: &str) -> Vec<super::Written> {
        vec![super::Written {
            row: row(None, name),
            revision: Revision::new(revision.to_owned()),
        }]
    }

    fn typed(drafts: &mut Drafts, url: &str, held: &[EffectiveEntry]) {
        let edit = Edit::Put(json!(url));
        drafts
            .edit(&record(), &["url".to_owned()], edit, held)
            .unwrap();
    }

    fn rename(drafts: &mut Drafts, name: &str, held: &[EffectiveEntry]) {
        drafts
            .edit(&record(), &[], Edit::Rename(name.into()), held)
            .unwrap();
    }

    fn url(drafts: &Drafts) -> Value {
        drafts.open().unwrap().1.entry.value()["url"].clone()
    }

    /// A machine's entry and the top level's of the same name are two entries, each listed
    /// for its own kind and each saved at its own row.
    #[test]
    fn an_entry_is_its_row() {
        let top = entry(Origin::System, row(None, "db"), "http://top", "1");
        let machine = entry(Origin::System, row(Some("m1"), "db"), "http://m1", "2");
        let held = vec![top, machine];
        let of_machine = Kind {
            machine: Some("m1".parse().unwrap()),
            ..Kind::of(Section::Mcp)
        };
        let all = Shows {
            only: None,
            tab: Tab::All,
        };
        let items = items(&of_machine, &all, &held);
        assert_eq!(
            items.iter().map(|item| &item.key).collect::<Vec<_>>(),
            [&Key::Saved(Owner::Shared, row(Some("m1"), "db"))]
        );
        let mut drafts = Drafts::default();
        assert!(items[0].key.writable(true, &held));
        assert!(!items[0].key.writable(false, &held));
        drafts.pick(items[0].key.clone(), &held);
        assert_eq!(url(&drafts), json!("http://m1"));
        let (_, _, changes) = drafts.save(&of_machine, &held).unwrap();
        assert_eq!(
            changes,
            [Changing {
                row: row(Some("m1"), "db"),
                change: Change::Put(json!({"url": "http://m1"})),
                expected: Some(Expected::Revision(Revision::new("2".to_owned()))),
            }]
        );
    }

    /// A save belongs to the draft it was sent from, whether the answer or
    /// subscription arrives first. Later typing can even restore the original URL.
    #[test]
    fn a_save_belongs_to_its_draft() {
        let kind = Kind::of(Section::Mcp);
        let key = |name| Key::Saved(Owner::You, row(None, name));
        let beta = |url, at| entry(Origin::User, row(None, "beta"), url, at);
        let before = [alpha_at("1"), beta("http://b", "2")];
        let after = [
            entry(Origin::User, row(None, "alpha"), "http://saved", "3"),
            beta("http://new", "4"),
        ];
        for held in [&before, &after] {
            let mut drafts = Drafts::default();
            drafts.pick(key("alpha"), &before);
            typed(&mut drafts, "http://saved", &before);
            let (saving, _, _) = drafts.save(&kind, &before).unwrap();
            assert!(drafts.save(&kind, &before).is_none());
            typed(&mut drafts, "http://a", &before);
            drafts.pick(key("beta"), &before);
            assert!(drafts.unfinished());
            typed(&mut drafts, "http://other", &before);
            drafts.follow(held);
            drafts.saved(saving, &wrote("alpha", "3"), held);
            assert_eq!(drafts.opened(), Some(&key("beta")));
            assert_eq!(url(&drafts), "http://other");
            drafts.pick(key("alpha"), held);
            assert_eq!(url(&drafts), "http://a");
            drafts.follow(&after);
            assert!(drafts.dirty());
            let (saving, _, changes) = drafts.save(&kind, &after).unwrap();
            assert_eq!(
                changes[0].expected,
                Some(Expected::Revision(Revision::new("3".into())))
            );
            drafts.revert(&after);
            drafts.refused(&saving, refusal("late", false), None, &after);
            assert!(drafts.open().unwrap().1.refused.is_none());
            assert_eq!(url(&drafts), "http://saved");
        }
    }

    /// A refusal is shown on the draft that was saved, not on the one shown as it arrives,
    /// and stays with it; a deletion's is answered to where it was asked, and its draft,
    /// holding nothing of it, follows its row as changed meanwhile.
    #[test]
    fn a_refusal_is_its_drafts() {
        let kind = Kind::of(Section::Mcp);
        let held = vec![
            entry(Origin::User, row(None, "alpha"), "http://a", "1"),
            entry(Origin::User, row(None, "beta"), "http://b", "2"),
        ];
        let alpha = Key::Saved(Owner::You, row(None, "alpha"));
        let mut drafts = Drafts::default();
        drafts.pick(alpha.clone(), &held);
        typed(&mut drafts, "nowhere", &held);
        let (saving, _, _) = drafts.save(&kind, &held).unwrap();
        drafts.pick(Key::Saved(Owner::You, row(None, "beta")), &held);
        let mut said = refusal("refused", false);
        said.diagnostics = serde_json::from_value(json!([
            {"layer": "user", "section": "mcp", "name": "alpha",
             "path": ["mcp", "alpha", "url"], "message": "not an address"},
            {"layer": "user", "path": [], "message": "invalid configuration"}
        ]))
        .unwrap();
        assert_eq!(drafts.refused(&saving, said, Some(&record()), &held), None);
        assert_eq!(drafts.open().unwrap().1.refused, None);
        drafts.pick(alpha, &held);
        let (_, draft) = drafts.open().unwrap();
        assert_eq!(draft.entry.value()["url"], json!("nowhere"));
        let refused = draft.refused().unwrap();
        assert_eq!(refused.said.as_deref(), Some("invalid configuration"));
        assert_eq!(
            refused.notes,
            [(vec!["url".to_owned()], "not an address".to_owned())]
        );
        drafts.revert(&held);
        let (deleting, _, _) = drafts.delete().unwrap();
        let mut changed = held.clone();
        changed[0] = entry(Origin::User, row(None, "alpha"), "http://elsewhere", "3");
        drafts.follow(&changed);
        let said = refusal("in use", false);
        let answered = drafts.refused(&deleting, said, Some(&record()), &changed);
        assert_eq!(answered.as_deref(), Some("in use"));
        let (_, draft) = drafts.open().unwrap();
        assert_eq!(draft.refused, None);
        assert_eq!(url(&drafts), json!("http://elsewhere"));
    }

    /// A draft nothing was typed in follows its row as it changes elsewhere, a change of its
    /// revision alone included; one typed in keeps what was typed and the revision it was
    /// begun from, which a save then names.
    #[test]
    fn a_draft_follows_its_row_until_typed_in() {
        let kind = Kind::of(Section::Mcp);
        let mut held = vec![entry(Origin::User, row(None, "alpha"), "http://a", "1")];
        let mut drafts = Drafts::default();
        drafts.pick(Key::Saved(Owner::You, row(None, "alpha")), &held);
        typed(&mut drafts, "http://temporary", &held);
        typed(&mut drafts, "http://a", &held);
        held[0] = entry(Origin::User, row(None, "alpha"), "http://elsewhere", "2");
        drafts.follow(&held);
        assert_eq!(url(&drafts), json!("http://elsewhere"));
        held[0] = entry(Origin::User, row(None, "alpha"), "http://elsewhere", "3");
        drafts.follow(&held);
        typed(&mut drafts, "http://mine", &held);
        held[0] = entry(Origin::User, row(None, "alpha"), "http://again", "4");
        drafts.follow(&held);
        assert_eq!(url(&drafts), json!("http://mine"));
        let (_, _, changes) = drafts.save(&kind, &held).unwrap();
        assert_eq!(
            changes[0].expected,
            Some(Expected::Revision(Revision::new("3".to_owned())))
        );
    }

    /// A rename moves the row it was read at, at the revision the draft was begun from,
    /// then writes the new one, which was none; a new entry expects its row absent.
    #[test]
    fn a_save_names_what_it_read() {
        let kind = Kind::of(Section::Mcp);
        let held = vec![entry(Origin::User, row(None, "alpha"), "http://a", "7")];
        let mut drafts = Drafts::default();
        drafts.pick(Key::Saved(Owner::You, row(None, "alpha")), &held);
        rename(&mut drafts, "gamma", &held);
        let (_, _, changes) = drafts.save(&kind, &held).unwrap();
        let seven = Expected::Revision(Revision::new("7".to_owned()));
        assert_eq!(
            changes,
            [
                Changing {
                    row: row(None, "alpha"),
                    change: Change::Rename("gamma".parse().unwrap()),
                    expected: Some(seven)
                },
                Changing {
                    row: row(None, "gamma"),
                    change: Change::Put(json!({"url": "http://a"})),
                    expected: Some(Expected::Absent)
                },
            ]
        );
        drafts.add(&kind, Layer::User, &record());
        assert!(
            drafts.save(&kind, &held).is_none(),
            "an entry with no name is not saved"
        );
        rename(&mut drafts, "delta", &held);
        let (saving, _, changes) = drafts.save(&kind, &held).unwrap();
        assert_eq!(changes[0].expected, Some(Expected::Absent));
        drafts.reown(Layer::System);
        drafts.saved(saving, &wrote("delta", "8"), &held);
        let (_, layer, changes) = drafts.save(&kind, &held).unwrap();
        assert_eq!(layer, Layer::System);
        assert_eq!(changes[0].expected, Some(Expected::Absent));
    }

    fn alpha_at(revision: &str) -> EffectiveEntry {
        entry(Origin::User, row(None, "alpha"), "http://a", revision)
    }

    fn token(drafts: &mut Drafts, secret: &str, held: &[EffectiveEntry]) {
        let edit = Edit::Put(json!(secret));
        let path = vec!["token".to_owned()];
        drafts.edit(&record(), &path, edit, held).unwrap();
    }

    /// Once the subscription catches up the entry shows a kept secret, not
    /// the typing, and then follows subsequent changes to its row.
    #[test]
    fn a_saved_draft_is_as_read_again() {
        let kind = Kind::of(Section::Mcp);
        let mut drafts = Drafts::default();
        let held = [alpha_at("1")];
        drafts.pick(Key::Saved(Owner::You, row(None, "alpha")), &held);
        token(&mut drafts, "hunter2", &held);
        let (saving, _, changes) = drafts.save(&kind, &held).unwrap();
        assert_eq!(
            changes[0].change,
            Change::Put(json!({"url": "http://a", "token": "hunter2"}))
        );
        drafts.saved(saving, &wrote("alpha", "2"), &held);
        assert!(!drafts.unfinished());
        let saved = json!({"url": "http://a", "token": {"set": true}});
        drafts.follow(&[written(
            Origin::User,
            row(None, "alpha"),
            saved.clone(),
            "2",
            false,
        )]);
        assert_eq!(drafts.open().unwrap().1.entry.value(), &saved);
        drafts.follow(&[entry(
            Origin::User,
            row(None, "alpha"),
            "http://elsewhere",
            "3",
        )]);
        assert_eq!(url(&drafts), json!("http://elsewhere"));
    }

    #[test]
    fn an_overwrite_belongs_to_the_submitted_destination() {
        let kind = Kind::of(Section::Mcp);
        let beta = entry(Origin::User, row(None, "beta"), "http://b", "2");
        let held = [alpha_at("1"), beta.clone()];
        let changed = [
            entry(Origin::User, row(None, "alpha"), "http://theirs", "3"),
            beta,
        ];
        for rename_first in [false, true] {
            let mut drafts = Drafts::default();
            drafts.pick(Key::Saved(Owner::You, row(None, "alpha")), &held);
            typed(&mut drafts, "http://mine", &held);
            let (saving, _, _) = drafts.save(&kind, &held).unwrap();
            drafts.follow(&changed);
            if rename_first {
                rename(&mut drafts, "beta", &changed);
            }
            let stale = refusal("alpha changed", true);
            drafts.refused(&saving, stale, Some(&record()), &changed);
            if !rename_first {
                rename(&mut drafts, "beta", &changed);
            }
            let (key, draft) = drafts.open().unwrap();
            assert_eq!(
                key.destination(&draft.name, &kind, &changed),
                Err(Unnamed::Taken)
            );
            assert!(draft.refused().is_none());
            assert!(drafts.overwrite(&changed).is_none());
            rename(&mut drafts, "alpha", &changed);
            let (_, draft) = drafts.open().unwrap();
            assert!(draft.refused().unwrap().stale.is_some());
            let (_, _, changes) = drafts.overwrite(&changed).unwrap();
            assert_eq!(
                changes,
                [Changing {
                    row: row(None, "alpha"),
                    change: Change::Put(json!({"url": "http://mine"})),
                    expected: None,
                }]
            );
        }
    }

    /// A rename of a row gone since moves nothing, and one onto a row made since replaces
    /// that row first. An overwritten deletion also ignores the old revision.
    #[test]
    fn an_overwrite_names_nothing_of_its_rows() {
        let kind = Kind::of(Section::Mcp);
        let alpha = Key::Saved(Owner::You, row(None, "alpha"));
        let held = [alpha_at("1")];
        let put = |name: &str| Changing {
            row: row(None, name),
            change: Change::Put(json!({"url": "http://mine"})),
            expected: None,
        };
        let renamed = |changed: &[EffectiveEntry]| {
            let mut drafts = Drafts::default();
            drafts.pick(alpha.clone(), &held);
            typed(&mut drafts, "http://mine", &held);
            rename(&mut drafts, "gamma", &held);
            let (saving, _, _) = drafts.save(&kind, &held).unwrap();
            let stale = refusal("row changed", true);
            drafts.refused(&saving, stale, None, changed);
            drafts.overwrite(changed).unwrap().2
        };
        assert_eq!(renamed(&[]), [put("gamma")]);
        let gamma = entry(Origin::User, row(None, "gamma"), "http://g", "5");
        assert_eq!(
            renamed(&[alpha_at("1"), gamma]),
            [
                Changing {
                    row: row(None, "gamma"),
                    change: Change::Delete,
                    expected: None,
                },
                Changing {
                    row: row(None, "alpha"),
                    change: Change::Rename("gamma".parse().unwrap()),
                    expected: None,
                },
                put("gamma"),
            ]
        );
        // A deletion refused as stale is kept as such, and deletes the row whatever it holds
        // once overwritten.
        let mut drafts = Drafts::default();
        drafts.pick(alpha, &held);
        rename(&mut drafts, "gamma", &held);
        let (deleting, _, _) = drafts.delete().unwrap();
        let changed = [alpha_at("2")];
        let stale = refusal("alpha changed", true);
        assert_eq!(drafts.refused(&deleting, stale, None, &changed), None);
        let refused = drafts.open().unwrap().1.refused().unwrap();
        assert_eq!(refused.stale, Some(Action::Delete));
        let (deleting, _, changes) = drafts.overwrite(&changed).unwrap();
        assert!(deleting.deletion_shown(&drafts));
        drafts.revert(&changed);
        assert!(!deleting.deletion_shown(&drafts));
        assert_eq!(
            changes,
            [Changing {
                row: row(None, "alpha"),
                change: Change::Delete,
                expected: None,
            }]
        );
    }

    /// A new entry of the system's may take the name of a built-in one, which it then takes
    /// the place of, and not that of one the system's layer writes.
    #[test]
    fn a_built_in_name_is_free_to_the_systems_layer() {
        let kind = Kind::of(Section::Mcp);
        let written = entry(Origin::System, row(None, "general"), "http://g", "1");
        let built_in = EffectiveEntry {
            layer: Origin::BuiltIn,
            shown: Shown::BuiltIn(json!({})),
            ..written.clone()
        };
        let new = Key::New(1, Layer::System);
        assert!(
            !Key::Saved(Owner::Shared, built_in.row.clone())
                .writable(true, std::slice::from_ref(&built_in))
        );
        assert!(new.destination("general", &kind, &[built_in]).is_ok());
        assert_eq!(
            new.destination("general", &kind, &[written]),
            Err(Unnamed::Taken)
        );
    }

    #[test]
    fn names_stay_as_typed_until_corrected_or_reverted() {
        use skyhook_display::config::row::InvalidName;

        let kind = Kind::of(Section::Mcp);
        let held = [
            entry(Origin::System, row(None, "shared"), "http://s", "1"),
            alpha_at("2"),
            entry(Origin::User, row(None, "beta"), "http://b", "3"),
        ];
        let mut drafts = Drafts::default();
        let shows = |tab| Shows { only: None, tab };
        drafts.list(&kind, &shows(Tab::All), false, true, &held);
        let alpha = Key::Saved(Owner::You, row(None, "alpha"));
        assert_eq!(drafts.opened(), Some(&alpha));
        let invalid = Unnamed::Invalid(InvalidName);
        for (raw, error) in [
            ("", Unnamed::Empty),
            (" new", invalid),
            ("new ", invalid),
            ("ab\u{200b}c", invalid),
            ("beta", Unnamed::Taken),
        ] {
            rename(&mut drafts, raw, &held);
            drafts.pick(Key::Saved(Owner::Shared, row(None, "shared")), &held);
            drafts.list(&kind, &shows(Tab::Mine), false, true, &held);
            let (key, draft) = drafts.open().unwrap();
            assert_eq!(draft.name, raw);
            assert!(drafts.dirty());
            assert_eq!(key.destination(&draft.name, &kind, &held), Err(error));
            assert!(drafts.save(&kind, &held).is_none());
        }
        assert_eq!(drafts.opened().unwrap().saved_name(), Some("alpha"));
        let (_, _, changes) = drafts.clone().delete().unwrap();
        assert_eq!(changes[0].row, row(None, "alpha"));
        assert_eq!(changes[0].change, Change::Delete);
        drafts.revert(&held);
        let (_, draft) = drafts.open().unwrap();
        assert_eq!(draft.name, "alpha");
        assert!(!drafts.dirty());
        rename(&mut drafts, "shared", &held);
        assert!(drafts.save(&kind, &held).is_some());
    }
}
