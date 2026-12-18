//! A layer's skills as a reader of the configuration holds them: each directory of the
//! layer's skills directory, the skill it is or why discovery skipped it, and its files.
use std::path::{Component, Path};

use serde::{Deserialize, Serialize};
use skyhook_base::decode::Layer;

use crate::accounts::AccountName;

use super::Revision;

/// Whether a subscription to the shared configuration is shown every other account's own
/// skills, as only a signed-in admin's is: what a page that shows them asks for. A
/// product's settings hold no skills.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TheirSkills {
    #[default]
    Hidden,
    Shown,
}

/// Why discovery skipped an entry of a layer's skills directory.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[serde(rename_all = "snake_case")]
pub enum Skip {
    #[error("it is not a directory")]
    NotADirectory,
    #[error("its name is not a skill's: ASCII letters, digits, `-`, `_` and `.`")]
    Name,
    #[error("it holds no SKILL.md")]
    NoInstructions,
    #[error("its SKILL.md leads outside it")]
    Escapes,
    #[error("its SKILL.md is not a regular file")]
    InstructionsNotAFile,
    #[error("its SKILL.md is larger than a skill's instructions may be")]
    TooLarge,
    #[error("its SKILL.md is not UTF-8 text")]
    NotText,
    #[error("its SKILL.md's frontmatter is not closed")]
    Unterminated,
    /// Its `SKILL.md`'s frontmatter is no YAML mapping, as the parser says.
    #[error("its SKILL.md's frontmatter is invalid: {0}")]
    Frontmatter(String),
    #[error("its SKILL.md has no description and no prose to describe it by")]
    NoDescription,
    /// It, or its `SKILL.md`, could not be read, for this reason.
    #[error("it could not be read: {0}")]
    Unreadable(String),
}

/// What a directory of a layer's skills directory is to discovery.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkillState {
    /// A skill sessions are offered, by this description.
    Usable {
        description: String,
    },
    /// A skill sessions are offered, by this description, whose files could not be listed,
    /// for this reason.
    Unlisted {
        description: String,
        reason: String,
    },
    Skipped(Skip),
}

impl SkillState {
    /// Whether sessions are offered the skill, whether or not its files could be listed.
    pub fn usable(&self) -> bool {
        matches!(self, Self::Usable { .. } | Self::Unlisted { .. })
    }

    /// What the directory is marked by among a layer's: why discovery skipped it, or that
    /// its files could not be read; none where it is a skill whose files are listed.
    pub fn mark(&self) -> Option<Skip> {
        match self {
            Self::Usable { .. } => None,
            Self::Unlisted { reason, .. } => Some(Skip::Unreadable(reason.clone())),
            Self::Skipped(skip) => Some(skip.clone()),
        }
    }
}

/// A regular file of a skill directory: its path from the directory, with `/` between its
/// names, its size and its revision.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillFile {
    pub path: String,
    pub bytes: u64,
    pub revision: Revision,
}

/// A directory of a layer's skills directory, by its name as the directory lists it, and
/// its files: its `SKILL.md` first, then the rest in path order.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillDirectory {
    pub layer: Layer,
    /// Of another account's own skills, as a signed-in admin reads them, whose they are.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<AccountName>,
    pub name: String,
    pub state: SkillState,
    pub files: Vec<SkillFile>,
}

/// The name of a skill's instructions file, which the files of a directory list first.
pub const INSTRUCTIONS_FILE: &str = "SKILL.md";

impl SkillDirectory {
    /// The directory `name` of `layer`'s, holding `files` in their order.
    pub fn new(layer: Layer, name: String, state: SkillState, mut files: Vec<SkillFile>) -> Self {
        files.sort_by(|one, other| file_place(one).cmp(&file_place(other)));
        Self {
            layer,
            account: None,
            name,
            state,
            files,
        }
    }

    /// Where it stands among the directories of the layers: the system's first, then the
    /// reader's own, then each other account's, each layer's by name.
    pub fn place(&self) -> (Layer, Option<&AccountName>, &str) {
        (self.layer, self.account.as_ref(), &self.name)
    }

    /// Whether it, an account's, takes the place of a usable skill of the system's of its
    /// name among `held`, as it does where it is usable itself.
    pub fn replaces(&self, held: &[SkillDirectory]) -> bool {
        let system = |held: &&Self| held.place() == (Layer::System, None, &self.name);
        self.layer == Layer::User
            && self.state.usable()
            && (held.iter()).any(|held| system(&held) && held.state.usable())
    }

    /// Hold `file` in its place, in that of any held at its path.
    pub fn hold(&mut self, file: SkillFile) {
        self.files.retain(|held| held.path != file.path);
        let at = (self.files).partition_point(|held| file_place(held) < file_place(&file));
        self.files.insert(at, file);
    }
}

/// Where a file stands among its directory's: its `SKILL.md` first, then by path.
fn file_place(file: &SkillFile) -> (bool, &str) {
    (file.path != INSTRUCTIONS_FILE, &file.path)
}

skyhook_base::string_newtype! {
    /// A skill's name, which is its directory's: ASCII letters, digits, `-`, `_` and `.`,
    /// and neither `.` nor `..`.
    #[derive(PartialOrd, Ord)]
    pub struct SkillName(InvalidSkillName) = |name| {
        let named = |byte: u8| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.');
        let admitted = !matches!(name, "" | "." | "..") && name.bytes().all(named);
        admitted.then_some(()).ok_or(InvalidSkillName)
    };
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("a skill's name is ASCII letters, digits, `-`, `_` and `.`, and neither `.` nor `..`")]
pub struct InvalidSkillName;

/// Whether `path`, as it is spelled, names something inside the directory it is read
/// in: it is nonblank and relative, with no `..`. Whether its links lead out is its
/// machine's to resolve.
pub fn names_within(path: &str) -> bool {
    let inside = |component| matches!(component, Component::Normal(_) | Component::CurDir);
    !path.trim().is_empty() && Path::new(path).components().all(inside)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A skill whose files could not be listed is offered as any skill is: an account's
    /// takes the place of the system's of its name, and the system's has its place taken.
    #[test]
    fn a_skill_whose_files_are_unlisted_replaces_and_is_replaced() {
        let directory = |layer, state: &SkillState| {
            SkillDirectory::new(layer, "kit".to_owned(), state.clone(), Vec::new())
        };
        let description = "Kit".to_owned();
        let usable = SkillState::Usable {
            description: description.clone(),
        };
        let reason = "permission denied".to_owned();
        let unlisted = SkillState::Unlisted {
            description,
            reason,
        };
        for (system, own) in [(&usable, &unlisted), (&unlisted, &usable)] {
            let held = [
                directory(Layer::System, system),
                directory(Layer::User, own),
            ];
            assert!(held[1].replaces(&held), "{held:?}");
        }
    }
}
