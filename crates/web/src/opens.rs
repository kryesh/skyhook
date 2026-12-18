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

use skyhook_base::{files::ReadFrom, hex::Sha256};
use skyhook_display::{FileRead, PageEnd};

/// What a save of a file names as what it saves over.
pub trait Version: Clone + PartialEq + Default {
    /// Whether the file is saved at all: a new file is not, until its first save.
    fn stored(&self) -> bool;
}

/// A digest of what was read, which a save expects the file still to hold.
impl Version for [u8; 32] {
    fn stored(&self) -> bool {
        true
    }
}

/// What is read of a file.
#[derive(Clone, Debug, PartialEq)]
pub enum Read<V> {
    Loading,
    /// Its whole text, and what a save of it saves over.
    Text(String, V),
    /// Its bytes from its start as far as they are read, each page of them text, and where
    /// the rest begins.
    Partial {
        bytes: Vec<u8>,
        next: ReadFrom,
    },
    /// It is no text: its bytes, as many as they are.
    Bytes(u64),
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

/// A file open.
#[derive(Clone, Debug, PartialEq)]
pub struct Open<K, V> {
    pub key: K,
    id: u64,
    pub read: Read<V>,
    /// What is typed, none while it is as read.
    pub draft: Option<String>,
    pub refused: Option<Refused>,
    /// A save of it is under way.
    saving: bool,
    /// It changed elsewhere since it was read, and is to be read again.
    stale: bool,
    /// Its reader holds it open beside others, as a tab.
    held: bool,
    /// A page after those held is being read.
    paging: bool,
    /// Its reader chose to read it whole: each page asks for the next.
    whole: bool,
}

/// A save of an open file: which it is, its text and what it saves over.
#[derive(Clone, Debug, PartialEq)]
pub struct Sent<K, V> {
    open: u64,
    pub key: K,
    pub text: String,
    pub over: V,
}

/// A read of an open file asked for, which no answer for another finds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reading(u64);

impl<K, V: Version> Open<K, V> {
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
            (_, Read::Text(_, over)) if !over.stored() => true,
            (Some(draft), Read::Text(read, _)) => draft != read,
            _ => false,
        }
    }

    pub fn saving(&self) -> bool {
        self.saving
    }

    /// What is typed is no draft once it is the text as read again, unless a save is under
    /// way: what was typed then is weighed against the text the save's answer settles.
    fn settle(&mut self) {
        if self.saving {
            return;
        }
        if let (Some(draft), Read::Text(read, _)) = (&self.draft, &self.read)
            && draft == read
        {
            self.draft = None;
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
        self.paging = false;
        self.stale |= self.draft.is_some();
        self.draft.is_none()
    }

    /// A read of it as it now is, where it changed elsewhere and nothing typed in it or a
    /// save under way would be read over: no earlier answer finds it.
    fn again(&mut self, begun: &mut u64) -> Option<Reading> {
        if !self.stale || self.draft.is_some() || self.saving {
            return None;
        }
        self.stale = false;
        self.paging = false;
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
    /// Counts the reads asked for, which names each.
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

impl<K: Clone + PartialEq, V: Version> Opens<K, V> {
    pub fn files(&self) -> &[Open<K, V>] {
        &self.files
    }

    pub fn shown(&self) -> Option<&Open<K, V>> {
        let shown = self.shown.as_ref()?;
        self.files.iter().find(|open| open.key == *shown)
    }

    pub fn shown_mut(&mut self) -> Option<&mut Open<K, V>> {
        let shown = self.shown.clone()?;
        self.files.iter_mut().find(|open| open.key == shown)
    }

    /// The file `key` names, where it is open, whichever is shown.
    pub fn get(&self, key: &K) -> Option<&Open<K, V>> {
        self.files.iter().find(|open| open.key == *key)
    }

    /// `text` typed in the file `key` names. As read again, it holds nothing typed, so a
    /// change made elsewhere meanwhile is read now: answers that read, where one is.
    pub fn typed(&mut self, key: &K, text: String) -> Option<Reading> {
        let open = self.files.iter_mut().find(|open| open.key == *key)?;
        open.draft = Some(text);
        open.settle();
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
        self.files.iter().any(|open| open.dirty() || open.saving())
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
            read: fresh.map_or(Read::Loading, |text| Read::Text(text, V::default())),
            draft: None,
            refused: None,
            saving: false,
            stale: false,
            held: false,
            paging: false,
            whole: false,
        };
        let reading = matches!(open.read, Read::Loading).then_some(Reading(open.id));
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
            open.stale = true;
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
            self.shown = None;
        }
    }

    /// The file shown, as it is saved: what was typed and refused goes, and it is read again
    /// as another file, which no earlier answer finds. Answers the read to ask for.
    pub fn revert(&mut self) -> Option<Reading> {
        let key = self.shown.clone()?;
        let held = self.shown().is_some_and(|open| open.held);
        self.files.retain(|open| open.key != key);
        self.shown = None;
        let reading = self.open(key, None);
        if let Some(open) = self.shown_mut() {
            open.held = held;
        }
        reading
    }

    /// The file `key` names changed elsewhere: it is read again once nothing is typed in it
    /// and no save of it is under way. Answers the reads to ask for now.
    pub fn changed(&mut self, key: &K) -> Vec<(K, Reading)> {
        self.changed_where(|held| held == key)
    }

    /// The reads to ask for now: of each file that changed elsewhere, with nothing typed in
    /// it and no save of it under way.
    pub fn again(&mut self) -> Vec<(K, Reading)> {
        self.changed_where(|_| false)
    }

    /// Mark a batch of changes and ask for the reads that can land now, in tab order.
    pub fn changed_where(&mut self, changed: impl Fn(&K) -> bool) -> Vec<(K, Reading)> {
        self.files
            .iter_mut()
            .filter_map(|open| {
                open.stale |= changed(&open.key);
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

    /// The save of the file shown, as it is typed now, marked under way: none while one is,
    /// or where it is not read whole as text. What changed elsewhere before it is sent, its
    /// answer tells.
    pub fn save(&mut self) -> Option<Sent<K, V>> {
        let open = self.shown_mut()?;
        let Read::Text(_, over) = &open.read else {
            return None;
        };
        if open.saving {
            return None;
        }
        let over = over.clone();
        open.saving = true;
        open.stale = false;
        open.refused = None;
        Some(Sent {
            open: open.id,
            key: open.key.clone(),
            text: open.text().into_owned(),
            over,
        })
    }

    /// `sent` was saved, the file now at `written`, for the file it was sent from: what was
    /// typed since it was sent stays, unsaved, where it is other than what was saved. A change
    /// made elsewhere while it was under way is read by [`again`](Self::again).
    pub fn saved(&mut self, sent: Sent<K, V>, written: V) {
        let Some(open) = self.files.iter_mut().find(|open| open.id == sent.open) else {
            return;
        };
        open.saving = false;
        open.read = Read::Text(sent.text, written);
        open.settle();
    }

    /// `sent` was refused so, for the file it was sent from: what was typed stays, where it
    /// is other than what was read.
    pub fn refused(&mut self, sent: &Sent<K, V>, refused: Refused) {
        if let Some(open) = self.files.iter_mut().find(|open| open.id == sent.open) {
            open.saving = false;
            open.refused = Some(refused);
            open.settle();
        }
    }

    /// The page after those held of the file `key` names, marked as being read: none while
    /// one is, or where it is read to its end.
    pub fn more(&mut self, key: &K) -> Option<(Reading, ReadFrom)> {
        let open = self.files.iter_mut().find(|open| open.key == *key)?;
        let Read::Partial { next, .. } = open.read else {
            return None;
        };
        if open.paging {
            return None;
        }
        open.paging = true;
        Some((Reading(open.id), next))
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
        if std::str::from_utf8(&page.bytes).is_err() {
            open.read = Read::Bytes(match page.end {
                PageEnd::More { length } => length,
                PageEnd::File => page.offset + page.bytes.len() as u64,
            });
            return None;
        }
        let mut held = match std::mem::replace(&mut open.read, Read::Loading) {
            Read::Partial { bytes, .. } => bytes,
            _ => Vec::new(),
        };
        open.read = match page.onto(&mut held) {
            Some(next) => Read::Partial { bytes: held, next },
            None => match String::from_utf8(held) {
                Ok(text) => {
                    let digest = *Sha256::of(text.as_bytes()).as_bytes();
                    Read::Text(text, digest)
                }
                Err(cut) => Read::Bytes(cut.into_bytes().len() as u64),
            },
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

    /// A version saved over: none for a file not saved yet.
    type Revision = Option<&'static str>;

    impl Version for Option<&'static str> {
        fn stored(&self) -> bool {
            self.is_some()
        }
    }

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
        opens.typed(&"a", "two".to_owned());
        let sent = opens.save().unwrap();
        assert_eq!(sent.over, Some("1"));
        assert!(opens.save().is_none(), "one save at a time");
        opens.typed(&"a", "three".to_owned());
        assert!(
            opens.changed(&"a").is_empty(),
            "no read while a save is out"
        );
        opens.saved(sent, Some("2"));
        assert!(opens.again().is_empty(), "no read under typing");
        assert_eq!(
            (
                opens.shown().unwrap().text().into_owned(),
                opens.shown().unwrap().dirty()
            ),
            ("three".to_owned(), true)
        );
        let sent = opens.save().unwrap();
        assert_eq!(
            sent.over,
            Some("2"),
            "the next save names its own save's answer"
        );
        assert!(opens.changed(&"a").is_empty());
        opens.saved(sent, Some("4"));
        let again = opens.again();
        assert_eq!(
            again.len(),
            1,
            "a change made during the save is read as it is answered"
        );
        assert!(!opens.shown().unwrap().dirty());
        opens.typed(&"a", "over it".to_owned());
        opens.read(again[0].1, text("theirs", "5"));
        assert_eq!(
            opens.save().unwrap().over,
            Some("4"),
            "a read under typing moves nothing"
        );
        let mut opens = Opens::<&str, Revision>::default();
        let first = opens.open("a", None).unwrap();
        opens.read(first, text("one", "1"));
        let renewed = opens.changed(&"a")[0].1;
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
        assert!(opens.changed(&"a").is_empty());
        let reading = opens.typed(&"a", "now".to_owned());
        assert!(reading.is_some(), "as read, a change elsewhere is read");
        opens.read(reading.unwrap(), text("later", "3"));
        opens.typed(&"a", "mine".to_owned());
        let sent = opens.save().unwrap();
        assert_eq!(opens.typed(&"a", "later".to_owned()), None);
        opens.saved(sent, Some("4"));
        assert_eq!(
            (
                opens.shown().unwrap().text().into_owned(),
                opens.shown().unwrap().dirty()
            ),
            ("later".to_owned(), true)
        );
        opens.typed(&"a", "mine".to_owned());
        assert_eq!(opens.shown().unwrap().draft, None);
        // A read answered under typing does not land, and the file is still to be read: typed
        // back to the text as read, it is read then.
        let again = opens.changed(&"a");
        opens.typed(&"a", "mine, typed".to_owned());
        opens.read(again[0].1, text("theirs", "5"));
        let reading = opens.typed(&"a", "mine".to_owned());
        assert!(reading.is_some(), "a dropped read is asked again");
        opens.read(reading.unwrap(), text("theirs", "5"));
        // Typed back to the text as read during a save that is refused, a change marked
        // meanwhile is read as the refusal lands.
        opens.typed(&"a", "ours".to_owned());
        let sent = opens.save().unwrap();
        opens.typed(&"a", "theirs".to_owned());
        assert!(opens.changed(&"a").is_empty());
        opens.refused(&sent, Refused::Said("no".to_owned()));
        assert_eq!(opens.again().len(), 1);
    }

    /// A save answered after its file was reverted finds no file, nor does an earlier read;
    /// typing in a file is kept as another is shown, and a file as read is not; a tab closed
    /// on typing keeps the typing, which opening it again brings back; a refusal keeps the
    /// typing.
    #[test]
    fn an_answer_finds_its_own_file_and_typing_is_kept() {
        let mut opens = Opens::<&str, Revision>::default();
        let reading = opens.open("one", None).unwrap();
        opens.read(reading, text("read", "1"));
        opens.typed(&"one", "typed".to_owned());
        let sent = opens.save().unwrap();
        let again = opens.revert().unwrap();
        opens.saved(sent, Some("2"));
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
        let sent = opens.save().unwrap();
        opens.refused(&sent, Refused::Changed);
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
    }

    #[test]
    fn revisiting_the_editor_keeps_edits_over_their_original_versions() {
        let mut opens = Opens::<&str, Revision>::default();
        for key in ["a", "b", "clean"] {
            let reading = opens.tab(key).unwrap();
            opens.read(reading, text("original", key));
            if key != "clean" {
                opens.typed(&key, "edited".into());
                let sent = opens.save().unwrap();
                if key == "a" {
                    opens.refused(&sent, Refused::Changed);
                }
            }
        }
        assert!(opens.unfinished());
        opens.retain_drafts();
        assert_eq!(opens.tabs(), ["a", "b"]);
        assert_eq!(opens.shown().unwrap().text(), "edited");
        let retry = opens.save().unwrap();
        assert_eq!((retry.key, retry.over), ("b", Some("b")));
        opens.tab("a");
        assert_eq!(opens.shown().unwrap().refused, Some(Refused::Changed));
        let read = opens.typed(&"a", "original".into()).unwrap();
        opens.read(read, text("changed while away", "new"));
        assert_eq!(opens.shown().unwrap().text(), "changed while away");
        assert!(opens.unfinished());
        opens.saved(retry, Some("saved"));
        assert!(!opens.unfinished());
    }

    /// What is typed in a file goes with it as it is renamed, and goes only as it is let go.
    #[test]
    fn typing_goes_with_its_file() {
        let mut opens = Opens::<String, Revision>::default();
        let reading = opens.open("docs/one".to_owned(), None).unwrap();
        opens.read(reading, text("read", "1"));
        opens.typed(&"docs/one".to_owned(), "typed".to_owned());
        opens.open("other".to_owned(), None);
        opens.rename(|key| key.replace("docs/", "notes/"));
        assert_eq!(opens.kept(), ["notes/one".to_owned()]);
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
        assert_eq!(opens.save(), None);
        assert_eq!(opens.more(&"big"), Some((first, ReadFrom::Byte(4))));
        assert_eq!(opens.more(&"big"), None, "one page at a time");
        assert_eq!(opens.page(first, page(4, b"two\n", Some(14))), None);
        assert_eq!(opens.whole(&"big"), Some((first, ReadFrom::Byte(8))));
        let small = opens.tab("small").unwrap();
        assert_eq!(opens.page(small, page(0, &[0x89, b'P', 0xff], None)), None);
        assert_eq!(opens.shown().unwrap().read, Read::Bytes(3));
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
            Read::Text(whole.to_owned(), digest)
        );
        assert_eq!(opens.save().unwrap().over, digest);
        // A read answered after typing began keeps the digest the typing was made on.
        let mut opens = Opens::<&str, [u8; 32]>::default();
        let first = opens.tab("a").unwrap();
        opens.page(first, page(0, b"one\n", None));
        let again = opens.changed(&"a")[0].1;
        opens.typed(&"a", "one\ntyped\n".to_owned());
        opens.page(again, page(0, b"the session's\n", None));
        assert_eq!(opens.save().unwrap().over, *Sha256::of(b"one\n").as_bytes());
    }
}
