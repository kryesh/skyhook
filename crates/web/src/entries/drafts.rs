//! The drafts a person edits of a kind's entries: each begun from what the subscription
//! reads of its row, saved over the revision it read, and kept, whichever entry is shown,
//! while it holds what was typed, a save of it is under way or the server refused one. A
//! save's answer finds the draft that was submitted, or nothing: never another begun since.

use std::collections::BTreeMap;

use serde_json::Value;
use skyhook_base::decode::{Layer, Record, Segment};
use skyhook_display::config::effective::{EffectiveEntry, Shown};
use skyhook_display::config::row::{Name, Row};

use super::{Change, Changing, Edits, Expected, Key, Kind, Owner, Written, origin, shown};
use crate::settings::{self, Edit, Form, Offered, Path, Unnamed};

/// What the server refused of a save: what it said of each setting, at the setting's path,
/// and what it said of the entry as a whole; and, where it refused it because a row it
/// named changed since it was read, which it was, which the same naming nothing
/// overwrites: a save, or a deletion.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Refused {
    pub notes: Vec<(Path, String)>,
    pub said: Option<String>,
    pub stale: Option<Stale>,
}

/// What a refusal as stale refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stale {
    Save,
    Delete,
}

/// What a refusal says of one setting: the row it is of, where it is of one, and the
/// setting's path from the document's root.
#[derive(Clone, Debug, PartialEq)]
pub struct Diagnostic {
    pub row: Option<Row>,
    pub path: Vec<Segment>,
    pub message: String,
}

/// An entry as it is edited.
#[derive(Clone, Debug, PartialEq)]
pub struct Draft {
    /// Which draft it is: another is begun as an entry is reverted or picked anew.
    pub id: u64,
    /// Whose the entry is, of which a save writes the layer, where the account writes one.
    pub owner: Owner,
    /// The row it was begun from and saves over; none until it is first saved.
    pub saved: Option<Row>,
    pub name: String,
    pub entry: settings::Entry,
    pub refused: Option<Refused>,
    edits: Edits,
}

impl Draft {
    /// The entry `entry` reads, as written.
    fn of(owner: Owner, entry: &EffectiveEntry) -> Option<Self> {
        let Row::Entry { name, .. } = &entry.row else {
            return None;
        };
        let (value, expected) = match &entry.shown {
            Shown::Written(written) => (
                written.value.clone(),
                Expected::Revision(written.revision.clone()),
            ),
            shown => (super::shown(shown)?, Expected::Absent),
        };
        Some(Self::begun(
            owner,
            Some(entry.row.clone()),
            expected,
            name.as_str(),
            value,
        ))
    }

    fn begun(
        owner: Owner,
        saved: Option<Row>,
        expected: Expected,
        name: &str,
        value: Value,
    ) -> Self {
        Self {
            id: 0,
            owner,
            saved,
            name: name.to_owned(),
            entry: settings::Entry::saved(value),
            refused: None,
            edits: Edits {
                expected,
                ..Edits::default()
            },
        }
    }

    /// Whether a save of it is under way.
    pub fn saving(&self) -> bool {
        self.edits.submitted.is_some()
    }

    fn unfinished(&self, held: &[EffectiveEntry]) -> bool {
        self.saving() || (self.edits.typed != 0 && self.dirty(held))
    }

    /// The rows of it, `record` describing it, each that names another entry offered those
    /// `offered` names.
    pub fn form(&self, record: &Record, offered: &Offered) -> Form {
        self.entry.form(record, &self.name, offered)
    }

    /// Whether it writes other than `held`, what is saved of its row, is named otherwise,
    /// or is not saved yet.
    pub fn dirty(&self, held: &[EffectiveEntry]) -> bool {
        // The subscription still shows the row we replaced. Typing that
        // returns to that row is nevertheless new, over the acknowledged one.
        if !self.edits.past.is_empty() {
            return self.edits.typed != 0;
        }
        let Some(row) = &self.saved else {
            return true;
        };
        if row_name(row) != Some(self.name.as_str()) {
            return true;
        }
        match reading(held, row, &self.owner).0.map(|entry| &entry.shown) {
            Some(Shown::Written(written)) => !settings::alike(&written.value, self.entry.value()),
            Some(other) => {
                !shown(other).is_some_and(|value| settings::alike(&value, self.entry.value()))
            }
            None => true,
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

/// The identity of the draft submitted and the row it saves to; none of a delete.
#[derive(Clone, Debug, PartialEq)]
pub struct Saving {
    key: Key,
    draft: u64,
    to: Option<Row>,
}

impl Saving {
    /// Only the card of the submitted draft may show a deletion's answer.
    pub fn deletion_shown(&self, drafts: &Drafts) -> bool {
        self.to.is_none()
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
    pub fn unfinished(&self, held: &[EffectiveEntry]) -> bool {
        self.drafts.values().any(|draft| draft.unfinished(held))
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
            let (entry, _) = reading(held, row, owner);
            let Some(draft) = entry.and_then(|entry| Draft::of(owner.clone(), entry)) else {
                return;
            };
            self.begin(key.clone(), draft);
        }
        self.show(key, held);
    }

    fn begin(&mut self, key: Key, draft: Draft) {
        self.begun += 1;
        let draft = Draft {
            id: self.begun,
            ..draft
        };
        self.drafts.insert(key, draft);
    }

    /// Begin a new entry of `kind` in `layer`, which `record` describes.
    pub fn add(&mut self, kind: &Kind, layer: Layer, record: &Record, held: &[EffectiveEntry]) {
        let key = Key::New(self.begun + 1, layer);
        let draft = Draft {
            entry: kind.fresh(record),
            ..Draft::begun(
                Owner::in_layer(layer),
                None,
                Expected::Absent,
                "",
                Value::Null,
            )
        };
        self.begin(key.clone(), draft);
        self.show(key, held);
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
        draft.edits.submitted = None;
        draft.refused = None;
        draft.owner = Owner::in_layer(layer);
        let key = Key::New(self.begun + 1, layer);
        self.begin(key.clone(), draft);
        self.open = Some(key);
    }

    fn show(&mut self, key: Key, held: &[EffectiveEntry]) {
        self.open = Some(key);
        self.drafts
            .retain(|key, draft| Some(key) == self.open.as_ref() || kept(draft, held));
    }

    /// Show none.
    pub fn close(&mut self, held: &[EffectiveEntry]) {
        self.open = None;
        self.drafts.retain(|_, draft| kept(draft, held));
    }

    /// Make `edit` at `path` of the draft shown, `record` describing it; a name held by
    /// another entry of `kind` its layer writes, or none, is not given: a built-in entry's
    /// is, which one of the system's takes the place of.
    pub fn edit(
        &mut self,
        kind: &Kind,
        record: &Record,
        path: &Path,
        edit: Edit,
        held: &[EffectiveEntry],
    ) -> Result<(), Unnamed> {
        let Some(draft) = self.open.as_ref().and_then(|key| self.drafts.get_mut(key)) else {
            return Ok(());
        };
        match (path.is_empty(), edit) {
            (true, Edit::Rename(name)) => {
                let layer = draft.owner.layer().map(origin);
                let taken = held
                    .iter()
                    .filter(|entry| Some(&entry.layer) == layer.as_ref() && kind.holds(entry))
                    .filter(|entry| Some(&entry.row) != draft.saved.as_ref())
                    .filter_map(|entry| row_name(&entry.row));
                settings::name(&name, taken)?;
                draft.name = name;
            }
            (_, edit) => draft.entry.apply(record, path, edit)?,
        }
        draft.edits.typed += 1;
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

    /// The changes that save the draft shown, which `record` describes, sent as the save it
    /// is marked as under way: none where it has no name that may be a row's, or a save of
    /// it is under way.
    pub fn save(&mut self, kind: &Kind) -> Option<(Saving, Layer, Vec<Changing>)> {
        self.sent(kind, None)
    }

    /// [The save](Self::save) of the draft shown naming nothing of its rows, which writes it
    /// over whatever they hold as `held` reads them now: a rename of a row gone since moves
    /// nothing, and one onto a row made since replaces that row. Of a deletion refused as
    /// stale, [the deletion](Self::delete) naming nothing of its row.
    pub fn overwrite(
        &mut self,
        kind: &Kind,
        held: &[EffectiveEntry],
    ) -> Option<(Saving, Layer, Vec<Changing>)> {
        let refused = self.open().and_then(|(_, draft)| draft.refused.as_ref());
        match refused.and_then(|refused| refused.stale) {
            Some(Stale::Delete) => self.deletion(held, true),
            _ => self.sent(kind, Some(held)),
        }
    }

    fn sent(
        &mut self,
        kind: &Kind,
        over: Option<&[EffectiveEntry]>,
    ) -> Option<(Saving, Layer, Vec<Changing>)> {
        let key = self.open.clone()?;
        let draft = self.drafts.get_mut(&key)?;
        if draft.saving() {
            return None;
        }
        let name: Name = draft.name.parse().ok()?;
        let layer = draft.owner.layer()?;
        let to = match &draft.saved {
            Some(saved) => saved.renamed(name.clone()),
            None => kind.row(name.clone()),
        };
        let read = |row: &Row| over.map(|held| reading(held, row, &draft.owner).1);
        let named = |expected: &Expected| over.is_none().then(|| expected.clone());
        // Every change of a save names what it expects of its row as the save is read,
        // before any of its changes: a rename's new row is none until the rename.
        let mut changes = Vec::new();
        let mut expected = read(&to).unwrap_or_else(|| draft.edits.expected.clone());
        let renamed = draft.saved.as_ref().filter(|saved| **saved != to);
        if let Some(saved) = renamed.filter(|saved| read(saved) != Some(Expected::Absent)) {
            if read(&to).is_some_and(|read| read != Expected::Absent) {
                changes.push(Changing {
                    row: to.clone(),
                    change: Change::Delete,
                    expected: None,
                });
            }
            changes.push(Changing {
                row: saved.clone(),
                change: Change::Rename(name),
                expected: named(&draft.edits.expected),
            });
            if over.is_none() {
                expected = Expected::Absent;
            }
        }
        changes.push(Changing {
            row: to.clone(),
            change: Change::Put(draft.entry.value().clone()),
            expected: named(&expected),
        });
        draft.edits.submit(expected);
        draft.refused = None;
        let saving = Saving {
            key,
            draft: draft.id,
            to: Some(to),
        };
        Some((saving, layer, changes))
    }

    /// The change that deletes the entry the draft shown saves over, sent as the save it is
    /// marked as under way; a draft never saved is dropped instead.
    pub fn delete(&mut self, held: &[EffectiveEntry]) -> Option<(Saving, Layer, Vec<Changing>)> {
        self.deletion(held, false)
    }

    /// [The deletion](Self::delete), naming what it expects of its row unless it is `over`
    /// whatever the row holds.
    fn deletion(
        &mut self,
        held: &[EffectiveEntry],
        over: bool,
    ) -> Option<(Saving, Layer, Vec<Changing>)> {
        let key = self.open.clone()?;
        let draft = self.drafts.get_mut(&key)?;
        let Some(saved) = draft.saved.clone() else {
            self.drafts.remove(&key);
            self.close(held);
            return None;
        };
        let layer = draft.owner.layer()?;
        if draft.saving() {
            return None;
        }
        draft.edits.submit(draft.edits.expected.clone());
        draft.refused = None;
        let changes = vec![Changing {
            row: saved,
            change: Change::Delete,
            expected: (!over).then(|| draft.edits.expected.clone()),
        }];
        let saving = Saving {
            key,
            draft: draft.id,
            to: None,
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
        let next = saving.to.map(|to| {
            if draft.saved.as_ref() != Some(&to) {
                draft.edits.past.clear();
            }
            draft.saved = Some(to.clone());
            let revision = written
                .iter()
                .find(|written| written.row == to)
                .map_or(Expected::Absent, |written| {
                    Expected::Revision(written.revision.clone())
                });
            draft.edits.saved(revision);
            let key = Key::Saved(draft.owner.clone(), to);
            self.drafts.insert(key.clone(), draft);
            key
        });
        if self.open.as_ref() == Some(&saving.key) {
            self.open = next;
        }
        self.follow(held);
    }

    /// `saving` was refused, as `diagnostics` say, `said` of it as a whole: a save's refusal
    /// is shown on its draft, at the settings they name of its form, which `record`
    /// describes, as is a deletion's as stale. Any other deletion's is said where the
    /// deletion was asked, not held by the draft, which follows what `held` reads as it did
    /// before: answers its words.
    pub fn refused(
        &mut self,
        saving: &Saving,
        (said, diagnostics, stale): (String, Vec<Diagnostic>, bool),
        record: Option<&Record>,
        held: &[EffectiveEntry],
    ) -> Option<String> {
        let draft = self.submitted(saving)?;
        draft.edits.submitted = None;
        if saving.to.is_none() {
            let whole = Vec::from_iter(diagnostics.into_iter().map(|said| said.message));
            let said = match whole.is_empty() {
                true => said,
                false => whole.join(" "),
            };
            if stale {
                draft.refused = Some(Refused {
                    said: Some(said),
                    stale: Some(Stale::Delete),
                    ..Refused::default()
                });
                return None;
            }
            self.follow(held);
            return Some(said);
        }
        let form = record
            .filter(|_| !diagnostics.is_empty())
            .map(|record| draft.form(record, &Offered::default()));
        let ours = |row: &Option<Row>| match (row, &saving.to, &draft.saved) {
            (Some(row), Some(to), _) if row == to => true,
            (Some(row), _, Some(saved)) => row == saved,
            _ => false,
        };
        let mut refused = Refused {
            stale: stale.then_some(Stale::Save),
            ..Refused::default()
        };
        let mut whole = Vec::new();
        for diagnostic in diagnostics {
            let within = diagnostic.row.as_ref().map_or(0, |row| row.path().len());
            let path: Path = (diagnostic.path.iter().skip(within))
                .map(|segment| match segment {
                    Segment::Key(key) => key.clone(),
                    Segment::Index(index) => index.to_string(),
                })
                .collect();
            let place = (form.as_ref())
                .filter(|_| ours(&diagnostic.row))
                .and_then(|form| form.place(&path));
            match place {
                Some(place) => refused.notes.push((place.clone(), diagnostic.message)),
                None => whole.push(diagnostic.message),
            }
        }
        refused.said = match (whole.is_empty(), refused.notes.is_empty()) {
            (false, _) => Some(whole.join(" ")),
            (true, true) => Some(said),
            (true, false) => None,
        };
        draft.refused = Some(refused);
        None
    }

    /// Hold what `held` reads now: a draft that writes nothing but what it was begun from
    /// follows its row as it changes, its revision alone included, and goes with it; a
    /// draft holding what was typed keeps it, and the revision it was begun from. A draft
    /// that awaits its save's revision takes it once the row reads what it saved, and is as
    /// read again where nothing was typed in it since.
    pub fn follow(&mut self, held: &[EffectiveEntry]) {
        self.drafts.retain(|_, draft| {
            let Some(row) = &draft.saved else {
                return true;
            };
            let (entry, read) = reading(held, row, &draft.owner);
            if !draft.edits.follows(&read)
                || draft.saving()
                || draft.refused.is_some()
                || draft.edits.typed != 0
            {
                return true;
            }
            let Some(entry) = entry else {
                return false;
            };
            if let Some(again) = Draft::of(draft.owner.clone(), entry) {
                *draft = Draft {
                    id: draft.id,
                    ..again
                };
            }
            true
        });
        if self.open().is_none() {
            self.open = None;
        }
    }
}

/// Whether `draft` is kept while another is shown: it holds what was typed, a save of it is
/// under way, or the server refused one.
fn kept(draft: &Draft, held: &[EffectiveEntry]) -> bool {
    draft.refused.is_some() || !draft.edits.past.is_empty() || draft.unfinished(held)
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use skyhook_display::config::Revision;
    use skyhook_display::config::effective::Origin;

    use super::super::{Shows, Tab, items, tests::written};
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
            .edit(
                &Kind::of("mcp"),
                &record(),
                &vec!["url".to_owned()],
                edit,
                held,
            )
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
            ..Kind::of("mcp")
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
        drafts.pick(items[0].key.clone(), &held);
        assert_eq!(url(&drafts), json!("http://m1"));
        let (_, _, changes) = drafts.save(&of_machine).unwrap();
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
        let kind = Kind::of("mcp");
        let key = |name| Key::Saved(Owner::You, row(None, name));
        let beta = |url, at| entry(Origin::User, row(None, "beta"), url, at);
        let before = [alpha_at("1"), beta("http://b", "2")];
        let after = [
            entry(Origin::User, row(None, "alpha"), "http://saved", "3"),
            beta("http://new", "4"),
        ];
        for later in [None, Some("http://a"), Some("http://typed")] {
            for push_first in [false, true] {
                let mut drafts = Drafts::default();
                drafts.pick(key("alpha"), &before);
                typed(&mut drafts, "http://saved", &before);
                let (saving, _, _) = drafts.save(&kind).unwrap();
                assert!(drafts.save(&kind).is_none());
                if let Some(url) = later {
                    typed(&mut drafts, url, &before);
                }
                drafts.pick(key("beta"), &before);
                assert!(drafts.unfinished(&before));
                if later.is_some() {
                    typed(&mut drafts, "http://other", &before);
                }
                let held = if push_first { &after } else { &before };
                drafts.follow(held);
                drafts.saved(saving, &wrote("alpha", "3"), held);
                assert_eq!(drafts.unfinished(held), later.is_some());
                assert_eq!(drafts.opened(), Some(&key("beta")));
                drafts.pick(key("alpha"), held);
                assert_eq!(url(&drafts), later.unwrap_or("http://saved"));
                drafts.follow(&after);
                assert_eq!(url(&drafts), later.unwrap_or("http://saved"));
                assert_eq!(drafts.open().unwrap().1.dirty(&after), later.is_some());
                if later.is_some() {
                    let (saving, _, changes) = drafts.save(&kind).unwrap();
                    assert_eq!(
                        changes[0].expected,
                        Some(Expected::Revision(Revision::new("3".into())))
                    );
                    drafts.revert(&after);
                    drafts.refused(&saving, ("late".into(), vec![], false), None, &after);
                    assert!(drafts.open().unwrap().1.refused.is_none());
                    assert_eq!(url(&drafts), "http://saved");
                }
                drafts.pick(key("beta"), &after);
                assert_eq!(
                    url(&drafts),
                    if later.is_some() {
                        "http://other"
                    } else {
                        "http://new"
                    }
                );
            }
        }
    }

    /// A refusal is shown on the draft that was saved, not on the one shown as it arrives,
    /// and stays with it; a deletion's is answered to where it was asked, and its draft,
    /// holding nothing of it, follows its row as changed meanwhile.
    #[test]
    fn a_refusal_is_its_drafts() {
        let kind = Kind::of("mcp");
        let held = vec![
            entry(Origin::User, row(None, "alpha"), "http://a", "1"),
            entry(Origin::User, row(None, "beta"), "http://b", "2"),
        ];
        let alpha = Key::Saved(Owner::You, row(None, "alpha"));
        let mut drafts = Drafts::default();
        drafts.pick(alpha.clone(), &held);
        typed(&mut drafts, "nowhere", &held);
        let (saving, _, _) = drafts.save(&kind).unwrap();
        drafts.pick(Key::Saved(Owner::You, row(None, "beta")), &held);
        let diagnostic = Diagnostic {
            row: Some(row(None, "alpha")),
            path: ["mcp", "alpha", "url"]
                .map(|key| Segment::Key(key.to_owned()))
                .to_vec(),
            message: "not an address".to_owned(),
        };
        let said = ("refused".to_owned(), vec![diagnostic], false);
        assert_eq!(drafts.refused(&saving, said, Some(&record()), &held), None);
        assert_eq!(drafts.open().unwrap().1.refused, None);
        drafts.pick(alpha, &held);
        let (_, draft) = drafts.open().unwrap();
        assert_eq!(draft.entry.value()["url"], json!("nowhere"));
        let refused = draft.refused.clone().unwrap();
        assert_eq!(
            refused.notes,
            [(vec!["url".to_owned()], "not an address".to_owned())]
        );
        drafts.revert(&held);
        let (deleting, _, _) = drafts.delete(&held).unwrap();
        let mut changed = held.clone();
        changed[0] = entry(Origin::User, row(None, "alpha"), "http://elsewhere", "3");
        drafts.follow(&changed);
        let said = ("in use".to_owned(), Vec::new(), false);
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
        let kind = Kind::of("mcp");
        let mut held = vec![entry(Origin::User, row(None, "alpha"), "http://a", "1")];
        let mut drafts = Drafts::default();
        drafts.pick(Key::Saved(Owner::You, row(None, "alpha")), &held);
        held[0] = entry(Origin::User, row(None, "alpha"), "http://elsewhere", "2");
        drafts.follow(&held);
        assert_eq!(url(&drafts), json!("http://elsewhere"));
        held[0] = entry(Origin::User, row(None, "alpha"), "http://elsewhere", "3");
        drafts.follow(&held);
        typed(&mut drafts, "http://mine", &held);
        held[0] = entry(Origin::User, row(None, "alpha"), "http://again", "4");
        drafts.follow(&held);
        assert_eq!(url(&drafts), json!("http://mine"));
        let (_, _, changes) = drafts.save(&kind).unwrap();
        assert_eq!(
            changes[0].expected,
            Some(Expected::Revision(Revision::new("3".to_owned())))
        );
    }

    /// A rename moves the row it was read at, at the revision the draft was begun from,
    /// then writes the new one, which was none; a new entry expects its row absent.
    #[test]
    fn a_save_names_what_it_read() {
        let kind = Kind::of("mcp");
        let held = vec![entry(Origin::User, row(None, "alpha"), "http://a", "7")];
        let mut drafts = Drafts::default();
        drafts.pick(Key::Saved(Owner::You, row(None, "alpha")), &held);
        drafts
            .edit(
                &kind,
                &record(),
                &Vec::new(),
                Edit::Rename("gamma".to_owned()),
                &held,
            )
            .unwrap();
        let (_, _, changes) = drafts.save(&kind).unwrap();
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
        drafts.add(&kind, Layer::User, &record(), &held);
        assert!(
            drafts.save(&kind).is_none(),
            "an entry with no name is not saved"
        );
        drafts
            .edit(
                &kind,
                &record(),
                &Vec::new(),
                Edit::Rename("delta".to_owned()),
                &held,
            )
            .unwrap();
        let (saving, _, changes) = drafts.save(&kind).unwrap();
        assert_eq!(changes[0].expected, Some(Expected::Absent));
        drafts.reown(Layer::System);
        drafts.saved(saving, &wrote("delta", "8"), &held);
        let (_, layer, changes) = drafts.save(&kind).unwrap();
        assert_eq!(layer, Layer::System);
        assert_eq!(changes[0].expected, Some(Expected::Absent));
    }

    fn alpha_at(revision: &str) -> EffectiveEntry {
        entry(Origin::User, row(None, "alpha"), "http://a", revision)
    }

    fn token(drafts: &mut Drafts, secret: &str, held: &[EffectiveEntry]) {
        let edit = Edit::Put(json!(secret));
        let path = vec!["token".to_owned()];
        drafts
            .edit(&Kind::of("mcp"), &record(), &path, edit, held)
            .unwrap();
    }

    /// Once the subscription catches up the entry shows a kept secret, not
    /// the typing, and then follows subsequent changes to its row.
    #[test]
    fn a_saved_draft_is_as_read_again() {
        let kind = Kind::of("mcp");
        let mut drafts = Drafts::default();
        let held = [alpha_at("1")];
        drafts.pick(Key::Saved(Owner::You, row(None, "alpha")), &held);
        token(&mut drafts, "hunter2", &held);
        let (saving, _, changes) = drafts.save(&kind).unwrap();
        assert_eq!(
            changes[0].change,
            Change::Put(json!({"url": "http://a", "token": "hunter2"}))
        );
        drafts.saved(saving, &wrote("alpha", "2"), &held);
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

    /// A save refused as stale is kept as such, and saved again naming nothing of its rows
    /// writes the draft over its row as it is now: a rename of a row gone since moves
    /// nothing, and one onto a row made since replaces that row first. A deletion's likewise.
    #[test]
    fn an_overwrite_names_nothing_of_its_rows() {
        let kind = Kind::of("mcp");
        let alpha = Key::Saved(Owner::You, row(None, "alpha"));
        let mut drafts = Drafts::default();
        let held = vec![alpha_at("1")];
        drafts.pick(alpha.clone(), &held);
        typed(&mut drafts, "http://mine", &held);
        let (saving, _, _) = drafts.save(&kind).unwrap();
        let changed = vec![entry(
            Origin::User,
            row(None, "alpha"),
            "http://theirs",
            "2",
        )];
        drafts.follow(&changed);
        let stale = (
            "alpha changed since it was read".to_owned(),
            Vec::new(),
            true,
        );
        drafts.refused(&saving, stale, Some(&record()), &changed);
        let (_, draft) = drafts.open().unwrap();
        let refused = draft.refused.as_ref();
        assert_eq!(refused.and_then(|refused| refused.stale), Some(Stale::Save));
        assert_eq!(url(&drafts), json!("http://mine"));
        let (_, _, changes) = drafts.overwrite(&kind, &changed).unwrap();
        let put = |name: &str| Changing {
            row: row(None, name),
            change: Change::Put(json!({"url": "http://mine"})),
            expected: None,
        };
        assert_eq!(changes, [put("alpha")]);
        let renamed = |held: &[EffectiveEntry]| {
            let mut drafts = Drafts::default();
            drafts.pick(alpha.clone(), &[alpha_at("1")]);
            typed(&mut drafts, "http://mine", held);
            let rename = Edit::Rename("gamma".to_owned());
            (drafts.edit(&kind, &record(), &Vec::new(), rename, &[alpha_at("1")])).unwrap();
            drafts.overwrite(&kind, held).unwrap().2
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
        let (deleting, _, _) = drafts.delete(&held).unwrap();
        let stale = ("alpha changed".to_owned(), Vec::new(), true);
        assert_eq!(drafts.refused(&deleting, stale, None, &changed), None);
        let refused = drafts.open().unwrap().1.refused.clone();
        assert_eq!(
            refused.and_then(|refused| refused.stale),
            Some(Stale::Delete)
        );
        let (deleting, _, changes) = drafts.overwrite(&kind, &changed).unwrap();
        assert!(deleting.deletion_shown(&drafts));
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
        let kind = Kind::of("mcp");
        let written = entry(Origin::System, row(None, "general"), "http://g", "1");
        let built_in = EffectiveEntry {
            layer: Origin::BuiltIn,
            shown: Shown::BuiltIn(json!({})),
            ..written.clone()
        };
        let named = |held: &[EffectiveEntry]| {
            let mut drafts = Drafts::default();
            drafts.add(&kind, Layer::System, &record(), held);
            let rename = Edit::Rename("general".to_owned());
            drafts.edit(&kind, &record(), &Vec::new(), rename, held)
        };
        assert_eq!(named(&[built_in]), Ok(()));
        assert_eq!(named(&[written]), Err(Unnamed::Taken));
    }

    /// A draft renamed writes other than what is saved, whatever its value.
    #[test]
    fn a_renamed_draft_is_dirty() {
        let held = vec![entry(Origin::User, row(None, "alpha"), "http://a", "1")];
        let mut drafts = Drafts::default();
        drafts.pick(Key::Saved(Owner::You, row(None, "alpha")), &held);
        let rename = Edit::Rename("gamma".to_owned());
        drafts
            .edit(&Kind::of("mcp"), &record(), &Vec::new(), rename, &held)
            .unwrap();
        assert!(drafts.open().unwrap().1.dirty(&held));
    }
}
