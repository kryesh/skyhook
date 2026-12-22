//! Files open in an editor, as they were read and as they are typed, whatever names a file
//! (`K`) and whatever a save of it names as what it saves over (`V`).
//!
//! A file is saved over what it was read at, then over what its save's answer names; one
//! typed in keeps what it was read at, whatever reads of it answer meanwhile, so no change
//! made elsewhere is saved over unasked. A change made elsewhere is marked and read once
//! nothing is typed in the file and no save of it is under way. A file kept, holding typing,
//! a save under way or a refusal, stays while another is shown and while its tab is closed.
//! Which read or save an answer is of is named, renewed as the file is read again, so an
//! answer finds only the file it was asked for, as it was asked. A file longer than one read
//! is read a page at a time, shown as far as it is read, and edited once it is read whole.

use std::borrow::Cow;
use std::sync::Arc;

use skyhook_base::{files::ReadFrom, hex::Sha256};
use skyhook_display::{FileRead, PageEnd};

/// What is read of a file.
#[derive(Clone, Debug, PartialEq)]
pub enum Read<V> {
    Loading,
    /// Its whole text, and the version to save over (none for a new file).
    Text(String, Option<V>),
    /// Its bytes from its start as far as they are read, each page of them text, and
    /// the file's stated length.
    Partial {
        bytes: Vec<u8>,
        length: u64,
    },
    /// It is no text: its length and, for a complete read, its version.
    Bytes(u64, Option<V>),
    /// Why it could not be read, in the server's words.
    Failed(String),
}

/// Why a save was refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refused {
    /// The file changed since it was read, and nothing was written.
    Changed,
    /// Anything else, in the server's words.
    Said(String),
}

impl Refused {
    /// What the refusal says.
    pub fn said(&self) -> String {
        match self {
            Self::Changed => "The file changed since it was read.".to_owned(),
            Self::Said(said) => said.clone(),
        }
    }
}

/// A workspace notification names only the file; a skill also names its revision.
#[derive(Clone, Debug, PartialEq)]
pub enum Change<V> {
    Unknown,
    At(V),
}

/// The actions on a complete text file. A new file can be saved even before typing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Controls {
    pub dirty: bool,
    pub saving: bool,
    pub refused: Option<Refused>,
    pub revert: bool,
}

impl Controls {
    pub fn save(&self) -> bool {
        self.dirty && !self.saving
    }

    pub fn overwrite(&self) -> bool {
        self.save() && self.refused == Some(Refused::Changed)
    }
}

/// A file open.
#[derive(Clone, Debug, PartialEq)]
pub struct Open<K, V> {
    pub key: K,
    id: u64,
    pub read: Read<V>,
    /// What is typed, none while it is as read.
    pub(crate) draft: Option<Arc<String>>,
    refused: Option<Refused>,
    /// A save of it is under way.
    saving: bool,
    /// It changed elsewhere since it was read, and is to be read again.
    stale: Option<Change<V>>,
    /// Its reader holds it open beside others, as a tab.
    held: bool,
    /// A read is in flight, including a refresh over text that can still be edited.
    reading: bool,
    /// Its reader chose to read it whole: each page asks for the next.
    whole: bool,
}

/// Only an explicit overwrite skips the check at the destination.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SaveMode<V> {
    Create,
    Update(V),
    Overwrite,
}

/// A save of an open file: which it is, its text and what it saves over.
#[derive(Clone, Debug, PartialEq)]
pub struct Sent<K, V> {
    open: u64,
    pub key: K,
    pub text: String,
    pub mode: SaveMode<V>,
    /// A successful save supersedes earlier notifications, a refusal does not.
    stale: bool,
}

/// A read of an open file asked for, which no answer for another finds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reading(u64);

impl<K, V: PartialEq> Open<K, V> {
    /// The text shown: as typed, else as far as it is read.
    pub fn text(&self) -> Cow<'_, str> {
        match (&self.draft, &self.read) {
            (Some(draft), _) => Cow::Borrowed(draft),
            (None, Read::Text(text, _)) => Cow::Borrowed(text),
            (None, Read::Partial { bytes, .. }) => String::from_utf8_lossy(bytes),
            (None, _) => Cow::Borrowed(""),
        }
    }

    /// Whether it writes other than what is saved, or is not saved yet.
    pub fn dirty(&self) -> bool {
        match (&self.draft, &self.read) {
            (_, Read::Text(_, None)) => true,
            (Some(draft), Read::Text(read, _)) => draft.as_ref() != read,
            _ => false,
        }
    }

    /// Even a new file saved without typing can conflict with someone else's creation.
    fn has_draft_or_conflict(&self) -> bool {
        self.draft.is_some() || self.refused == Some(Refused::Changed)
    }

    pub fn controls(&self) -> Controls {
        Controls {
            dirty: self.dirty(),
            saving: self.saving,
            refused: self.refused.clone(),
            revert: !self.saving && self.has_draft_or_conflict(),
        }
    }

    /// What is typed is no draft once it is the text as read again, unless a save is under
    /// way: what was typed then is weighed against the text the save's answer settles.
    fn settle_draft(&mut self) {
        if self.saving {
            return;
        }
        if let (Some(draft), Read::Text(read, _)) = (&self.draft, &self.read)
            && draft.as_ref() == read
        {
            self.draft = None;
        }
        if self.refused == Some(Refused::Changed) && !self.dirty() {
            self.refused = None;
        }
    }

    /// Whether it stays while another file is shown and while its tab is closed: it holds
    /// what was typed, a save of it is under way, or the server refused one.
    fn kept(&self) -> bool {
        (self.dirty() && self.draft.is_some()) || self.saving || self.refused.is_some()
    }

    /// Whether a read's answer lands now, no page of it being read any longer: under typing
    /// it does not, and the file is to be read again, so what the answer told is not lost.
    fn lands(&mut self) -> bool {
        self.reading = false;
        if self.has_draft_or_conflict() {
            self.stale = Some(Change::Unknown);
            return false;
        }
        self.refused = None;
        true
    }

    /// A read of it as it now is, where it changed elsewhere and nothing typed in it or a
    /// save under way would be read over: no earlier answer finds it.
    fn again(&mut self, begun: &mut u64) -> Option<Reading> {
        let change = self.stale.as_ref()?;
        if self.saving {
            return None;
        }
        // A subscription can announce our own write before its answer arrives.
        if let (Change::At(now), Read::Text(_, Some(read))) = (change, &self.read)
            && now == read
        {
            self.stale = None;
            return None;
        }
        if self.has_draft_or_conflict() {
            return None;
        }
        self.stale = None;
        self.reading = true;
        *begun += 1;
        self.id = *begun;
        Some(Reading(self.id))
    }
}

/// The files open: the one shown, those held open as tabs, and each other kept.
#[derive(Clone, Debug, PartialEq)]
pub struct Opens<K, V> {
    files: Vec<Open<K, V>>,
    shown: Option<K>,
    /// Each read or save supersedes earlier answers for that file.
    begun: u64,
}

impl<K, V> Default for Opens<K, V> {
    fn default() -> Self {
        Self {
            files: Vec::new(),
            shown: None,
            begun: 0,
        }
    }
}

impl<K: Clone + PartialEq, V: Clone + PartialEq> Opens<K, V> {
    pub fn files(&self) -> &[Open<K, V>] {
        &self.files
    }

    pub fn shown(&self) -> Option<&Open<K, V>> {
        let shown = self.shown.as_ref()?;
        self.files.iter().find(|open| open.key == *shown)
    }

    fn shown_mut(&mut self) -> Option<&mut Open<K, V>> {
        let shown = self.shown.clone()?;
        self.files.iter_mut().find(|open| open.key == shown)
    }

    /// The file `key` names, where it is open, whichever is shown.
    pub fn get(&self, key: &K) -> Option<&Open<K, V>> {
        self.files.iter().find(|open| open.key == *key)
    }

    /// `text` typed in the file `key` names. As read again, it holds nothing typed, so a
    /// change made elsewhere meanwhile is read now: answers that read, where one is.
    pub fn typed(&mut self, key: &K, text: impl Into<Arc<String>>) -> Option<Reading> {
        let open = self.files.iter_mut().find(|open| open.key == *key)?;
        open.draft = Some(text.into());
        open.settle_draft();
        open.again(&mut self.begun)
    }

    /// The files held open as tabs, in the order opened.
    pub fn tabs(&self) -> Vec<K> {
        (self.files.iter())
            .filter(|open| open.held)
            .map(|open| open.key.clone())
            .collect()
    }

    /// Whether the file `key` names holds what was typed and is not saved.
    pub fn unsaved(&self, key: &K) -> bool {
        (self.files.iter()).any(|open| open.key == *key && open.dirty() && open.draft.is_some())
    }

    pub fn unfinished(&self) -> bool {
        self.files.iter().any(|open| open.dirty() || open.saving)
    }

    /// The files kept: each holding what was typed, a save under way or a refusal, whatever
    /// became of its file or its tab.
    pub fn kept(&self) -> Vec<K> {
        (self.files.iter())
            .filter(|open| open.kept())
            .map(|open| open.key.clone())
            .collect()
    }

    /// Show the file `key` names: as it is held where it is, else being read, or, where
    /// `fresh` holds its text, not saved yet. The file shown before stays only where it is
    /// kept or held as a tab. Answers the read to ask for, where one is.
    pub fn open(&mut self, key: K, fresh: Option<String>) -> Option<Reading> {
        let before = self.shown.replace(key.clone());
        self.files.retain(|open| {
            open.key == key || Some(&open.key) != before.as_ref() || open.kept() || open.held
        });
        if self.files.iter().any(|open| open.key == key) {
            return None;
        }
        self.begun += 1;
        let open = Open {
            key,
            id: self.begun,
            reading: fresh.is_none(),
            read: fresh.map_or(Read::Loading, |text| Read::Text(text, None)),
            draft: None,
            refused: None,
            saving: false,
            stale: None,
            held: false,
            whole: false,
        };
        let reading = open.reading.then_some(Reading(open.id));
        self.files.push(open);
        reading
    }

    /// Show the file `key` names and hold it open as a tab. Answers the read to ask for,
    /// where one is.
    pub fn tab(&mut self, key: K) -> Option<Reading> {
        let reading = self.open(key, None);
        if let Some(open) = self.shown_mut() {
            open.held = true;
        }
        reading
    }

    /// Close the tab of the file `key` names: the file stays where it is kept, and the last
    /// tab left is shown where it was.
    pub fn close(&mut self, key: &K) {
        if let Some(open) = self.files.iter_mut().find(|open| open.key == *key) {
            open.held = false;
        }
        self.files.retain(|open| open.key != *key || open.kept());
        if self.shown.as_ref() == Some(key) {
            self.show_last_tab();
        }
    }

    fn show_last_tab(&mut self) {
        self.shown = self
            .files
            .iter()
            .rfind(|open| open.held)
            .map(|open| open.key.clone());
    }

    /// Leave the editor, cancelling its reads and saves. Keep only edits and the text
    /// and version they started from, so the next save still checks for conflicts. If
    /// typing returns to that text, read what may have changed while away.
    pub fn retain_drafts(&mut self) {
        self.files.retain_mut(|open| {
            open.saving = false;
            open.reading = false;
            open.stale = Some(Change::Unknown);
            open.dirty()
        });
        if self.shown().is_none() {
            self.show_last_tab();
        }
    }

    /// Each file now named as `rename` renames it, with what is typed in it.
    pub fn rename(&mut self, rename: impl Fn(&K) -> K) {
        for open in &mut self.files {
            open.key = rename(&open.key);
        }
        if let Some(shown) = &mut self.shown {
            *shown = rename(shown);
        }
    }

    /// Let go of every file `gone` holds, as it is deleted.
    pub fn forget(&mut self, gone: impl Fn(&K) -> bool) {
        self.files.retain(|open| !gone(&open.key));
        if self.shown.as_ref().is_some_and(gone) {
            self.show_last_tab();
        }
    }

    /// Discard edits. A new file reverts to its initial text unless another
    /// viewer has created the file to reload.
    pub fn revert(&mut self, key: &K) -> Option<Reading> {
        let open = self.files.iter_mut().find(|open| open.key == *key)?;
        if !open.controls().revert {
            return None;
        }
        open.draft = None;
        open.refused = None;
        if matches!(open.read, Read::Text(_, Some(_))) {
            open.read = Read::Loading;
            open.stale = Some(Change::Unknown);
        }
        open.again(&mut self.begun)
    }

    /// Workspace notifications identify a file, not a particular version.
    pub fn changed_where(&mut self, changed: impl Fn(&K) -> bool) -> Vec<(K, Reading)> {
        self.changes(|key| changed(key).then_some(Change::Unknown))
    }

    /// Mark a batch of changes and ask for the reads that can land now, in tab order.
    pub fn changes(&mut self, changed: impl Fn(&K) -> Option<Change<V>>) -> Vec<(K, Reading)> {
        self.files
            .iter_mut()
            .filter_map(|open| {
                let change = changed(&open.key)?;
                if matches!(change, Change::At(_)) && !matches!(open.read, Read::Text(..)) {
                    return None;
                }
                open.stale = Some(change);
                let reading = open.again(&mut self.begun)?;
                Some((open.key.clone(), reading))
            })
            .collect()
    }

    /// What `reading` read, for the file it was asked for: a file typed in keeps what it was
    /// read at, so its save names that and no change made elsewhere is saved over.
    pub fn read(&mut self, reading: Reading, read: Read<V>) {
        let open = self.files.iter_mut().find(|open| open.id == reading.0);
        if let Some(open) = open
            && open.lands()
        {
            open.read = read;
        }
    }

    /// A save supersedes outstanding reads: even an answer that arrives
    /// after this save settles must not replace the newly saved text.
    pub fn save(&mut self, key: &K, overwrite: bool) -> Option<Sent<K, V>> {
        let open = self.files.iter_mut().find(|open| open.key == *key)?;
        let Read::Text(_, over) = &open.read else {
            return None;
        };
        let controls = open.controls();
        if !controls.save() || (overwrite && !controls.overwrite()) {
            return None;
        }
        self.begun += 1;
        open.id = self.begun;
        let stale = open.stale.take().is_some() || open.reading;
        open.reading = false;
        open.saving = true;
        open.refused = None;
        Some(Sent {
            open: open.id,
            key: open.key.clone(),
            text: open.text().into_owned(),
            mode: if overwrite {
                SaveMode::Overwrite
            } else {
                over.clone().map_or(SaveMode::Create, SaveMode::Update)
            },
            stale,
        })
    }

    /// Settle the save against the latest typing, wherever its file is now.
    /// Either answer may release a deferred read. A conflict is itself notice
    /// of a change, even outside a watched tree.
    pub fn settle(&mut self, sent: Sent<K, V>, answer: Result<V, Refused>) -> Option<(K, Reading)> {
        let open = self.files.iter_mut().find(|open| open.id == sent.open)?;
        open.saving = false;
        match answer {
            Ok(written) => open.read = Read::Text(sent.text, Some(written)),
            Err(refused) => {
                if sent.stale || refused == Refused::Changed {
                    open.stale = Some(Change::Unknown);
                }
                open.refused = Some(refused);
            }
        }
        open.settle_draft();
        let reading = open.again(&mut self.begun)?;
        Some((open.key.clone(), reading))
    }

    /// The page after those held of the file `key` names, marked as being read: none while
    /// one is, or where it is read to its end.
    pub fn more(&mut self, key: &K) -> Option<(Reading, ReadFrom)> {
        let open = self.files.iter_mut().find(|open| open.key == *key)?;
        let Read::Partial { bytes, .. } = &open.read else {
            return None;
        };
        if open.reading {
            return None;
        }
        open.reading = true;
        Some((Reading(open.id), ReadFrom::Byte(bytes.len() as u64)))
    }

    /// Read the file `key` names whole, a page after another, whichever file is shown
    /// meanwhile: answers the page to ask for now.
    pub fn whole(&mut self, key: &K) -> Option<(Reading, ReadFrom)> {
        self.files.iter_mut().find(|open| open.key == *key)?.whole = true;
        self.more(key)
    }
}

impl<K: Clone + PartialEq> Opens<K, [u8; 32]> {
    /// `page` of the read `reading` asked, held where it begins: read to its end, the file
    /// is its whole text, whose digest a save expects. Each page decodes alone, so one that
    /// does not is a file of no text. A file typed in keeps what it was read as. Answers
    /// where the page to ask for next begins, where its reader chose to read it whole.
    pub fn page(&mut self, reading: Reading, page: FileRead) -> Option<ReadFrom> {
        let open = self.files.iter_mut().find(|open| open.id == reading.0)?;
        if !open.lands() {
            return None;
        }
        let end = page.end;
        if let PageEnd::More { length } = end
            && std::str::from_utf8(&page.bytes).is_err()
        {
            open.read = Read::Bytes(length, None);
            return None;
        }
        let mut held = match std::mem::replace(&mut open.read, Read::Loading) {
            Read::Partial { bytes, .. } => bytes,
            _ => Vec::new(),
        };
        page.onto(&mut held);
        open.read = match end {
            PageEnd::More { length } => Read::Partial {
                bytes: held,
                length,
            },
            PageEnd::File => {
                let digest = Some(*Sha256::of(&held).as_bytes());
                match String::from_utf8(held) {
                    Ok(text) => Read::Text(text, digest),
                    Err(cut) => Read::Bytes(cut.as_bytes().len() as u64, digest),
                }
            }
        };
        let key = open.key.clone();
        let whole = open.whole;
        let (_, next) = whole.then(|| self.more(&key)).flatten()?;
        Some(next)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type Revision = &'static str;

    fn text(text: &str, at: &'static str) -> Read<Revision> {
        Read::Text(text.to_owned(), Some(at))
    }

    /// A page of `bytes` at `offset`, more following until `end`, or none where `end` is
    /// none.
    fn page(offset: u64, bytes: &[u8], end: Option<u64>) -> FileRead {
        FileRead {
            bytes: serde_bytes::ByteBuf::from(bytes),
            offset,
            end: end.map_or(PageEnd::File, |length| PageEnd::More { length }),
        }
    }

    /// A file saved over what its save's answer names; what was typed during a save stays;
    /// a change made elsewhere is read once nothing is typed in it and no save is under way,
    /// so one made during a save is read as the save is answered; a read answered after
    /// typing began moves nothing under the typing, so the next save names what the typing
    /// was made on; each read asked again is named anew, so no earlier answer lands. Typing
    /// that comes back to the text it weighs against is no typing.
    #[test]
    fn typing_keeps_what_it_was_made_on_and_a_change_elsewhere_is_read_once_it_can_be() {
        let mut opens = Opens::<&str, Revision>::default();
        let first = opens.open("a", None).unwrap();
        opens.read(first, text("one", "1"));
        assert!(opens.save(&"a", false).is_none(), "nothing changed");
        opens.typed(&"a", "two".to_owned());
        assert!(opens.save(&"a", true).is_none(), "no conflict to overwrite");
        let sent = opens.save(&"a", false).unwrap();
        assert_eq!(sent.mode, SaveMode::Update("1"));
        assert!(opens.save(&"a", false).is_none(), "one save at a time");
        opens.typed(&"a", "three".to_owned());
        assert!(
            opens.changed_where(|key| *key == "a").is_empty(),
            "no read while a save is out"
        );
        assert_eq!(opens.settle(sent, Ok("2")), None, "no read under typing");
        assert_eq!(
            (
                opens.shown().unwrap().text().into_owned(),
                opens.shown().unwrap().dirty()
            ),
            ("three".to_owned(), true)
        );
        let sent = opens.save(&"a", false).unwrap();
        assert_eq!(
            sent.mode,
            SaveMode::Update("2"),
            "the next save names its own save's answer"
        );
        assert!(opens.changed_where(|key| *key == "a").is_empty());
        let (key, again) = opens.settle(sent, Ok("4")).unwrap();
        assert_eq!(key, "a");
        assert!(!opens.shown().unwrap().dirty());
        opens.typed(&"a", "over it".to_owned());
        opens.read(again, text("theirs", "5"));
        assert_eq!(
            opens.save(&"a", false).unwrap().mode,
            SaveMode::Update("4"),
            "a read under typing moves nothing"
        );
        let mut opens = Opens::<&str, Revision>::default();
        let first = opens.open("a", None).unwrap();
        opens.read(first, text("one", "1"));
        let renewed = opens.changed_where(|key| *key == "a")[0].1;
        assert_ne!(renewed, first);
        opens.read(first, text("an earlier answer", "0"));
        assert_eq!(
            opens.shown().unwrap().text(),
            "one",
            "an earlier read lands nowhere"
        );
        opens.read(renewed, text("now", "2"));
        assert_eq!(opens.shown().unwrap().text(), "now");
        // Typed back to the text as read, it holds no typing: a change marked meanwhile is
        // read then. Typed back to it during a save, it is typing until the save's answer
        // settles the text it is weighed against.
        opens.typed(&"a", "then".to_owned());
        assert!(opens.changed_where(|key| *key == "a").is_empty());
        let reading = opens.typed(&"a", "now".to_owned());
        assert!(reading.is_some(), "as read, a change elsewhere is read");
        opens.read(reading.unwrap(), text("later", "3"));
        opens.typed(&"a", "mine".to_owned());
        let sent = opens.save(&"a", false).unwrap();
        assert_eq!(opens.typed(&"a", "later".to_owned()), None);
        opens.settle(sent, Ok("4"));
        assert_eq!(
            (
                opens.shown().unwrap().text().into_owned(),
                opens.shown().unwrap().dirty()
            ),
            ("later".to_owned(), true)
        );
        opens.typed(&"a", "mine".to_owned());
        assert!(!opens.shown().unwrap().dirty());
        // A read answered under typing does not land, and the file is still to be read: typed
        // back to the text as read, it is read then.
        let again = opens.changed_where(|key| *key == "a");
        opens.typed(&"a", "mine, typed".to_owned());
        opens.read(again[0].1, text("theirs", "5"));
        let reading = opens.typed(&"a", "mine".to_owned());
        assert!(reading.is_some(), "a dropped read is asked again");
        opens.read(reading.unwrap(), text("theirs", "5"));
        // Typed back to the text as read during a save that is refused, a change marked
        // meanwhile is read as the refusal lands.
        opens.typed(&"a", "ours".to_owned());
        let sent = opens.save(&"a", false).unwrap();
        opens.typed(&"a", "theirs".to_owned());
        assert!(opens.changed_where(|key| *key == "a").is_empty());
        let (key, again) = opens
            .settle(sent, Err(Refused::Said("no".to_owned())))
            .unwrap();
        assert_eq!(key, "a");
        opens.read(again, text("updated", "6"));
        assert_eq!(opens.shown().unwrap().text(), "updated");

        // Saving cancels a refresh in flight. A refusal still owes that refresh on undo.
        let cancelled = opens.changed_where(|_| true)[0].1;
        opens.typed(&"a", "another edit".to_owned());
        let sent = opens.save(&"a", false).unwrap();
        assert_eq!(opens.settle(sent, Err(Refused::Said("no".into()))), None);
        let again = opens.typed(&"a", "updated".to_owned()).unwrap();
        opens.read(again, text("latest", "8"));
        opens.read(cancelled, text("earlier", "7"));
        assert_eq!(opens.shown().unwrap().text(), "latest");
    }

    #[test]
    fn creating_an_empty_file_can_conflict_before_typing() {
        let mut opens = Opens::<&str, Revision>::default();
        opens.open("new", Some(String::new()));
        let sent = opens.save(&"new", false).unwrap();
        assert_eq!(sent.mode, SaveMode::Create);
        assert_eq!(opens.settle(sent, Err(Refused::Changed)), None);
        assert!(opens.shown().unwrap().controls().overwrite());
        let reload = opens.revert(&"new").unwrap();
        opens.read(reload, text("theirs", "1"));
        assert_eq!(opens.shown().unwrap().text(), "theirs");
    }

    /// A read answered after its file was reverted finds no file;
    /// typing in a file is kept as another is shown, and a file as read is not; a tab closed
    /// on typing keeps the typing, which opening it again brings back; a refusal keeps the
    /// typing.
    #[test]
    fn an_answer_finds_its_own_file_and_typing_is_kept() {
        let mut opens = Opens::<&str, Revision>::default();
        let reading = opens.open("one", None).unwrap();
        opens.read(reading, text("read", "1"));
        opens.typed(&"one", "typed".to_owned());
        let sent = opens.save(&"one", false).unwrap();
        assert!(!opens.shown().unwrap().controls().revert);
        assert_eq!(opens.revert(&"one"), None);
        opens.settle(sent, Err(Refused::Changed));
        let again = opens.revert(&"one").unwrap();
        assert_eq!(opens.shown().unwrap().read, Read::Loading);
        opens.read(reading, text("stale", "1"));
        assert_eq!(
            opens.shown().unwrap().read,
            Read::Loading,
            "an earlier read finds no file"
        );
        opens.read(again, text("typed", "2"));
        assert!(!opens.unsaved(&"one"), "as read");
        opens.typed(&"one", "unsaved words".to_owned());
        assert!(opens.open("other", None).is_some());
        assert!(opens.unsaved(&"one"));
        assert_eq!(opens.kept(), ["one"]);
        assert!(opens.open("one", None).is_none());
        assert_eq!(opens.shown().unwrap().text(), "unsaved words");
        opens.typed(&"one", "typed".to_owned());
        opens.open("other", None);
        opens.open("one", None);
        assert!(
            opens.open("other", None).is_some(),
            "a file as read is not kept"
        );
        // Tabs: a file held open stays as another is shown; closed on typing, it is kept.
        let mut opens = Opens::<&str, Revision>::default();
        let a = opens.tab("a").unwrap();
        opens.read(a, text("a", "1"));
        let b = opens.tab("b").unwrap();
        opens.read(b, text("b", "1"));
        assert_eq!(opens.tabs(), ["a", "b"]);
        assert!(opens.tab("a").is_none(), "a tab is shown as it is held");
        opens.typed(&"a", "typed in a".to_owned());
        opens.close(&"a");
        assert_eq!((opens.tabs(), opens.kept()), (vec!["b"], vec!["a"]));
        assert_eq!(opens.shown().unwrap().key, "b");
        // A batch can touch the tab and the closed draft independently. Only the
        // tab may be read now; the draft waits for undo back to what was read.
        for changed in [&[][..], &["a"], &["b"], &["b", "a"]] {
            let mut batch = opens.clone();
            let reads = batch.changed_where(|key| changed.contains(key));
            let read = reads.iter().map(|(key, _)| *key);
            assert!(read.eq(changed.iter().copied().filter(|key| *key == "b")));
            assert_eq!(
                batch.typed(&"a", "a".to_owned()).is_some(),
                changed.contains(&"a")
            );
        }
        assert!(opens.tab("a").is_none());
        assert_eq!(opens.shown().unwrap().text(), "typed in a");
        let sent = opens.save(&"a", false).unwrap();
        opens.settle(sent, Err(Refused::Changed));
        assert_eq!(
            (
                opens.shown().unwrap().text().into_owned(),
                opens.shown().unwrap().refused.clone()
            ),
            ("typed in a".to_owned(), Some(Refused::Changed))
        );
        opens.close(&"b");
        opens.close(&"a");
        assert_eq!(opens.kept(), ["a"], "a refusal keeps the file");
        opens.tab("a");
        let controls = opens.shown().unwrap().controls();
        assert!(controls.overwrite() && controls.revert);
        let sent = opens.save(&"a", true).unwrap();
        assert_eq!(sent.mode, SaveMode::Overwrite);
        assert_eq!(opens.settle(sent, Ok("3")), None);
        assert!(opens.kept().is_empty());
    }

    #[test]
    fn revisiting_the_editor_keeps_edits_over_their_original_versions() {
        let mut opens = Opens::<&str, Revision>::default();
        for key in ["a", "b", "clean"] {
            let reading = opens.tab(key).unwrap();
            opens.read(reading, text("original", key));
            if key != "clean" {
                opens.typed(&key, "edited".to_owned());
                let sent = opens.save(&key, false).unwrap();
                if key == "a" {
                    opens.settle(sent, Err(Refused::Changed));
                }
            }
        }
        assert!(opens.unfinished());
        opens.retain_drafts();
        assert_eq!(opens.tabs(), ["a", "b"]);
        assert_eq!(opens.shown().unwrap().text(), "edited");
        let retry = opens.save(&"b", false).unwrap();
        assert_eq!((retry.key, retry.mode), ("b", SaveMode::Update("b")));
        opens.tab("a");
        assert_eq!(opens.shown().unwrap().refused, Some(Refused::Changed));
        let read = opens.typed(&"a", "original".to_owned()).unwrap();
        opens.read(read, text("changed while away", "new"));
        assert_eq!(opens.shown().unwrap().text(), "changed while away");
        assert!(opens.unfinished());
        opens.settle(retry, Ok("saved"));
        assert!(!opens.unfinished());
    }

    /// What is typed in a file goes with it as it is renamed, and goes only as it is let go.
    #[test]
    fn typing_goes_with_its_file() {
        let mut opens = Opens::<String, Revision>::default();
        let path = "docs/one".to_owned();
        let reading = opens.tab(path.clone()).unwrap();
        opens.read(reading, text("read", "1"));
        let old = opens.changed_where(|_| true)[0].1;
        opens.typed(&path, "typed".to_owned());
        let sent = opens.save(&path, false).unwrap();
        opens.tab("other".to_owned());
        opens.rename(|key| key.replace("docs/", "notes/"));
        assert_eq!(opens.kept(), ["notes/one".to_owned()]);
        assert!(
            opens
                .changed_where(|key| key.starts_with("notes/"))
                .is_empty()
        );
        let (renamed, reading) = opens.settle(sent, Ok("2")).unwrap();
        assert_eq!(renamed, "notes/one");
        opens.read(old, text("old name", "1"));
        assert_eq!(opens.get(&renamed).unwrap().text(), "typed");
        opens.read(reading, text("changed", "3"));
        assert_eq!(opens.get(&renamed).unwrap().text(), "changed");
        opens.typed(&renamed, "draft".to_owned());
        opens.forget(|key| key.starts_with("notes/"));
        assert!(opens.kept().is_empty());
        assert_eq!(opens.shown().unwrap().key, "other");
    }

    /// A file read by pages is shown as far as it is read and saves nothing until it is read
    /// whole; read whole, each page asks for the next of the same file whichever is shown,
    /// and its save expects the digest of every byte read; bytes that are not text are
    /// counted.
    #[test]
    fn a_file_read_by_pages_is_edited_once_read_whole() {
        let mut opens = Opens::<&str, [u8; 32]>::default();
        let first = opens.tab("big").unwrap();
        assert_eq!(opens.page(first, page(0, b"one\n", Some(14))), None);
        assert_eq!(opens.shown().unwrap().text(), "one\n");
        assert_eq!(opens.save(&"big", false), None);
        assert_eq!(opens.more(&"big"), Some((first, ReadFrom::Byte(4))));
        assert_eq!(opens.more(&"big"), None, "one page at a time");
        assert_eq!(opens.page(first, page(4, b"two\n", Some(14))), None);
        assert_eq!(opens.whole(&"big"), Some((first, ReadFrom::Byte(8))));
        let small = opens.tab("small").unwrap();
        let bytes = [0x89, b'P', 0xff];
        assert_eq!(opens.page(small, page(0, &bytes, None)), None);
        assert_eq!(
            opens.shown().unwrap().read,
            Read::Bytes(3, Some(*Sha256::of(bytes).as_bytes()))
        );
        let next = opens.page(first, page(8, b"three\n", Some(14)));
        assert_eq!(
            next,
            Some(ReadFrom::Byte(14)),
            "a whole read goes on while another is shown"
        );
        assert_eq!(opens.page(first, page(14, b"", None)), None);
        opens.tab("big");
        let whole = "one\ntwo\nthree\n";
        let digest = *Sha256::of(whole.as_bytes()).as_bytes();
        assert_eq!(
            opens.shown().unwrap().read,
            Read::Text(whole.to_owned(), Some(digest))
        );
        opens.typed(&"big", format!("{whole}more"));
        assert_eq!(
            opens.save(&"big", false).unwrap().mode,
            SaveMode::Update(digest)
        );
        // A read answered after typing began keeps the digest the typing was made on.
        let mut opens = Opens::<&str, [u8; 32]>::default();
        let first = opens.tab("a").unwrap();
        opens.page(first, page(0, b"one\n", None));
        let again = opens.changed_where(|key| *key == "a")[0].1;
        opens.typed(&"a", "one\ntyped\n".to_owned());
        opens.page(again, page(0, b"the session's\n", None));
        assert_eq!(
            opens.save(&"a", false).unwrap().mode,
            SaveMode::Update(*Sha256::of(b"one\n").as_bytes())
        );
    }
}
