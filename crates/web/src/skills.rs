//! A layer's skills as the settings show them: a tree of each skill directory and the
//! files and folders under it, each directory marked usable or with the reason discovery
//! skipped it, in a few words, and what resolves that reason where it shows.

use std::collections::BTreeSet;

use std::path::Component;

use crate::entries::Owner;

use skyhook_display::config::Revision;

use crate::opens::{Change, Read, Reading, SaveMode};
use skyhook_display::config::skill::{
    INSTRUCTIONS_FILE, InvalidSkillName, SkillDirectory, SkillName, Skip, names_within,
};

/// A row of the tree: a skill's directory, a folder within one, or a file, of whose skills
/// it is.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Node {
    pub owner: Owner,
    pub skill: String,
    /// Its path within the skill, `/` between its names; empty for the skill's directory.
    pub path: String,
}

impl Node {
    pub fn skill(owner: Owner, skill: &str) -> Self {
        Self {
            owner,
            skill: skill.to_owned(),
            path: String::new(),
        }
    }

    /// The file or folder `path` of the same skill.
    pub fn within(&self, path: &str) -> Self {
        Self {
            path: path.to_owned(),
            ..self.clone()
        }
    }

    /// Its last name: the skill's own for its directory.
    pub fn name(&self) -> &str {
        match self.path.rsplit_once('/') {
            Some((_, last)) => last,
            None if self.path.is_empty() => &self.skill,
            None => &self.path,
        }
    }

    /// Whether it is a skill's `SKILL.md`, which goes only with the skill.
    pub fn instructions(&self) -> bool {
        self.path == INSTRUCTIONS_FILE
    }

    /// Whether `other` is it, or within it.
    pub fn holds(&self, other: &Node) -> bool {
        let within = self.path.is_empty()
            || other
                .path
                .strip_prefix(&self.path)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'));
        self.owner == other.owner && self.skill == other.skill && within
    }

    /// What it is named once `from` is renamed `to`: itself, unless `from` holds it.
    pub fn moved(&self, from: &Node, to: &Node) -> Node {
        match (from.holds(self), from.path.is_empty()) {
            (false, _) => self.clone(),
            (true, true) => Node {
                skill: to.skill.clone(),
                ..self.clone()
            },
            (true, false) => self.within(&format!("{}{}", to.path, &self.path[from.path.len()..])),
        }
    }

    /// Its skill's directory and each folder it is within, which show it while open.
    pub fn holders(&self) -> Vec<Node> {
        let folders = (self.path.match_indices('/')).map(|(at, _)| self.within(&self.path[..at]));
        std::iter::once(self.within("")).chain(folders).collect()
    }

    /// The skill directory named `typed` of `owner`'s, where it is a skill's name.
    pub fn new_skill(owner: Owner, typed: &str) -> Result<Self, Misnamed> {
        let name: SkillName = typed.trim().parse().map_err(Misnamed::Skill)?;
        Ok(Self::skill(owner, name.as_str()))
    }

    /// The file or folder named `typed` in it, a skill's directory or a folder, where
    /// `typed` names a path inside its skill: spelled as the server reads it, each of its
    /// names one of the path's own.
    pub fn new_within(&self, typed: &str) -> Result<Self, Misnamed> {
        let typed = typed.trim();
        let outside = || Misnamed::Path(typed.to_owned());
        if !names_within(typed) {
            return Err(outside());
        }
        let names: Vec<&str> = (std::path::Path::new(typed).components())
            .filter_map(|component| match component {
                Component::Normal(name) => name.to_str(),
                _ => None,
            })
            .collect();
        if names.is_empty() {
            return Err(outside());
        }
        let mut path = self.path.clone();
        for name in names {
            if !path.is_empty() {
                path.push('/');
            }
            path.push_str(name);
        }
        Ok(self.within(&path))
    }

    /// It named `typed` instead: a skill's directory by a skill's name, a file or folder in
    /// the folder it is in.
    pub fn renamed(&self, typed: &str) -> Result<Self, Misnamed> {
        match self.path.rsplit_once('/') {
            _ if self.path.is_empty() => Self::new_skill(self.owner.clone(), typed),
            Some((folder, _)) => self.within(folder).new_within(typed),
            None => self.within("").new_within(typed),
        }
    }
}

/// Why a name typed for a skill, a file or a folder is not one.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Misnamed {
    #[error(transparent)]
    Skill(InvalidSkillName),
    /// As the server says of such a path.
    #[error("{0} is not a path inside its skill")]
    Path(String),
}

/// What a row of the tree is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Is {
    /// A skill's directory: usable, or skipped for this reason.
    Skill(Option<Skip>),
    Folder,
    /// A file, of this many bytes.
    File(u64),
}

/// A row of the tree as it is drawn.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Line {
    pub node: Node,
    pub depth: usize,
    pub is: Is,
    /// It holds rows, shown while it is open.
    pub open: bool,
    /// It is an account's skill that takes the place of the system's of its name.
    pub replaces: bool,
}

/// The rows of `owner`'s skills of `skills`, with the folders `folders` names that hold no
/// file yet and the files `kept` names, which hold what was typed whether or not their file
/// is still there; each directory's own shown where `open` holds it: of a search, those
/// whose path holds `query` and the directories that hold them, all shown. Skills go by
/// name, and within each, folders and files by name.
pub fn lines(
    skills: &[SkillDirectory],
    (folders, kept): (&[Node], &[Node]),
    owner: &Owner,
    open: &BTreeSet<Node>,
    query: &str,
    replacing: &dyn Fn(&SkillDirectory) -> bool,
) -> Vec<Line> {
    let query = query.trim().to_lowercase();
    let mut lines = Vec::new();
    let mut names: Vec<&str> = (skills.iter())
        .filter(|skill| Owner::of_skill(skill) == *owner)
        .map(|skill| skill.name.as_str())
        .chain(
            (kept.iter())
                .filter(|node| node.owner == *owner)
                .map(|node| node.skill.as_str()),
        )
        .collect();
    names.sort_unstable();
    names.dedup();
    for name in names {
        let skill =
            (skills.iter()).find(|skill| Owner::of_skill(skill) == *owner && skill.name == name);
        let node = Node::skill(owner.clone(), name);
        let found = |path: &str| {
            query.is_empty() || format!("{name}/{path}").to_lowercase().contains(&query)
        };
        let mut files: Vec<(String, u64)> = (skill.iter())
            .flat_map(|skill| &skill.files)
            .filter(|file| found(&file.path))
            .map(|file| (file.path.clone(), file.bytes))
            .collect();
        let gone = (kept.iter()).filter(|kept| {
            node.holds(kept)
                && found(&kept.path)
                && !files.iter().any(|(path, _)| *path == kept.path)
        });
        files.extend(gone.map(|kept| (kept.path.clone(), 0)).collect::<Vec<_>>());
        if !query.is_empty() && files.is_empty() && !name.to_lowercase().contains(&query) {
            continue;
        }
        let shown = !query.is_empty() || open.contains(&node);
        lines.push(Line {
            open: shown,
            depth: 0,
            is: Is::Skill(skill.and_then(|skill| skill.state.mark())),
            replaces: skill.is_some_and(replacing),
            node: node.clone(),
        });
        if !shown {
            continue;
        }
        // Each folder once, before what it holds, at the depth of its names.
        let mut paths: Vec<(String, Option<u64>)> = Vec::new();
        for (file, bytes) in &files {
            let names: Vec<&str> = file.split('/').collect();
            for at in 1..names.len() {
                let folder = names[..at].join("/");
                if !paths.iter().any(|(held, _)| *held == folder) {
                    paths.push((folder, None));
                }
            }
            paths.push((file.clone(), Some(*bytes)));
        }
        let empty = (folders.iter())
            .filter(|folder| node.holds(folder) && !folder.path.is_empty() && found(&folder.path));
        for folder in empty {
            for held in folder.holders().into_iter().skip(1).chain([folder.clone()]) {
                if !paths.iter().any(|(path, _)| *path == held.path) {
                    paths.push((held.path, None));
                }
            }
        }
        paths.sort_by(|(one, one_file), (other, other_file)| {
            let first = |path: &str, file: &Option<u64>| {
                (path != INSTRUCTIONS_FILE || file.is_none(), path.to_owned())
            };
            first(one, one_file).cmp(&first(other, other_file))
        });
        for (path, bytes) in paths {
            // What a closed folder holds is not shown.
            let hidden = (path.match_indices('/'))
                .any(|(at, _)| query.is_empty() && !open.contains(&node.within(&path[..at])));
            if hidden {
                continue;
            }
            let within = node.within(&path);
            lines.push(Line {
                open: bytes.is_none() && (!query.is_empty() || open.contains(&within)),
                depth: path.matches('/').count() + 1,
                is: bytes.map_or(Is::Folder, Is::File),
                replaces: false,
                node: within,
            });
        }
    }
    lines
}

/// The skill directory `node` names in `skills`.
pub fn directory<'a>(skills: &'a [SkillDirectory], node: &Node) -> Option<&'a SkillDirectory> {
    (skills.iter()).find(|skill| Owner::of_skill(skill) == node.owner && skill.name == node.skill)
}

/// Whether `skills` hold what `node` names: its skill's directory, a file, or a folder,
/// which is held while it holds a file.
pub fn held(skills: &[SkillDirectory], node: &Node) -> bool {
    directory(skills, node).is_some_and(|skill| {
        let at = |path: &str| node.holds(&node.within(path));
        node.path.is_empty() || skill.files.iter().any(|file| at(&file.path))
    })
}

/// What asking to delete `node` says: a skill's directory or a folder with how many files
/// go with it.
pub fn deleting(skills: &[SkillDirectory], node: &Node) -> String {
    let name = node.name();
    let within = |path: &str| path != node.path && node.holds(&node.within(path));
    let files = directory(skills, node).map_or(0, |skill| {
        (skill.files.iter())
            .filter(|file| within(&file.path))
            .count()
    });
    match files {
        0 => format!("Delete {name}?"),
        1 => format!("Delete {name} and its 1 file?"),
        files => format!("Delete {name} and its {files} files?"),
    }
}

/// The revision of the file `node` names, as `skills` hold it.
pub fn revision(skills: &[SkillDirectory], node: &Node) -> Option<Revision> {
    let skill = directory(skills, node)?;
    let file = skill
        .files
        .iter()
        .find(|file| !node.path.is_empty() && file.path == node.path)?;
    Some(file.revision.clone())
}

/// Why discovery skipped a directory, in a few words.
pub fn reason(skip: &Skip) -> &'static str {
    match skip {
        Skip::NotADirectory => "Not a directory",
        Skip::Name => "Name not allowed",
        Skip::NoInstructions => "No SKILL.md",
        Skip::Escapes => "SKILL.md leads outside",
        Skip::InstructionsNotAFile => "SKILL.md not a file",
        Skip::TooLarge => "SKILL.md too large",
        Skip::NotText => "SKILL.md not text",
        Skip::Unterminated | Skip::Frontmatter(_) => "Frontmatter invalid",
        Skip::NoDescription => "No description",
        Skip::Unreadable(_) => "Unreadable",
    }
}

/// What resolves why discovery skipped a directory, beside deleting it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fix {
    CreateInstructions,
    Rename,
    OpenInstructions,
    /// Nothing but deleting it.
    Delete,
}

pub fn fix(skip: &Skip) -> Fix {
    match skip {
        Skip::Name => Fix::Rename,
        Skip::NoInstructions => Fix::CreateInstructions,
        Skip::TooLarge
        | Skip::NotText
        | Skip::Unterminated
        | Skip::Frontmatter(_)
        | Skip::NoDescription => Fix::OpenInstructions,
        Skip::NotADirectory | Skip::Escapes | Skip::InstructionsNotAFile | Skip::Unreadable(_) => {
            Fix::Delete
        }
    }
}

/// What a new skill's `SKILL.md` holds before anything is typed: the frontmatter its
/// description is written in.
pub const INSTRUCTIONS: &str = "---\ndescription: \n---\n";

pub(crate) fn if_match(revision: &Revision) -> (&'static str, String) {
    ("If-Match", format!("\"{}\"", revision.as_str()))
}

impl SaveMode<Revision> {
    /// The skill file API checks this condition when publishing the upload.
    pub fn header(&self) -> Option<(&'static str, String)> {
        match self {
            Self::Create => Some(("If-None-Match", "*".into())),
            Self::Update(revision) => Some(if_match(revision)),
            Self::Overwrite => None,
        }
    }
}

/// The skills' tabs and any closed files still holding typing, a save or a refusal.
pub type Opens = crate::opens::Opens<Node, Revision>;

impl Opens {
    /// Open a skill file in a tab. Supply the initial text of a new file only on its
    /// first read: picking the tab or reopening a closed draft must not reset it.
    pub fn skill_tab(&mut self, node: Node, fresh: bool) -> Option<Reading> {
        let instructions = node.instructions();
        let reading = self.tab(node)?;
        if !fresh {
            return Some(reading);
        }
        let text = if instructions { INSTRUCTIONS } else { "" };
        self.read(reading, Read::Text(text.to_owned(), None));
        None
    }

    /// Deleting a directory also closes the tabs inside it. Keep the other files and
    /// show the last remaining tab if the one being edited went away.
    pub fn deleted(&mut self, node: &Node) {
        self.forget(|held| node.holds(held));
    }
}

/// Mark each open file whose revision `skills` hold is other than the one it was read at as
/// changed elsewhere. Answers the reads to ask for now.
pub fn follow(opens: &mut Opens, skills: &[SkillDirectory]) -> Vec<(Node, Reading)> {
    opens.changes(|node| revision(skills, node).map(Change::At))
}

#[cfg(test)]
mod tests {
    use skyhook_base::decode::Layer;
    use skyhook_display::config::Revision;
    use skyhook_display::config::skill::{SkillFile, SkillState};

    use super::*;
    use crate::opens::Refused;

    fn file(path: &str) -> SkillFile {
        SkillFile {
            path: path.to_owned(),
            bytes: 10,
            revision: Revision::new("1".to_owned()),
        }
    }

    fn titles(lines: &[Line]) -> Vec<(usize, &str)> {
        lines
            .iter()
            .map(|line| (line.depth, line.node.name()))
            .collect()
    }

    /// A skill's files nest under the folders their paths name, its SKILL.md first, before
    /// a name that sorts before it, and a closed directory shows nothing under it; a search
    /// shows what it finds and what holds it, opened. Each owner's rows are of its skills
    /// alone, another account's by that account's name.
    #[test]
    fn a_skill_is_a_tree_of_its_files() {
        let usable = SkillState::Usable {
            description: "Reviews".to_owned(),
        };
        let review = SkillDirectory::new(
            Layer::System,
            "review".to_owned(),
            usable.clone(),
            vec![
                file("examples/one.md"),
                file("SKILL.md"),
                file("Checklist.md"),
            ],
        );
        let notes = SkillDirectory::new(
            Layer::System,
            "notes".to_owned(),
            SkillState::Skipped(Skip::NoInstructions),
            vec![],
        );
        let theirs = SkillDirectory {
            account: Some("alice".parse().unwrap()),
            ..SkillDirectory::new(Layer::User, "aside".to_owned(), usable.clone(), vec![])
        };
        let skills = [review, notes, theirs];
        let none = |_: &SkillDirectory| false;
        let mut open = BTreeSet::new();
        let closed = lines(&skills, (&[], &[]), &Owner::Shared, &open, "", &none);
        assert_eq!(titles(&closed), [(0, "notes"), (0, "review")]);
        let alice = Owner::Account("alice".parse().unwrap());
        for (owner, shown) in [(Owner::You, &[][..]), (alice, &[(0, "aside")])] {
            let lines = lines(&skills, (&[], &[]), &owner, &open, "", &none);
            assert_eq!(titles(&lines), shown);
        }
        open.insert(Node::skill(Owner::Shared, "review"));
        let opened = lines(&skills, (&[], &[]), &Owner::Shared, &open, "", &none);
        assert_eq!(
            titles(&opened),
            [
                (0, "notes"),
                (0, "review"),
                (1, "SKILL.md"),
                (1, "Checklist.md"),
                (1, "examples")
            ]
        );
        let found = lines(
            &skills,
            (&[], &[]),
            &Owner::Shared,
            &BTreeSet::new(),
            "one",
            &none,
        );
        assert_eq!(
            titles(&found),
            [(0, "review"), (1, "examples"), (2, "one.md")]
        );
        // A folder made here and holding no file yet is a folder, under the folders above it.
        let made = [Node::skill(Owner::Shared, "review").within("docs/parts")];
        let shown = lines(&skills, (&made, &[]), &Owner::Shared, &open, "", &none);
        let parts = |lines: &[Line]| {
            (lines.iter())
                .map(|line| (line.node.name().to_owned(), line.is.clone()))
                .collect::<Vec<_>>()
        };
        assert!(parts(&shown).contains(&("docs".to_owned(), Is::Folder)));
        open.insert(Node::skill(Owner::Shared, "review").within("docs"));
        let shown = lines(&skills, (&made, &[]), &Owner::Shared, &open, "", &none);
        assert!(parts(&shown).contains(&("parts".to_owned(), Is::Folder)));
        // A file kept here keeps its row though its file, or its whole skill, is gone.
        let review = Node::skill(Owner::Shared, "review");
        let kept = [
            review.within("gone.md"),
            Node::skill(Owner::Shared, "lost").within("a.md"),
        ];
        open.insert(Node::skill(Owner::Shared, "lost"));
        let shown = lines(&skills, (&[], &kept), &Owner::Shared, &open, "", &none);
        assert!(parts(&shown).contains(&("gone.md".to_owned(), Is::File(0))));
        assert!(parts(&shown).contains(&("lost".to_owned(), Is::Skill(None))));
        assert!(parts(&shown).contains(&("a.md".to_owned(), Is::File(0))));
    }

    /// A skill holds its directory, its files, and a folder while a file is in it; a
    /// folder's name is not a prefix of another's.
    #[test]
    fn what_a_skill_holds() {
        let usable = SkillState::Usable {
            description: String::new(),
        };
        let skills = [SkillDirectory::new(
            Layer::System,
            "review".to_owned(),
            usable,
            vec![file("docs/a.md")],
        )];
        let skill = Node::skill(Owner::Shared, "review");
        for (path, held) in [
            ("", true),
            ("docs", true),
            ("docs/a.md", true),
            ("doc", false),
            ("docs/b.md", false),
        ] {
            assert_eq!(super::held(&skills, &skill.within(path)), held, "{path}");
        }
        assert!(!super::held(&skills, &Node::skill(Owner::You, "review")));
        assert_eq!(
            revision(&skills, &skill.within("docs/a.md")),
            Some(Revision::new("1".to_owned()))
        );
        assert_eq!(revision(&skills, &skill.within("docs")), None);
    }

    /// Deleting a skill or a folder names how many files go with it; a file, itself.
    #[test]
    fn deleting_names_what_goes() {
        let usable = SkillState::Usable {
            description: String::new(),
        };
        let files = vec![
            file("SKILL.md"),
            file("docs/a.md"),
            file("docs/b.md"),
            file("one/a.md"),
        ];
        let skills = [SkillDirectory::new(
            Layer::System,
            "review".to_owned(),
            usable,
            files,
        )];
        let skill = Node::skill(Owner::Shared, "review");
        assert_eq!(deleting(&skills, &skill), "Delete review and its 4 files?");
        assert_eq!(
            deleting(&skills, &skill.within("one")),
            "Delete one and its 1 file?"
        );
        assert_eq!(
            deleting(&skills, &skill.within("docs")),
            "Delete docs and its 2 files?"
        );
        assert_eq!(
            deleting(&skills, &skill.within("docs/a.md")),
            "Delete a.md?"
        );
    }

    /// What discovery skipped is resolved where it shows: a missing SKILL.md by creating
    /// it, a name by renaming, an unreadable SKILL.md by opening it, and the rest by
    /// deleting.
    #[test]
    fn a_skipped_directory_is_resolved_by_its_reason() {
        assert_eq!(fix(&Skip::NoInstructions), Fix::CreateInstructions);
        assert_eq!(fix(&Skip::Name), Fix::Rename);
        assert_eq!(fix(&Skip::NoDescription), Fix::OpenInstructions);
        assert_eq!(fix(&Skip::NotADirectory), Fix::Delete);
    }

    /// A typed name is a skill's name for a skill, and a path inside its skill for a file
    /// or folder, spelled as the server reads it: no name leads to another skill's file or
    /// another route.
    #[test]
    fn a_typed_name_stays_inside_its_skill() {
        let skill = Node::skill(Owner::Shared, "probe");
        assert_eq!(
            skill.new_within("docs/./a.md").map(|node| node.path),
            Ok("docs/a.md".to_owned())
        );
        for typed in ["../other/SKILL.md", "..", ".", "/etc/passwd", " "] {
            assert!(skill.new_within(typed).is_err(), "{typed}");
        }
        assert!(Node::new_skill(Owner::Shared, "..").is_err());
        assert!(skill.renamed("../x").is_err());
        assert_eq!(
            skill
                .within("docs/a.md")
                .renamed("b.md")
                .map(|node| node.path),
            Ok("docs/b.md".to_owned())
        );
    }

    #[test]
    fn a_new_skill_keeps_its_drafts_across_tabs_and_layers() {
        let skill = Node::skill(Owner::You, "review");
        let instructions = skill.within(INSTRUCTIONS_FILE);
        let script = skill.within("scripts/check.py");
        let shared = Node::skill(Owner::Shared, "review").within(INSTRUCTIONS_FILE);
        let mut opens = Opens::default();
        let reading = opens.skill_tab(shared.clone(), false).unwrap();
        opens.skill_tab(instructions.clone(), true);
        assert_eq!(opens.shown().unwrap().text(), INSTRUCTIONS);
        let controls = opens.shown().unwrap().controls();
        assert!(controls.save() && !controls.revert);
        opens.typed(&instructions, "discard".to_owned());
        assert!(opens.shown().unwrap().controls().revert);
        assert_eq!(opens.revert(&instructions), None);
        assert_eq!(opens.shown().unwrap().text(), INSTRUCTIONS);
        opens.typed(&instructions, "mine".to_owned());
        opens.skill_tab(script.clone(), true);
        opens.typed(&script, "check()".to_owned());
        opens.read(
            reading,
            Read::Text("shared".to_owned(), Some(Revision::new("1".to_owned()))),
        );
        opens.close(&instructions);
        opens.skill_tab(instructions.clone(), true);
        let sent = opens.save(&instructions, false).unwrap();
        assert_eq!(sent.text, "mine");
        assert_eq!(sent.mode.header(), Some(("If-None-Match", "*".into())));
        // Another viewer created these instructions first. Only Overwrite can replace them.
        assert_eq!(opens.settle(sent, Err(Refused::Changed)), None);
        let sent = opens.save(&instructions, true).unwrap();
        assert_eq!(sent.text, "mine");
        assert_eq!(sent.mode.header(), None);
        opens.skill_tab(script, true);
        opens.settle(sent, Ok(Revision::new("2".to_owned())));
        assert_eq!(opens.shown().unwrap().text(), "check()");
        opens.deleted(&skill);
        assert_eq!(opens.tabs(), [shared]);
        assert_eq!(opens.shown().unwrap().text(), "shared");
    }

    /// An open file changed elsewhere, as the skills hold its revision, is read again; one
    /// at the revision it was read at, or saved at, is not.
    #[test]
    fn an_open_file_follows_its_revision() {
        let revision = |at: &str| Revision::new(at.to_owned());
        let node = Node::skill(Owner::Shared, "review").within(INSTRUCTIONS_FILE);
        let skills_at = |at: &str| {
            let usable = SkillState::Usable {
                description: String::new(),
            };
            let file = SkillFile {
                path: INSTRUCTIONS_FILE.to_owned(),
                bytes: 3,
                revision: revision(at),
            };
            [SkillDirectory::new(
                Layer::System,
                "review".to_owned(),
                usable,
                vec![file],
            )]
        };
        let mut opens = Opens::default();
        let reading = opens.skill_tab(node.clone(), false).unwrap();
        opens.read(reading, Read::Text("one".to_owned(), Some(revision("1"))));
        assert!(follow(&mut opens, &skills_at("1")).is_empty());
        opens.typed(&node, "two".to_owned());
        let sent = opens.save(&node, false).unwrap();
        // Either order of our own write and its notification needs no read.
        assert!(follow(&mut opens, &skills_at("2")).is_empty());
        assert_eq!(opens.settle(sent, Ok(revision("2"))), None);
        assert!(follow(&mut opens, &skills_at("2")).is_empty());
        let again = follow(&mut opens, &skills_at("3"));
        assert_eq!(again.len(), 1);
        opens.read(again[0].1, Read::Text("three".into(), Some(revision("3"))));

        // Undo during a save, then a peer revision and a stale refusal. The
        // answer belongs to this file even after switching tabs.
        opens.typed(&node, "ours".to_owned());
        let sent = opens.save(&node, false).unwrap();
        assert_eq!(sent.mode.header(), Some(("If-Match", "\"3\"".into())));
        assert_eq!(opens.typed(&node, "three".to_owned()), None);
        assert!(follow(&mut opens, &skills_at("4")).is_empty());
        opens.skill_tab(
            Node::skill(Owner::You, "other").within(INSTRUCTIONS_FILE),
            true,
        );
        let (key, reading) = opens.settle(sent, Err(Refused::Changed)).unwrap();
        assert_eq!(key, node);
        let controls = opens.get(&node).unwrap().controls();
        assert!(!controls.save() && !controls.overwrite() && !controls.revert);
        opens.read(reading, Read::Text("theirs".into(), Some(revision("4"))));
        assert_eq!(opens.get(&node).unwrap().text(), "theirs");
        assert_eq!(opens.shown().unwrap().text(), INSTRUCTIONS);
    }
}
