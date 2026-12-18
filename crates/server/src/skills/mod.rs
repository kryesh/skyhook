//! The skills the server keeps: in each layer, the directories under the layer's
//! `skills/` directory, which the library's discovery reads as the command line reads a
//! user's `~/.agents/skills`, an account's skill replacing the system's of its name; and
//! each layer's instruction text. A directory discovery skips is read and changed, by its
//! name there, only by whoever may change its layer, which is how it is put right. A file
//! is changed in a turn at the system store once its body is staged, outside every skill,
//! so that the change and its caller's leave are decided together without the turn
//! waiting on an upload, and a skill never holds an upload in flight. Each change is made,
//! and then pushed to the subscriptions to the shared configuration that read the layer, in
//! the turn of each skill directory it changes, which an upload takes only once staged.

use std::{
    ffi::{OsStr, OsString},
    io::{self, Read as _, Seek as _},
    os::unix::{
        ffi::OsStrExt as _,
        fs::{DirBuilderExt as _, PermissionsExt as _},
    },
    path::{Path, PathBuf},
};

use serde::Serialize;
use skyhook::{
    db::Db,
    tool::builtins::{
        Held, HostSkills, INSTRUCTIONS_FILE, SkillInstructions, Stamp, held, unlisted,
    },
};
use skyhook_base::{
    failure::{Failure, Fault, IoKind, Operation, Subject},
    limits::MAX_TEXT_BYTES,
    path::{Resolution, ResolvedPath, TargetPath},
};
use skyhook_display::config::effective::ConfigurationDelta;
use skyhook_display::config::row::Named;
use skyhook_display::config::{
    Revision,
    skill::{SkillDirectory, SkillFile, SkillName, SkillState, Skip, TheirSkills, names_within},
};
use skyhook_worker::{
    fs::{AsyncFile, CommitMode, PermissionPolicy, StagedWriter},
    local::Local,
    op::{FsError, PathKind, Resolve},
    target::Target as _,
};
use tokio::io::{AsyncRead, AsyncReadExt as _};

use crate::{
    Error, Server,
    account::{Account, AccountId, AccountName, Caller, Leave},
    config::{Pushes, Reader},
    layer::{Expected, Layer, Layers, STAGING, staging},
    notices::Notices,
};

mod instructions;

pub(crate) use instructions::{Instruction, instruction_text, other_instruction_texts};

/// A directory of a layer's skills directory, by its name there: a skill's, or one
/// discovery skipped, which whoever may change the layer names to put it right. It is
/// listed, and named, with `%` and each byte of its name that is not UTF-8 written as `%`
/// and two hex digits, so a name no text spells is named as well as any.
#[derive(Clone, Debug, PartialEq, Eq, Hash, serde::Deserialize)]
#[serde(try_from = "String")]
pub(crate) struct Directory {
    listed: String,
    entry: OsString,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error(
    "a skill directory is named by one entry of its layer's skills directory, `%` and each \
     byte that is not UTF-8 written as `%` and two hex digits"
)]
pub(crate) struct Unlisted;

impl Directory {
    /// The directory `entry` of a skills directory lists.
    fn of(entry: &OsStr) -> Self {
        let mut listed = String::new();
        for chunk in entry.as_bytes().utf8_chunks() {
            listed.push_str(&chunk.valid().replace('%', "%25"));
            for byte in chunk.invalid() {
                listed.push_str(&format!("%{byte:02X}"));
            }
        }
        Self {
            listed,
            entry: entry.to_owned(),
        }
    }

    /// Its name as it is listed.
    pub(crate) fn as_str(&self) -> &str {
        &self.listed
    }

    /// Its name as text, where it is text.
    fn text(&self) -> Option<&str> {
        self.entry.to_str()
    }
}

impl std::str::FromStr for Directory {
    type Err = Unlisted;

    fn from_str(listed: &str) -> Result<Self, Unlisted> {
        Self::try_from(listed.to_owned())
    }
}

impl TryFrom<String> for Directory {
    type Error = Unlisted;

    fn try_from(listed: String) -> Result<Self, Unlisted> {
        let (mut bytes, mut rest) = (Vec::new(), listed.as_bytes());
        while let Some((&byte, after)) = rest.split_first() {
            rest = after;
            if byte != b'%' {
                bytes.push(byte);
                continue;
            }
            let hex = rest.get(..2).and_then(|hex| std::str::from_utf8(hex).ok());
            let byte = hex
                .and_then(|hex| u8::from_str_radix(hex, 16).ok())
                .ok_or(Unlisted)?;
            bytes.push(byte);
            rest = &rest[2..];
        }
        let named = !matches!(&bytes[..], b"" | b"." | b"..")
            && bytes != STAGING.as_bytes()
            && bytes.len() <= 255
            && !bytes.contains(&b'/')
            && !bytes.contains(&0);
        named
            .then(|| Self::of(OsStr::from_bytes(&bytes)))
            .ok_or(Unlisted)
    }
}

/// A skill an account is offered: its name and description, the layer it comes from, and
/// whether it takes the place of the system's of its name.
#[derive(Debug, PartialEq, Eq, Serialize)]
pub(crate) struct Summary {
    name: String,
    description: String,
    layer: Layer,
    replaces: bool,
}

/// The skills discovery finds in a layer; to a caller who may change the layer, also
/// what it skipped there.
#[derive(Debug, Serialize)]
pub(crate) struct Listed {
    skills: Vec<SkillDirectory>,
}

/// The skills an account is offered, each by the layer it comes from.
#[derive(Debug, Serialize)]
pub(crate) struct Offered {
    skills: Vec<Summary>,
}

/// What to read and push of one changed directory.
enum Told {
    Directory(Directory),
    Files(Directory, Vec<String>),
}

impl Told {
    /// The paths as the directory's files are listed, however a request spelled them.
    fn files<const N: usize>(name: Directory, root: &Path, paths: [&Path; N]) -> Self {
        let listed = paths.map(|path| {
            let within = path.strip_prefix(root).unwrap_or(path);
            let names = within.iter().map(OsStr::to_string_lossy);
            Vec::from_iter(names).join("/")
        });
        Self::Files(name, listed.into())
    }
}

/// Only a server layer has a private staging directory beside its skills.
pub(crate) async fn kept(directories: impl IntoIterator<Item = PathBuf>) -> HostSkills {
    HostSkills::kept_except(directories, Some(STAGING)).await
}

/// The skills of `directories`, in order, as discovery reads them, logging what it skips.
async fn discovered(directories: impl IntoIterator<Item = PathBuf>) -> HostSkills {
    let kept = kept(directories).await;
    for warning in kept.warnings() {
        tracing::warn!(%warning, "skipped a skill directory");
    }
    kept
}

/// The state of each directory `kept` read, by its name: each skill, and each directory
/// it skipped where `skipped`.
fn states(kept: &HostSkills, skipped: bool) -> Vec<(Directory, SkillState)> {
    let skills = kept.skills().map(|skill| {
        let description = skill.description().to_owned();
        let name = Directory::of(OsStr::new(skill.name()));
        (name, SkillState::Usable { description })
    });
    let warnings = kept.warnings().iter().filter(|_| skipped);
    let skips = warnings.filter_map(|warning| {
        let (entry, skip) = warning.entry()?;
        Some((
            Directory::of(OsStr::new(entry)),
            SkillState::Skipped(skip.clone()),
        ))
    });
    skills.chain(skips).collect()
}

/// The entries of the skills directory `skills` whose names are not UTF-8, which
/// discovery reads by no name of theirs: each is skipped for its name.
async fn untold(skills: &Path) -> Vec<OsString> {
    let skills = skills.to_owned();
    let listed = skyhook_base::blocking(move || {
        let entries = std::fs::read_dir(skills)?.map(|entry| Ok(entry?.file_name()));
        entries.collect::<io::Result<Vec<_>>>()
    });
    let names = listed.await.unwrap_or_default();
    let untold = names.into_iter().filter(|name| name.to_str().is_none());
    untold.collect()
}

/// Whether a directory of `state` is shown to a reader that `changes` its layer, or to one
/// that does not: a skill to either, whether or not its files could be listed, and one
/// discovery skipped only to its layer's changers.
fn shown(changes: bool, state: &SkillState) -> bool {
    changes || state.usable()
}

/// Whether `reader` reads a directory of `layer`'s of `state`: an account's every one of
/// its own layer's, and of the system's only its skills but on a signed-in admin's
/// connection.
fn reads(layer: Layer, reader: Reader, state: &SkillState) -> bool {
    shown(layer == Layer::User || reader == Reader::Admin, state)
}

impl Layers {
    /// The skills of `layer` as `caller` reads it, each with its files, and to a caller
    /// who may change the layer each directory discovery skipped there, and why.
    pub(crate) async fn list(&self, caller: &Caller, layer: Layer) -> Listed {
        let account = caller.account.id;
        let changes = caller.leave_in(layer).is_ok();
        let states = self.states(layer, account, changes, true).await;
        let shows = |state: &SkillState| shown(changes, state);
        let mut skills = self.read(layer, account, states, shows).await;
        skills.sort_by(|one, other| one.place().cmp(&other.place()));
        Listed { skills }
    }

    /// The directories of `layer` as `account` has them, of their state in `states`, each
    /// with its files as [`with_files`](Self::with_files) reads it, that `shows`.
    async fn read(
        &self,
        layer: Layer,
        account: AccountId,
        states: impl IntoIterator<Item = (Directory, SkillState)>,
        shows: impl Fn(&SkillState) -> bool,
    ) -> Vec<SkillDirectory> {
        let mut read = Vec::new();
        // Reading a directory's files leaves whether it is usable as discovery read it, so
        // one that is not shown is not read.
        for (name, state) in states.into_iter().filter(|(_, state)| shows(state)) {
            let directory = self.with_files(layer, account, name, state).await;
            read.extend(directory);
        }
        read
    }

    /// The state of each directory of `layer` as `account` has it: each skill, and where
    /// `skipped` each directory discovery skipped, logged where `logged`.
    async fn states(
        &self,
        layer: Layer,
        account: AccountId,
        skipped: bool,
        logged: bool,
    ) -> Vec<(Directory, SkillState)> {
        let skills = self.skills(layer, account);
        let kept = match logged {
            true => discovered([skills.clone()]).await,
            false => kept([skills.clone()]).await,
        };
        let mut states = states(&kept, skipped);
        // Discovery reads an entry whose name is not UTF-8 by a name holding U+FFFD that
        // is not its own, where it finds nothing, so that name is read as gone; only where
        // it reads a name holding U+FFFD is the directory listed again, for those entries.
        let lost = |(name, _): &(Directory, _)| name.listed.contains(char::REPLACEMENT_CHARACTER);
        if skipped && states.iter().any(lost) {
            let untold = untold(&skills).await;
            let named = untold.iter().map(|entry| Directory::of(entry));
            states.extend(named.map(|name| (name, SkillState::Skipped(Skip::Name))));
        }
        states
    }

    /// The skills `account` is offered: the system's, each replaced by the account's of
    /// its name, and the account's others, in name order.
    pub(crate) async fn effective(&self, account: AccountId) -> Offered {
        let [system, own] = [Layer::System, Layer::User].map(|layer| self.skills(layer, account));
        let (system, own) = (discovered([system]).await, discovered([own]).await);
        let summary = |layer, replaces, skill: skyhook::tool::builtins::KeptSkill<'_>| Summary {
            name: skill.name().to_owned(),
            description: skill.description().to_owned(),
            layer,
            replaces,
        };
        let replaced = |name: &str| system.skills().any(|skill| skill.name() == name);
        let own = own
            .skills()
            .map(|skill| summary(Layer::User, replaced(skill.name()), skill));
        let mut skills = Vec::from_iter(own);
        let shared = system
            .skills()
            .filter(|skill| !skills.iter().any(|own| own.name == skill.name()));
        let shared = Vec::from_iter(shared.map(|skill| summary(Layer::System, false, skill)));
        skills.extend(shared);
        skills.sort_by(|one, other| one.name.cmp(&other.name));
        Offered { skills }
    }

    /// What `account`'s `reader` reads of the skills of each layer, each directory with
    /// its files, in their place: where `theirs` is shown, which a signed-in admin's
    /// subscription alone asks, each other account's skills too.
    pub(crate) async fn held_skills(
        &self,
        account: AccountId,
        (reader, theirs): (Reader, TheirSkills),
    ) -> Vec<SkillDirectory> {
        let mut held = Vec::new();
        for layer in [Layer::System, Layer::User] {
            let states = self.states(layer, account, true, false).await;
            let shows = |state: &SkillState| reads(layer, reader, state);
            held.extend(self.read(layer, account, states, shows).await);
        }
        if theirs == TheirSkills::Shown {
            let others = self
                .system
                .read(move |db| Account::others(db, account))
                .await;
            for (other, name) in others.unwrap_or_default() {
                let states = self.states(Layer::User, other, false, false).await;
                let shows = |state: &SkillState| shown(false, state);
                let read = self.read(Layer::User, other, states, shows).await;
                held.extend(read.into_iter().map(|skill| SkillDirectory {
                    account: Some(name.clone()),
                    ..skill
                }));
            }
        }
        held.sort_by(|one, other| one.place().cmp(&other.place()));
        held
    }

    /// The directory `name` of `layer` as `account` has it, of `state`, with its files:
    /// none where it is gone, as where discovery read it by a name that is not its own;
    /// where its files cannot be listed, with none, a skill still and else skipped as
    /// unreadable.
    async fn with_files(
        &self,
        layer: Layer,
        account: AccountId,
        name: Directory,
        state: SkillState,
    ) -> Option<SkillDirectory> {
        let files = match &state {
            SkillState::Skipped(Skip::NotADirectory) => Ok(Vec::new()),
            _ => {
                let skill = self.skills(layer, account).join(&name.entry);
                match tokio::fs::canonicalize(&skill).await {
                    Ok(root) => files(&root).await,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => return None,
                    Err(error) => {
                        let subject = Subject::path(skill.to_string_lossy().into_owned());
                        Err(Failure::at(Operation::Inspect, subject, error))
                    }
                }
            }
        };
        let (state, files) = match files {
            Ok(files) => (state, files),
            Err(failure) => {
                tracing::warn!(?failure, "a skill directory's files were not listed");
                let reason = unlisted(failure);
                let state = match state {
                    SkillState::Usable { description }
                    | SkillState::Unlisted { description, .. } => SkillState::Unlisted {
                        description,
                        reason,
                    },
                    SkillState::Skipped(_) => SkillState::Skipped(Skip::Unreadable(reason)),
                };
                (state, Vec::new())
            }
        };
        Some(SkillDirectory::new(layer, name.listed, state, files))
    }

    /// What discovery makes of the directory `name` of `layer` as `account` has it: none
    /// where the layer lists none of that name. One whose name is not text is skipped for
    /// it.
    async fn state(
        &self,
        layer: Layer,
        account: AccountId,
        name: &Directory,
    ) -> Option<SkillState> {
        let skills = self.skills(layer, account);
        let Some(text) = name.text() else {
            let listed = tokio::fs::symlink_metadata(skills.join(&name.entry)).await;
            return listed.ok().map(|_| SkillState::Skipped(Skip::Name));
        };
        let kept = HostSkills::named(&skills, text).await;
        states(&kept, true).pop().map(|(_, state)| state)
    }

    /// The directory `name` of `layer` as `caller` may read it, with its files: a skill
    /// to whoever reads the layer, and one discovery skipped to whoever may change it.
    pub(crate) async fn skill(
        &self,
        caller: &Caller,
        layer: Layer,
        name: Directory,
    ) -> Result<SkillDirectory, Error> {
        let changes = caller.leave_in(layer).is_ok();
        let account = caller.account.id;
        let state = self.skill_of((layer, account, changes), &name).await?;
        self.with_files(layer, account, name.clone(), state)
            .await
            .ok_or_else(|| Error::NoSkill(name.as_str().to_owned()))
    }

    /// Discovery decides who may read a skill. Reading one file needs no listing
    /// of the rest of the directory.
    async fn skill_of(
        &self,
        (layer, account, changes): (Layer, AccountId, bool),
        name: &Directory,
    ) -> Result<SkillState, Error> {
        self.state(layer, account, name)
            .await
            .filter(|state| shown(changes, state))
            .ok_or_else(|| Error::NoSkill(name.as_str().to_owned()))
    }

    /// The file `path` of the directory `name` of `layer`, where `caller` may read it, and
    /// its revision.
    pub(crate) async fn file(
        &self,
        caller: &Caller,
        layer: Layer,
        name: Directory,
        path: String,
    ) -> Result<(AsyncFile, Revision), Error> {
        let changes = caller.leave_in(layer).is_ok();
        self.file_of((layer, caller.account.id, changes), name, path)
            .await
    }

    /// The file `path` of the skill `name` of the account named `account`'s own, which an
    /// admin reads and changes nothing of, and its revision.
    pub(crate) async fn their_file(
        &self,
        account: AccountName,
        name: Directory,
        path: String,
    ) -> Result<(AsyncFile, Revision), Error> {
        let found = self.system.read(move |db| {
            let found = Account::find(db, &account)?;
            Ok::<_, Error>(found.map(|found| found.id).ok_or(Error::NoAccount(account)))
        });
        let account = found.await??;
        self.file_of((Layer::User, account, false), name, path)
            .await
    }

    /// The file `path` of the directory `name` of `layer` as `account` has it, where the
    /// directory is read as [`skill_of`](Self::skill_of) reads it, and its revision.
    async fn file_of(
        &self,
        (layer, account, changes): (Layer, AccountId, bool),
        name: Directory,
        path: String,
    ) -> Result<(AsyncFile, Revision), Error> {
        self.skill_of((layer, account, changes), &name).await?;
        let root = self.root(layer, account, &name).await?;
        let file = within(&root, &path, PathKind::Existing).await?;
        if file.directory {
            return Err(Error::Directory(path));
        }
        let opened = skyhook_worker::fs::open_regular(file.path.native(), u64::MAX).await;
        let opened = opened.map_err(|error| Error::Unread(path.clone(), error))?;
        let metadata = opened.metadata().map_err(Error::Io)?;
        Ok((opened.into_async(), revision(&metadata)))
    }
}

impl Server {
    /// Give the file `path` of the directory `name` of `layer` the bytes of `body`, as
    /// `caller` asks, making the directories it is in, where the file is at `expected`
    /// when that names a revision; a `SKILL.md` only if the library admits it, and a new
    /// directory only by a skill's name. The body is staged first, and the directories are
    /// made in the turn that commits the file, so an upload makes nothing in a skill until
    /// it lands.
    pub(crate) async fn put_skill_file(
        &self,
        caller: &Caller,
        (layer, name, path): (Layer, Directory, String),
        expected: Option<Expected>,
        mut body: impl AsyncRead + Unpin,
    ) -> Result<Revision, Error> {
        let leave = caller.leave_in(layer)?;
        let account = caller.account.id;
        let skills = self.layers.skills(layer, account);
        let directory = skills.join(&name.entry);
        let root = skyhook_base::blocking(move || anchored(&directory)).await?;
        let destination = within(&root, &path, PathKind::Writable).await?;
        if destination.directory {
            return Err(Error::Directory(path));
        }
        let destination = PathBuf::from(destination.path.as_str());
        let instructions = instructions(&root, &destination).await;
        let staging = skyhook_base::blocking(move || staging(&skills)).await?;
        let staged = StagedWriter::create_in(&staging, &destination, PermissionPolicy::Private);
        let mut staged = staged.await.map_err(|error| io::Error::from(&error))?;
        let (mut chunk, mut bytes) = (vec![0; 64 * 1024], 0);
        loop {
            let read = body.read(&mut chunk).await.map_err(Error::Upload)?;
            if read == 0 {
                break;
            }
            staged.write(&chunk[..read]).await?;
            bytes += read;
        }
        staged.sync().await?;
        let staged = staged.staged().await.map_err(io::Error::from)?;
        let staged = match instructions {
            true => {
                let read = move || {
                    let (mut file, mut bytes) = (staged.as_file(), Vec::new());
                    file.rewind()?;
                    file.take(MAX_TEXT_BYTES + 1).read_to_end(&mut bytes)?;
                    SkillInstructions::read(bytes)?;
                    Ok::<_, Error>(staged)
                };
                skyhook_base::blocking(read).await?
            }
            false => staged,
        };
        let parent = destination.parent().unwrap_or(&root).to_owned();
        let change = move |account: &Account, [name]: [Directory; 1]| {
            let fresh = !root.exists();
            if fresh
                && name
                    .text()
                    .and_then(|text| text.parse::<SkillName>().ok())
                    .is_none()
            {
                return Err(Error::SkillName(name.as_str().to_owned()));
            }
            let previous = stands_at(&destination, expected.as_ref(), &path)?;
            // Preserve execute bits from the file we are replacing, not one that was
            // there before the upload. Read and write access stay private.
            if let Some(previous) = previous {
                let execute = previous.permissions().mode() & 0o111;
                if execute != 0 {
                    let mode = std::fs::Permissions::from_mode(0o600 | execute);
                    staged.as_file().set_permissions(mode)?;
                }
            }
            let made = Made::directory(&parent)?;
            let mode = match expected {
                Some(Expected::Absent) => CommitMode::NoClobber,
                _ => CommitMode::Replace,
            };
            if let Err(error) = staged.commit(mode) {
                if mode == CommitMode::NoClobber && error.error.kind == IoKind::AlreadyExists {
                    return Err(Error::Stale(path));
                }
                return Err(io::Error::from(error).into());
            }
            made.keep();
            let written = revision(&std::fs::symlink_metadata(&destination)?);
            let (account, skill) = (account.name.as_str(), name.as_str());
            tracing::info!(account, %layer, skill, file = ?path, bytes, "put a skill's file");
            let told = match fresh || instructions {
                true => Told::Directory(name),
                false => Told::files(name, &root, [&destination]),
            };
            Ok(([told], written))
        };
        self.change_skill((layer, account), [name], leave, change)
            .await
    }

    /// Give the file `from` of the directory `name` of `layer` the path `to` within it, as
    /// `caller` asks, where it is at `expected` when that names a revision: its bytes and
    /// revision go with it, and nothing is left at `from`. Neither path is the skill's
    /// `SKILL.md`, and nothing is at `to`.
    pub(crate) async fn rename_skill_file(
        &self,
        caller: &Caller,
        (layer, name, from): (Layer, Directory, String),
        to: String,
        expected: Option<Expected>,
    ) -> Result<Option<Revision>, Error> {
        let leave = caller.leave_in(layer)?;
        let account = caller.account.id;
        let root = self.layers.root(layer, account, &name).await?;
        let source = within(&root, &from, PathKind::Removable).await?;
        let target = within(&root, &to, PathKind::Writable).await?;
        let (source, target) = (
            PathBuf::from(source.path.as_str()),
            PathBuf::from(target.path.as_str()),
        );
        for path in [&source, &target] {
            if instructions(&root, path).await {
                return Err(Error::Instructions);
            }
        }
        if target.starts_with(&source) {
            return Err(Error::Within(to));
        }
        let parent = target.parent().unwrap_or(&root).to_owned();
        let change = move |account: &Account, [name]: [Directory; 1]| {
            if expected.is_some() {
                stands_at(&source, expected.as_ref(), &from)?;
            }
            if std::fs::symlink_metadata(&target).is_ok() {
                return Err(Error::Taken(to.clone()));
            }
            let made = Made::directory(&parent)?;
            std::fs::rename(&source, &target)?;
            made.keep();
            let (account, skill) = (account.name.as_str(), name.as_str());
            tracing::info!(account, %layer, skill, from, to, "renamed a skill's file");
            let (told, written) = match target.is_dir() {
                true => (Told::Directory(name), None),
                false => {
                    let written = revision(&std::fs::symlink_metadata(&target)?);
                    let told = Told::files(name, &root, [&source, &target]);
                    (told, Some(written))
                }
            };
            Ok(([told], written))
        };
        self.change_skill((layer, account), [name], leave, change)
            .await
    }

    /// Give the directory `name` of `layer` the name `to`, as `caller` asks: what it holds
    /// goes with it, and nothing of its name is left.
    pub(crate) async fn rename_skill(
        &self,
        caller: &Caller,
        (layer, name): (Layer, Directory),
        to: SkillName,
    ) -> Result<(), Error> {
        let leave = caller.leave_in(layer)?;
        let account = caller.account.id;
        let skills = self.layers.listed(layer, account, &name).await?;
        let (source, target) = (skills.join(&name.entry), skills.join(to.as_str()));
        let renamed = Directory::of(OsStr::new(to.as_str()));
        let change = move |account: &Account, [name, renamed]: [Directory; 2]| {
            if std::fs::symlink_metadata(&target).is_ok() {
                return Err(Error::Taken(to.as_str().to_owned()));
            }
            std::fs::rename(&source, &target)?;
            let (account, from, to) = (account.name.as_str(), name.as_str(), to.as_str());
            tracing::info!(account, %layer, from, to, "renamed a skill");
            Ok(([Told::Directory(name), Told::Directory(renamed)], ()))
        };
        self.change_skill((layer, account), [name, renamed], leave, change)
            .await
    }

    /// Delete the file or directory `path` of the directory `name` of `layer`, as `caller`
    /// asks; never its `SKILL.md`, which goes with the skill.
    pub(crate) async fn delete_skill_file(
        &self,
        caller: &Caller,
        (layer, name, path): (Layer, Directory, String),
        expected: Option<Expected>,
    ) -> Result<(), Error> {
        let leave = caller.leave_in(layer)?;
        let account = caller.account.id;
        let root = self.layers.root(layer, account, &name).await?;
        let entry = within(&root, &path, PathKind::Removable).await?;
        if instructions(&root, Path::new(entry.path.as_str())).await {
            return Err(Error::Instructions);
        }
        let change = move |account: &Account, [name]: [Directory; 1]| {
            if expected.is_some() {
                stands_at(entry.path.native(), expected.as_ref(), &path)?;
            }
            removed(entry.path.native(), entry.directory)
                .map_err(|error| Error::Unread(path.clone(), error))?;
            let (account, skill) = (account.name.as_str(), name.as_str());
            tracing::info!(account, %layer, skill, file = ?path, "deleted a skill's file");
            let told = match entry.directory {
                true => Told::Directory(name),
                false => Told::files(name, &root, [Path::new(entry.path.as_str())]),
            };
            Ok(([told], ()))
        };
        self.change_skill((layer, account), [name], leave, change)
            .await
    }

    /// Delete the directory `name` of `layer` and all it holds, as `caller` asks.
    pub(crate) async fn delete_skill(
        &self,
        caller: &Caller,
        (layer, name): (Layer, Directory),
    ) -> Result<(), Error> {
        let leave = caller.leave_in(layer)?;
        let account = caller.account.id;
        let skills = self.layers.listed(layer, account, &name).await?;
        let entry = skills.join(&name.entry);
        let change = move |account: &Account, [name]: [Directory; 1]| {
            // The entry itself goes, a link among them, never what a link leads to.
            let directory = std::fs::symlink_metadata(&entry).is_ok_and(|found| found.is_dir());
            removed(&entry, directory)
                .map_err(|error| Error::Unread(name.as_str().to_owned(), error))?;
            let (account, skill) = (account.name.as_str(), name.as_str());
            tracing::info!(account, %layer, skill, "deleted a skill");
            Ok(([Told::Directory(name)], ()))
        };
        self.change_skill((layer, account), [name], leave, change)
            .await
    }

    /// Take each directory's turn once, in name order. Once admitted, the server
    /// holds the turns through the change and its push, even if the request ends.
    async fn change_skill<const N: usize, R: Send + 'static>(
        &self,
        (layer, account): (Layer, AccountId),
        directories: [Directory; N],
        leave: Leave,
        change: impl FnOnce(&Account, [Directory; N]) -> Result<([Told; N], R), Error> + Send + 'static,
    ) -> Result<R, Error> {
        let owner = account.owning(layer);
        let mut names: Vec<_> = directories.iter().map(|name| name.listed.clone()).collect();
        names.sort_unstable();
        names.dedup();
        let mut turns = Vec::with_capacity(N);
        for name in names {
            turns.push(self.layers.changing.turn(&(owner, name)).await);
        }
        let (layers, notices) = (self.layers.clone(), self.links.notices.clone());
        self.event(async move {
            let _turns = turns;
            let write = move |asker: &Account, _: &Db| {
                Ok((asker.name.clone(), change(asker, directories)?))
            };
            let (name, (told, written)) = layers.turn(leave, write).await?;
            layers.tell(&notices, (layer, account, name), told).await;
            Ok(written)
        })
        .await
    }
}

impl Layers {
    /// The skills directory of `layer` as `account` has it, its links resolved, where it
    /// lists a directory `name`.
    async fn listed(
        &self,
        layer: Layer,
        account: AccountId,
        name: &Directory,
    ) -> Result<PathBuf, Error> {
        let absent = || Error::NoSkill(name.as_str().to_owned());
        let skills = tokio::fs::canonicalize(self.skills(layer, account)).await;
        let skills = skills.map_err(|error| match error.kind() {
            io::ErrorKind::NotFound => absent(),
            _ => error.into(),
        })?;
        // No name a directory is asked by holds a separator, so it names an entry of the
        // skills directory and nothing beneath or above it.
        let entry = skills.join(&name.entry);
        match tokio::fs::symlink_metadata(&entry).await {
            Ok(_) => Ok(skills),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Err(absent()),
            Err(error) => Err(error.into()),
        }
    }

    /// Push each of `told`, as it is now, to each subscription to the shared configuration
    /// that reads `layer` as `account`, named `name`, has it: the account's own where it is
    /// an account's, and every other account's that shows its skills; every account's for
    /// the system's; as each reader reads it. Nothing is read where nobody follows.
    async fn tell<const N: usize>(
        &self,
        notices: &Notices,
        (layer, account, name): (Layer, AccountId, AccountName),
        told: [Told; N],
    ) {
        let owner = account.owning(layer);
        let followed = notices.configured(&Named::Config, owner);
        // An admin's page that shows them reads an account's own skills too, of each only
        // what it may use.
        let admins = owner.is_some_and(|owner| notices.shows_their_skills(owner));
        if followed.is_empty() && !admins {
            return;
        }
        for told in told {
            let (skill, paths) = match told {
                Told::Directory(skill) => (skill, None),
                Told::Files(skill, paths) => (skill, Some(paths)),
            };
            let found = self.state(layer, account, &skill).await;
            let read = match found.clone() {
                Some(state) => self.with_files(layer, account, skill.clone(), state).await,
                None => None,
            };
            let state = read.as_ref().map(|read| read.state.clone());
            // Both paths of a rename come from one listing. If listing changed the
            // state discovery found, readers need the whole directory instead.
            let deltas = match (read, paths) {
                (None, _) => vec![ConfigurationDelta::SkillRemoved {
                    layer,
                    account: None,
                    name: skill.listed,
                }],
                (Some(read), Some(paths)) if found.as_ref() == Some(&read.state) => {
                    let delta = |path| {
                        let skill = read.name.clone();
                        match read.files.iter().find(|file| file.path == path) {
                            Some(file) => ConfigurationDelta::SkillFile {
                                layer,
                                account: None,
                                skill,
                                file: file.clone(),
                            },
                            None => ConfigurationDelta::SkillFileRemoved {
                                layer,
                                account: None,
                                skill,
                                path,
                            },
                        }
                    };
                    paths.into_iter().map(delta).collect()
                }
                (Some(read), _) => vec![ConfigurationDelta::Skill(read)],
            };
            // A reader that does not read a directory is told it is gone, and nothing of
            // its files.
            let visible = |reads: bool| match (reads, deltas.as_slice()) {
                (true, _) => deltas.clone(),
                (false, [ConfigurationDelta::Skill(read)]) => {
                    vec![ConfigurationDelta::SkillRemoved {
                        layer,
                        account: None,
                        name: read.name.clone(),
                    }]
                }
                (false, _) => Vec::new(),
            };
            let mut pushes: Pushes = Vec::with_capacity(followed.len());
            for (account, reader) in &followed {
                let reads = state
                    .as_ref()
                    .is_none_or(|state| reads(layer, *reader, state));
                pushes.push(((*account, *reader), visible(reads)));
            }
            notices.push_configuration(&Named::Config, pushes);
            if let (Some(owner), true) = (owner, admins) {
                let reads = state.as_ref().is_none_or(|state| shown(false, state));
                for delta in visible(reads) {
                    notices.push_their_skills(owner, theirs(delta, &name));
                }
            }
        }
    }

    /// The directory of the skill `name` of `layer` as `account` has it, its links
    /// resolved.
    async fn root(
        &self,
        layer: Layer,
        account: AccountId,
        name: &Directory,
    ) -> Result<PathBuf, Error> {
        let skill = self.skills(layer, account).join(&name.entry);
        match tokio::fs::canonicalize(&skill).await {
            Ok(root) => Ok(root),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                Err(Error::NoSkill(name.as_str().to_owned()))
            }
            Err(error) => Err(error.into()),
        }
    }
}

/// `delta`, of an account's own skills, as an admin reads it: of the account named `name`.
fn theirs(mut delta: ConfigurationDelta, name: &AccountName) -> ConfigurationDelta {
    let account = match &mut delta {
        ConfigurationDelta::Skill(read) => &mut read.account,
        ConfigurationDelta::SkillRemoved { account, .. }
        | ConfigurationDelta::SkillFile { account, .. }
        | ConfigurationDelta::SkillFileRemoved { account, .. } => account,
        _ => return delta,
    };
    *account = Some(name.clone());
    delta
}

fn revision(metadata: &std::fs::Metadata) -> Revision {
    Stamp::of(metadata).revision(metadata.len())
}

/// Inspect the entry in the turn that changes it. A directory or link is neither
/// an absent entry nor the regular file a condition names.
fn stands_at(
    destination: &Path,
    expected: Option<&Expected>,
    path: &str,
) -> Result<Option<std::fs::Metadata>, Error> {
    let current = match std::fs::symlink_metadata(destination) {
        Ok(metadata) if metadata.is_file() => Some(metadata),
        Ok(_) if expected.is_some() => return Err(Error::Stale(path.to_owned())),
        Ok(_) => None,
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    if let Some(expected) = expected {
        expected.check(path, current.as_ref().map(revision))?;
    }
    Ok(current)
}

/// `path` as this machine resolves it inside the directory `root` for a use of `kind`:
/// spelled inside it, and reaching nothing outside it through a link.
async fn within(root: &Path, path: &str, kind: PathKind) -> Result<ResolvedPath, Error> {
    let outside = || Error::Outside(path.to_owned());
    if !names_within(path) {
        return Err(outside());
    }
    let workspace = TargetPath::new(root.to_string_lossy());
    let resolve = Resolve {
        workspace,
        paths: vec![(path.into(), kind)],
    };
    let Ok(Ok(mut resolved)) = Local::new(root.to_owned()).call(resolve).await;
    match resolved.pop().map(|resolved| resolved.resolution) {
        Some(Ok(Resolution::Resolved(found))) if !found.outside => Ok(found),
        Some(Err(Failure {
            fault: Fault::Os(error),
            ..
        })) => match error.kind {
            IoKind::NotFound => Err(Error::NoFile(path.to_owned())),
            _ => Err(Error::Unplaced(path.to_owned(), error)),
        },
        _ => Err(outside()),
    }
}

/// Whether `entry`, resolved inside the skill directory `root`, is or holds the skill's
/// `SKILL.md` or the file that, through its links, it is: what a put validates as one
/// and a deletion refuses to remove.
async fn instructions(root: &Path, entry: &Path) -> bool {
    let resolved = within(root, INSTRUCTIONS_FILE, PathKind::Writable).await;
    let resolved = resolved.map(|resolved| PathBuf::from(resolved.path.as_str()));
    let mut held = std::iter::once(root.join(INSTRUCTIONS_FILE)).chain(resolved.ok());
    held.any(|held| held.starts_with(entry))
}

/// `path` with the links of as much of it as is there resolved, and the rest, which a
/// change makes as directories, after it.
fn anchored(path: &Path) -> io::Result<PathBuf> {
    let mut missing = Vec::new();
    let mut there = path;
    loop {
        match std::fs::canonicalize(there) {
            Ok(resolved) => {
                return Ok(missing
                    .into_iter()
                    .rev()
                    .fold(resolved, |path, name| path.join(name)));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let (Some(parent), Some(name)) = (there.parent(), there.file_name()) else {
                    return Err(error);
                };
                missing.push(name);
                there = parent;
            }
            Err(error) => return Err(error),
        }
    }
}

/// The regular files the skill directory `root` [holds](held), each with its revision.
async fn files(root: &Path) -> Result<Vec<SkillFile>, Failure> {
    let root = root.to_owned();
    let files = skyhook_base::blocking(move || held(&root))
        .await?
        .into_iter();
    let files = files.filter_map(|(path, node)| match node {
        Held::File(_, bytes, stamp) => Some(SkillFile {
            path,
            bytes,
            revision: stamp.revision(bytes),
        }),
        Held::Directory => None,
    });
    Ok(files.collect())
}

fn removed(path: &Path, directory: bool) -> Result<(), FsError> {
    match directory {
        true => skyhook_worker::fs::remove_tree_unless_live(path),
        false => skyhook_worker::fs::remove_file_unless_live(path),
    }
}

/// The directories a turn made for a file, deepest first, which it removes again unless
/// the file is put.
struct Made(Vec<PathBuf>);

impl Made {
    /// Make `directory` and those above it that are missing, for the server's user alone.
    fn directory(directory: &Path) -> io::Result<Self> {
        let missing = directory.ancestors().take_while(|above| !above.exists());
        let made = Self(missing.map(Path::to_owned).collect());
        for directory in made.0.iter().rev() {
            std::fs::DirBuilder::new().mode(0o700).create(directory)?;
        }
        Ok(made)
    }

    fn keep(mut self) {
        self.0.clear();
    }
}

impl Drop for Made {
    fn drop(&mut self) {
        for directory in &self.0 {
            let _ = std::fs::remove_dir(directory);
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use skyhook_display::config::effective::Configuration;
    use tokio::io::AsyncWriteExt as _;

    use super::*;
    use crate::{
        account::{Caller, tests::caller},
        config::tests::caught_up,
        sessions::tests::{Hosted, SPEAKS, directory, registered, tether},
        tests::{bounded, server, until},
        turns::tests::holders,
    };

    /// A server with the admin `root` and the user `alice`, and the caller of each.
    pub(crate) async fn fixture() -> (tempfile::TempDir, Server, Caller, Caller) {
        let data = tempfile::tempdir().unwrap();
        let server = server(data.path(), "http://skyhook.example", None).await;
        let root = caller(&server.accounts, "root").await;
        let alice = caller(&server.accounts, "alice").await;
        (data, server, root, alice)
    }

    /// Write the skill `name` with `instructions` into the skills directory `skills`, as
    /// an admin does by hand.
    pub(crate) fn placed(skills: &Path, name: &str, instructions: &str) {
        std::fs::create_dir_all(skills.join(name)).unwrap();
        std::fs::write(skills.join(name).join(INSTRUCTIONS_FILE), instructions).unwrap();
    }

    fn json(listed: impl Serialize) -> serde_json::Value {
        serde_json::to_value(listed).unwrap()
    }

    fn mode(path: &Path, mode: u32) {
        let mode = std::os::unix::fs::PermissionsExt::from_mode(mode);
        std::fs::set_permissions(path, mode).unwrap();
    }

    fn named(name: &str) -> Directory {
        name.parse().unwrap()
    }

    /// The name and state of each directory `listed` lists.
    fn states_of(listed: &Listed) -> Vec<(&str, &SkillState)> {
        let states = listed.skills.iter();
        states
            .map(|skill| (skill.name.as_str(), &skill.state))
            .collect()
    }

    /// An account is offered the system's skills but those it has one of the name of,
    /// which it is offered its own of, as taking their place, and its own others.
    #[tokio::test]
    async fn an_accounts_skill_replaces_the_systems_of_its_name_and_adds_to_the_rest() {
        let (data, server, _, alice) = fixture().await;
        let account = alice.account.id;
        let system = data.path().join("skills");
        let own = data.path().join(format!("users/{}/skills", account.0));
        for (skills, name, description) in [
            (&system, "shared", "system shared"),
            (&system, "review", "system review"),
            (&own, "review", "user review"),
            (&own, "own", "user own"),
        ] {
            placed(
                skills,
                name,
                &format!("---\ndescription: {description}\n---\nBody"),
            );
        }
        let offered = server.layers.effective(account).await;
        let skill = |name, description, layer, replaces| {
            serde_json::json!({"name": name, "description": description, "layer": layer,
                               "replaces": replaces})
        };
        let expected = serde_json::json!({"skills": [
            skill("own", "user own", "user", false),
            skill("review", "user review", "user", true),
            skill("shared", "system shared", "system", false),
        ]});
        assert_eq!(json(offered), expected);
    }

    /// A deployment can supply its skills on a separate, even read-only, volume.
    /// A write once it is writable lands by rename on that volume.
    #[tokio::test]
    async fn a_separate_skills_volume_serves_reads_and_accepts_uploads_when_writable() {
        let (data, original, _, _) = fixture().await;
        original.stop().await;
        drop(original);
        // On Linux /dev/shm normally provides a second filesystem without a mount
        // privilege. Elsewhere still exercise a read-only directory outside the store.
        let volume = tempfile::tempdir_in("/dev/shm")
            .or_else(|_| tempfile::tempdir())
            .unwrap();
        let skills = volume.path();
        std::os::unix::fs::symlink(skills, data.path().join("skills")).unwrap();
        placed(skills, "demo", "# Demo\n\nShared");
        mode(skills, 0o555);
        let settings = crate::tests::settings(data.path());
        let products = crate::config::tests::products();
        let web = crate::WebClient::default();
        let (server, _held) = Server::start(settings, |_| None, products, web)
            .await
            .unwrap();
        let root = caller(&server.accounts, "root").await;
        let listed = server.layers.list(&root, Layer::System).await;
        let usable = SkillState::Usable {
            description: "Shared".to_owned(),
        };
        assert_eq!(states_of(&listed), [("demo", &usable)]);
        mode(skills, 0o700);
        let at = (Layer::System, named("demo"), "notes".to_owned());
        server
            .put_skill_file(&root, at, None, &b"complete"[..])
            .await
            .unwrap();
        assert_eq!(
            std::fs::read(skills.join("demo/notes")).unwrap(),
            b"complete"
        );
        let listed = server.layers.list(&root, Layer::System).await;
        assert_eq!(states_of(&listed), [("demo", &usable)]);
        server.stop().await;
    }

    /// An upload makes nothing in its skill until it lands: one cancelled while another
    /// into the same new directory still arrives leaves that one to land.
    #[tokio::test]
    async fn a_cancelled_upload_leaves_another_into_its_skill_to_land() {
        let (data, server, _, alice) = fixture().await;
        let server = std::sync::Arc::new(server);
        let staging = data.path().join(STAGING);
        let staged = move || std::fs::read_dir(&staging).map_or(0, |entries| entries.count());
        let upload = |file: &str| {
            let (sending, body) = tokio::io::duplex(64);
            let (server, alice, path) = (server.clone(), alice.clone(), file.to_owned());
            let put = async move {
                let at = (Layer::User, named("demo"), path);
                server.put_skill_file(&alice, at, None, body).await
            };
            (sending, tokio::spawn(put))
        };
        let (mut first, cancelled) = upload("notes/a.md");
        first.write_all(b"a").await.unwrap();
        until(async || (staged() == 1).then_some(())).await;
        let (mut second, landing) = upload("notes/b.md");
        second.write_all(b"b").await.unwrap();
        until(async || (staged() == 2).then_some(())).await;
        cancelled.abort();
        assert!(cancelled.await.unwrap_err().is_cancelled());
        drop(second);
        bounded(landing).await.unwrap().unwrap();
        let skill = data
            .path()
            .join(format!("users/{}/skills/demo", alice.account.id.0));
        let landed = std::fs::read_to_string(skill.join("notes/b.md"));
        assert_eq!(landed.unwrap(), "b");
        // The first body is still open. Staging it must not hold up shutdown.
        bounded(server.stop()).await;
    }

    /// A conditional rename or deletion never changes a directory that replaced a file.
    #[tokio::test]
    async fn a_conditional_rename_or_deletion_requires_a_file() {
        let (_data, server, _, alice) = fixture().await;
        let demo = server
            .layers
            .skills(Layer::User, alice.account.id)
            .join("demo");
        let at = || (Layer::User, named("demo"), "notes".to_owned());
        let put = server.put_skill_file(&alice, at(), None, &b"first"[..]);
        let revision = put.await.unwrap();
        let source = demo.join("notes");
        std::fs::remove_file(&source).unwrap();
        std::fs::create_dir(&source).unwrap();
        std::fs::write(source.join("a"), "second").unwrap();
        let rename = |expected| server.rename_skill_file(&alice, at(), "refs".to_owned(), expected);
        for expected in [
            Expected::Revision(revision),
            Expected::Any,
            Expected::Absent,
        ] {
            let deleted = server
                .delete_skill_file(&alice, at(), Some(expected.clone()))
                .await;
            assert!(matches!(deleted, Err(Error::Stale(path)) if path == "notes"));
            let moved = rename(Some(expected)).await;
            assert!(matches!(moved, Err(Error::Stale(path)) if path == "notes"));
        }
        assert!(rename(None).await.unwrap().is_none());
        assert_eq!(
            std::fs::read_to_string(demo.join("refs/a")).unwrap(),
            "second"
        );
    }

    /// A request dropped while its change runs cannot leave subscribers behind or
    /// let a later change of the directory overtake its push. Shutdown waits for both.
    #[tokio::test]
    async fn an_abandoned_edit_still_pushes_its_change_in_order() {
        use crate::notices::ConfigurationTold;
        let (_data, server, _, alice) = fixture().await;
        let (layers, notices) = (&server.layers, &server.links.notices);
        let account = alice.account.id;
        let skills = layers.skills(Layer::User, account);
        placed(&skills, "demo", "# Demo\n\nNotes");
        let [_, (_, mut following)] = notices.configuration(account, &Named::Config);
        let abandon = async |text: &'static str| {
            let (started, running) = tokio::sync::oneshot::channel();
            let (release, gate) = std::sync::mpsc::channel();
            let root = skills.join("demo");
            let change = move |_: &Account, [name]: [Directory; 1]| {
                let path = root.join("notes");
                std::fs::write(&path, text)?;
                started.send(()).unwrap();
                gate.recv_timeout(std::time::Duration::from_secs(20))
                    .unwrap();
                Ok(([Told::files(name, &root, [&path])], ()))
            };
            let edit = server.change_skill(
                (Layer::User, account),
                [named("demo")],
                alice.leave(),
                change,
            );
            tokio::select! {
                result = edit => panic!("the edit finished before release: {result:?}"),
                started = bounded(running) => started.unwrap(),
            }
            release
        };
        let mut pushed = |bytes| {
            let pushed = following.try_recv().unwrap();
            let ConfigurationTold::Changed(changes) = pushed else {
                panic!("expected a file change");
            };
            assert!(
                matches!(&*changes, [ConfigurationDelta::SkillFile { file, .. }] if file.bytes == bytes)
            );
        };
        abandon("first").await.send(()).unwrap();
        let at = (Layer::User, named("demo"), "notes".to_owned());
        bounded(server.put_skill_file(&alice, at, None, &b"second"[..]))
            .await
            .unwrap();
        // By the second answer, both changes must already have been pushed.
        pushed(5);
        pushed(6);

        let release = abandon("last").await;
        let stopped = server.stop();
        tokio::pin!(stopped);
        tokio::select! {
            biased;
            () = &mut stopped => panic!("shutdown left the edit behind"),
            () = until(async || server.tasks.is_closed().then_some(())) => release.send(()).unwrap(),
        }
        bounded(stopped).await;
        pushed(4);
    }

    /// A skill's `SKILL.md` is the file it is once its links are followed: a put through
    /// the link, or to the file it leads to, is checked as a `SKILL.md`, and neither the
    /// link, nor that file, nor the directory holding it is deleted alone.
    #[tokio::test]
    async fn a_linked_skill_md_is_checked_and_kept_as_the_file_it_leads_to() {
        let (data, server, root, _) = fixture().await;
        let skill = data.path().join("skills/demo");
        std::fs::create_dir_all(skill.join("docs")).unwrap();
        std::fs::write(skill.join("docs/real.md"), "# Demo\n\nWhat it does").unwrap();
        std::os::unix::fs::symlink("docs/real.md", skill.join(INSTRUCTIONS_FILE)).unwrap();
        let invalid = b"---\ndescription: [x]\n---\nBody";
        for path in [INSTRUCTIONS_FILE, "docs/real.md"] {
            let at = (Layer::System, named("demo"), path.to_owned());
            let put = server.put_skill_file(&root, at, None, &invalid[..]);
            let put = put.await;
            assert!(matches!(put, Err(Error::Invalid(_))), "{path}: {put:?}");
        }
        for path in [INSTRUCTIONS_FILE, "docs/real.md", "docs"] {
            let at = (Layer::System, named("demo"), path.to_owned());
            let deleted = server.delete_skill_file(&root, at, None).await;
            assert!(
                matches!(deleted, Err(Error::Instructions)),
                "{path}: {deleted:?}"
            );
        }
        let listed = server.layers.list(&root, Layer::System).await;
        let usable = SkillState::Usable {
            description: "What it does".to_owned(),
        };
        assert_eq!(states_of(&listed), [("demo", &usable)]);
    }

    /// A directory discovery skips is listed, with why and with its files, to a caller who
    /// may change its layer, and to no other caller or first answer, by its name in the
    /// layer, `%` and a byte that is not UTF-8 escaped, beside one whose name is text
    /// holding U+FFFD in that byte's place, each once. A skill whose files cannot be listed
    /// is a skill still, to every reader, with none and a reason naming no server path. A
    /// skipped directory is read, and put right, by its name: given a `SKILL.md` where it
    /// has none, renamed where its name is no skill's, and deleted. A new directory is made
    /// only by a skill's name.
    #[tokio::test]
    async fn a_skipped_directory_is_listed_to_its_layers_changers_and_put_right_by_its_name() {
        let (data, server, root, alice) = fixture().await;
        let system = data.path().join("skills");
        placed(&system, "review", "# Review\n\nChecks a change");
        placed(&system, "broken", "---\ndescription: [x]\n---\nBody");
        std::fs::create_dir_all(system.join("notes")).unwrap();
        std::fs::write(system.join("notes/ideas.md"), "ideas").unwrap();
        placed(&system, "on call", "# On call\n\nHands over a shift");
        let large = vec![b'a'; MAX_TEXT_BYTES as usize + 1];
        std::fs::create_dir_all(system.join("large")).unwrap();
        std::fs::write(system.join("large").join(INSTRUCTIONS_FILE), large).unwrap();
        std::fs::create_dir_all(system.join("nested").join(INSTRUCTIONS_FILE)).unwrap();
        let unnamed = OsStr::from_bytes(b"rep\xff");
        placed(&system, "rep", "# Rep\n\nNot its name");
        std::fs::rename(system.join("rep"), system.join(unnamed)).unwrap();
        placed(&system, "50%off", "# Off\n\nNot a name");
        placed(&system, "rep\u{FFFD}", "# Rep\n\nNot a name either");
        placed(&system, "sealed", "# Sealed\n\nKeeps its notes shut");
        std::fs::create_dir_all(system.join("sealed/refs")).unwrap();
        mode(&system.join("sealed/refs"), 0o000);
        let review = SkillState::Usable {
            description: "Checks a change".to_owned(),
        };
        let admins = server.layers.list(&root, Layer::System).await;
        let broken = admins.skills.iter().find(|skill| skill.name == "broken");
        let broken = &broken.unwrap().state;
        std::assert_matches!(broken, SkillState::Skipped(Skip::Frontmatter(_)));
        let sealed = admins
            .skills
            .iter()
            .find(|skill| skill.name == "sealed")
            .unwrap();
        let data_path = data.path().to_str().unwrap();
        std::assert_matches!(
            &sealed.state,
            SkillState::Unlisted { reason, .. } if !reason.contains(data_path)
        );
        assert!(sealed.files.is_empty());
        let skipped = |skip| SkillState::Skipped(skip);
        assert_eq!(
            states_of(&admins),
            [
                ("50%25off", &skipped(Skip::Name)),
                ("broken", broken),
                ("large", &skipped(Skip::TooLarge)),
                ("nested", &skipped(Skip::InstructionsNotAFile)),
                ("notes", &skipped(Skip::NoInstructions)),
                ("on call", &skipped(Skip::Name)),
                ("rep%FF", &skipped(Skip::Name)),
                ("rep\u{FFFD}", &skipped(Skip::Name)),
                ("review", &review),
                ("sealed", &sealed.state),
            ]
        );
        let first = async |account: &Caller, reader| {
            let read = (reader, TheirSkills::Hidden);
            let held = server.layers.held_skills(account.account.id, read).await;
            let system = held.iter().filter(|skill| skill.layer == Layer::System);
            Vec::from_iter(system.map(|skill| skill.name.clone()))
        };
        assert_eq!(first(&alice, Reader::Account).await, ["review", "sealed"]);
        assert!(
            first(&root, Reader::Admin)
                .await
                .contains(&"sealed".to_owned())
        );
        let notes = admins.skills.iter().find(|skill| skill.name == "notes");
        let files = notes.unwrap().files.iter().map(|file| file.path.as_str());
        assert_eq!(Vec::from_iter(files), ["ideas.md"]);
        let users = server.layers.list(&alice, Layer::System).await;
        let offered = [("review", &review), ("sealed", &sealed.state)];
        assert_eq!(states_of(&users), offered);
        let unread = server
            .layers
            .skill(&alice, Layer::System, named("notes"))
            .await;
        assert!(matches!(unread, Err(Error::NoSkill(_))), "{unread:?}");
        let unread = server
            .layers
            .file(&alice, Layer::System, named("notes"), "ideas.md".into());
        assert!(matches!(unread.await, Err(Error::NoSkill(_))));
        let read = server
            .layers
            .skill(&alice, Layer::System, named("sealed"))
            .await;
        assert_eq!(read.unwrap().state, sealed.state);

        let at = |name: &str, path: &str| (Layer::System, named(name), path.to_owned());
        let made = server.put_skill_file(
            &root,
            at("notes", INSTRUCTIONS_FILE),
            None,
            &b"# Notes\n\nIdeas"[..],
        );
        made.await.unwrap();
        for (from, to) in [
            ("on call", "on-call"),
            ("rep%FF", "named"),
            ("sealed", "shut"),
        ] {
            let at = (Layer::System, named(from));
            server
                .rename_skill(&root, at, to.parse().unwrap())
                .await
                .unwrap();
        }
        mode(&system.join("shut/refs"), 0o700);
        for name in ["50%25off", "broken", "large", "nested", "rep\u{FFFD}"] {
            let deleted = server.delete_skill(&root, (Layer::System, named(name)));
            deleted.await.unwrap();
        }
        let fresh = server.put_skill_file(&root, at("no name", "a.md"), None, &b"a"[..]);
        assert!(matches!(fresh.await, Err(Error::SkillName(_))));
        let users = server.layers.list(&alice, Layer::System).await;
        let names = Vec::from_iter(states_of(&users).into_iter().map(|(name, _)| name));
        assert_eq!(names, ["named", "notes", "on-call", "review", "shut"]);
    }

    /// The skills directory `name` of `layer` that `held` holds, if any.
    fn held<'a>(held: &'a Configuration, layer: Layer, name: &str) -> Option<&'a SkillDirectory> {
        theirs(held, (layer, None, name))
    }

    /// The skill at `place` that `held` holds.
    fn theirs<'a>(
        held: &'a Configuration,
        place: (Layer, Option<&AccountName>, &str),
    ) -> Option<&'a SkillDirectory> {
        held.skills.iter().find(|skill| skill.place() == place)
    }

    /// What a subscription to the shared configuration holds of the skills is what a fresh
    /// read gives after each kind of change, read by an account, an admin's signed-in
    /// connection, and an account's and an admin's tethered terminals alike, each asking to
    /// be shown every other account's skills, and by an admin's signed-in connection that
    /// does not ask: the system's skills by every one, what discovery skipped of the
    /// system's by the admin's signed-in connections alone, an account's own, what was
    /// skipped of them too, by the account's, and each other account's skills, of them what
    /// is a skill, by the admin's signed-in connection that asks alone, as that account's.
    /// Once none follows that asks, a change of an account's skills is read for no admin.
    #[tokio::test]
    async fn a_subscriber_holds_each_change_of_the_skills_it_reads() {
        let hosted = Hosted::start().await;
        let mut terminals = Vec::new();
        let mut directories = Vec::new();
        for account in ["alice", "root"] {
            let identity = registered(&hosted, account).await;
            let (held, directory) = directory();
            let terminal = tether(&hosted, &identity, &directory, SPEAKS);
            terminals.push(terminal.await.unwrap());
            directories.push(held);
        }
        let (user, admin) = (hosted.connect("alice").await, hosted.connect("root").await);
        let mut followers = Vec::new();
        let terminals = terminals.iter().map(|terminal| &terminal.sessions);
        let asking = [&user, &admin].into_iter().chain(terminals);
        let asking = asking.map(|sessions| (sessions, TheirSkills::Shown));
        for (sessions, theirs) in asking.chain([(&admin, TheirSkills::Hidden)]) {
            let skyhook::display::Sessions::Remote(remote) = sessions else {
                unreachable!("a display connection is remote");
            };
            let following = remote.subscribe_configuration(Named::Config, theirs);
            followers.push(((remote, theirs), bounded(following).await.unwrap()));
        }
        let server = &hosted.app;
        let (layers, notices) = (&server.layers, &server.links.notices);
        let root = caller(&hosted.app.accounts, "root").await;
        let alice = caller(&hosted.app.accounts, "alice").await;
        let at = |layer, name: &str, path: &str| (layer, named(name), path.to_owned());
        let put = async |caller, at, bytes: &'static str| {
            let put = server.put_skill_file(caller, at, None, bytes.as_bytes());
            put.await.unwrap();
        };
        macro_rules! caught {
            () => {
                for (remote, following) in &mut followers {
                    caught_up(*remote, following).await;
                }
            };
        }
        put(
            &root,
            at(Layer::System, "review", INSTRUCTIONS_FILE),
            "# Review\n\nChecks",
        )
        .await;
        caught!();
        put(&root, at(Layer::System, "review", "notes.md"), "notes").await;
        caught!();
        put(&root, at(Layer::System, "draft", "notes.md"), "draft").await;
        caught!();
        let skipped = |(_, (holds, _)): &(_, (Configuration, _))| {
            held(holds, Layer::System, "draft").map(|draft| draft.state.clone())
        };
        let skipped = Vec::from_iter(followers.iter().map(skipped));
        let none = SkillState::Skipped(Skip::NoInstructions);
        assert_eq!(skipped, [None, Some(none.clone()), None, None, Some(none)]);
        put(
            &alice,
            at(Layer::User, "review", INSTRUCTIONS_FILE),
            "# Mine\n\nMine",
        )
        .await;
        put(&alice, at(Layer::User, "aside", "notes.md"), "aside").await;
        caught!();
        let (own, _) = &followers[0].1;
        assert!(
            held(own, Layer::User, "review")
                .unwrap()
                .replaces(&own.skills)
        );
        let alices = "alice".parse().unwrap();
        let holds = |followers: &[(_, (Configuration, _))], name| {
            let place = (Layer::User, Some(&alices), name);
            let held = |(_, (holds, _)): &(_, (Configuration, _))| theirs(holds, place).is_some();
            Vec::from_iter(followers.iter().map(held))
        };
        assert_eq!(
            holds(&followers, "review"),
            [false, true, false, false, false]
        );
        assert_eq!(holds(&followers, "aside"), [false; 5]);
        // Read afresh, as on an account's deletion, each reads what it asked for.
        notices.reread_admins();
        caught!();
        assert_eq!(
            holds(&followers, "review"),
            [false, true, false, false, false]
        );
        // Told of by the path the file is listed at, not as the request spells it.
        let moved = server.rename_skill_file(
            &root,
            at(Layer::System, "review", "notes.md"),
            "refs//notes.md".to_owned(),
            Some(Expected::Any),
        );
        moved.await.unwrap();
        caught!();
        put(
            &root,
            at(Layer::System, "draft", INSTRUCTIONS_FILE),
            "# Draft\n\nDrafts",
        )
        .await;
        caught!();
        let renamed = server.rename_skill(
            &alice,
            (Layer::User, named("review")),
            "mine".parse().unwrap(),
        );
        renamed.await.unwrap();
        caught!();
        // A skill made no skill by hand is read so by the next change through the API,
        // which an account's reader is told it reads no more.
        let review = hosted.data.join("skills/review");
        std::fs::write(
            review.join(INSTRUCTIONS_FILE),
            "---\ndescription: [x]\n---\n",
        )
        .unwrap();
        let deleted = server.delete_skill_file(&root, at(Layer::System, "review", "refs"), None);
        deleted.await.unwrap();
        caught!();
        assert!(held(&followers[0].1.0, Layer::System, "review").is_none());
        let deleted = server.delete_skill(&root, (Layer::System, named("draft")));
        deleted.await.unwrap();
        caught!();
        let kept = Vec::from_iter(followers[1].1.0.skills.iter().map(|skill| skill.place()));
        let alice = Some(&alices);
        assert_eq!(
            kept,
            [
                (Layer::System, None, "review"),
                (Layer::User, alice, "mine")
            ]
        );

        // Many changes of one directory at once, and of two: each subscriber ends holding
        // what the last of them left.
        let admin = &root;
        for directories in [&["one"][..], &["one", "two"]] {
            let changes = (0..12).map(|task| {
                let directory = directories[task % directories.len()];
                let (path, text) = match task % 3 {
                    0 => (
                        INSTRUCTIONS_FILE.to_owned(),
                        format!("# {directory}\n\n{task}"),
                    ),
                    1 => ("notes.md".to_owned(), task.to_string()),
                    _ => (format!("f{}.md", task % 4), "x".repeat(task)),
                };
                let gone = format!("f{}.md", (task + 1) % 4);
                async move {
                    let made = at(Layer::System, directory, &path);
                    let put = server.put_skill_file(admin, made, None, text.as_bytes());
                    put.await.unwrap();
                    let gone = at(Layer::System, directory, &gone);
                    drop(server.delete_skill_file(admin, gone, None).await);
                }
            });
            futures_util::future::join_all(changes).await;
            caught!();
        }
        // A change of a directory waits for the change of it before, and one of another
        // directory is made meanwhile.
        let one = (None, "one".to_owned());
        let turn = layers.changing.turn(&one).await;
        let last = put(&root, at(Layer::System, "one", "notes.md"), "last");
        let beside = async {
            until(async || (holders(&layers.changing, &one) > 1).then_some(())).await;
            put(&root, at(Layer::System, "two", "notes.md"), "beside").await;
            drop(turn);
        };
        tokio::join!(last, beside);
        caught!();
        let notes = |name| {
            let directory = held(&followers[1].1.0, Layer::System, name).unwrap();
            let notes = directory.files.iter().find(|file| file.path == "notes.md");
            notes.unwrap().bytes
        };
        assert_eq!([notes("one"), notes("two")], [4, 6]);

        // A skill whose files a hand change made unlistable reads, at the next change of
        // it, as a skill whose files are unlisted to every reader, and with its files again
        // once that is put right.
        let refs = hosted.data.join("skills/one/refs");
        std::fs::create_dir_all(&refs).unwrap();
        mode(&refs, 0o000);
        put(&root, at(Layer::System, "one", "notes.md"), "shut").await;
        caught!();
        for (_, (holds, _)) in &followers {
            let one = held(holds, Layer::System, "one").unwrap();
            std::assert_matches!(
                (&one.state, one.files.len()),
                (SkillState::Unlisted { .. }, 0)
            );
        }
        mode(&refs, 0o700);
        let deleted = server.delete_skill_file(&root, at(Layer::System, "one", "refs"), None);
        deleted.await.unwrap();
        caught!();
        let one = held(&followers[0].1.0, Layer::System, "one").unwrap();
        assert!(matches!(one.state, SkillState::Usable { .. }));

        let alice = caller(&hosted.app.accounts, "alice").await.account.id;
        assert!(notices.shows_their_skills(alice));
        followers.remove(1);
        until(async || (!notices.shows_their_skills(alice)).then_some(())).await;
    }
}
