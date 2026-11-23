//! The skills the server keeps: in each layer, the directories under the layer's
//! `skills/` directory, which the library's discovery reads as the command line reads a
//! user's `~/.agents/skills`, an account's skill replacing the system's of its name; and
//! each layer's instruction text. A file is changed in a turn at the system store once
//! its body is staged, outside every skill, so that the change and its caller's leave are
//! decided together without the turn waiting on an upload, and a skill never holds an
//! upload in flight.

use std::{
    io::{self, Read as _, Seek as _},
    os::unix::fs::DirBuilderExt as _,
    path::{Path, PathBuf},
};

use serde::Serialize;
use skyhook::{
    db::Db,
    tool::builtins::{
        Held, HostSkills, INSTRUCTIONS_FILE, KeptSkill, SkillInstructions, SkillName, SkillWarning,
        held, names_within,
    },
};
use skyhook_base::limits::MAX_TEXT_BYTES;
use skyhook_worker::{
    diagnostic::{Failure, Fault},
    fs::{AsyncFile, CommitMode, PermissionPolicy, StagedWriter},
    local::Local,
    op::{FsError, IoKind, PathKind, Resolution, Resolve, ResolvedPath, TargetPath},
    target::Target as _,
};
use tokio::io::{AsyncRead, AsyncReadExt as _};

use crate::{
    Error,
    account::{Account, AccountId, Caller},
    layer::{Layer, Layers},
};

mod instructions;

pub(crate) use instructions::Instruction;

#[derive(Debug, PartialEq, Eq, Serialize)]
pub(crate) struct Summary {
    name: String,
    description: String,
}

/// The skills discovery finds; to a caller who may change their layer, also what it
/// skipped.
#[derive(Debug, Serialize)]
pub(crate) struct Listed {
    skills: Vec<Summary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    skipped: Option<Vec<Skipped>>,
}

/// A directory or file discovery skipped, relative to its layer's skills directory, and
/// why.
#[derive(Debug, Serialize)]
pub(crate) struct Skipped {
    path: String,
    reason: String,
}

async fn discovered(directories: impl IntoIterator<Item = PathBuf>) -> HostSkills {
    let kept = HostSkills::kept(directories).await;
    for warning in kept.warnings() {
        tracing::warn!(%warning, "skipped a skill directory");
    }
    kept
}

impl Listed {
    fn of(kept: &HostSkills, skipped: Option<Vec<Skipped>>) -> Self {
        Self {
            skills: kept.skills().map(|skill| Summary::of(&skill)).collect(),
            skipped,
        }
    }
}

impl From<&SkillWarning> for Skipped {
    fn from(warning: &SkillWarning) -> Self {
        Self {
            path: warning.path().to_owned(),
            reason: warning.reason(),
        }
    }
}

impl Summary {
    fn of(skill: &KeptSkill<'_>) -> Self {
        Self {
            name: skill.name().to_owned(),
            description: skill.description().to_owned(),
        }
    }
}

#[derive(Debug, Serialize)]
pub(crate) struct Skill {
    #[serde(flatten)]
    summary: Summary,
    files: Vec<File>,
}

/// A file of a skill: its path as the file routes take it, and its size.
#[derive(Debug, Serialize)]
struct File {
    path: String,
    bytes: u64,
}

impl Layers {
    /// The skills of `layer` as `caller` reads it, with what discovery skipped there
    /// when `caller` may change the layer.
    pub(crate) async fn list(&self, caller: &Caller, layer: Layer) -> Listed {
        let directory = self.skills(layer, caller.account.id);
        let kept = discovered([directory]).await;
        let skipped = caller.leave_in(layer).is_ok();
        let skipped = skipped.then(|| kept.warnings().iter().map(Skipped::from).collect());
        Listed::of(&kept, skipped)
    }

    /// The skills `account` is offered: the system's, each replaced by the account's of
    /// its name, and the account's others.
    pub(crate) async fn effective(&self, account: AccountId) -> Listed {
        let layers = [Layer::System, Layer::User];
        let directories = layers.map(|layer| self.skills(layer, account));
        Listed::of(&discovered(directories).await, None)
    }

    pub(crate) async fn skill(
        &self,
        layer: Layer,
        account: AccountId,
        name: SkillName,
    ) -> Result<Skill, Error> {
        let kept = HostSkills::named(&self.skills(layer, account), &name).await;
        let Some(skill) = kept.skills().next() else {
            return Err(Error::NoSkill(name));
        };
        let root = self.root(layer, account, name).await?;
        Ok(Skill {
            summary: Summary::of(&skill),
            files: files(&root).await?,
        })
    }

    pub(crate) async fn file(
        &self,
        layer: Layer,
        account: AccountId,
        name: SkillName,
        path: String,
    ) -> Result<AsyncFile, Error> {
        let root = self.root(layer, account, name).await?;
        let file = within(&root, &path, PathKind::Existing).await?;
        if file.directory {
            return Err(Error::Directory(path));
        }
        let opened = skyhook_worker::fs::open_regular(file.path.native(), u64::MAX).await;
        Ok(opened
            .map_err(|error| Error::Unread(path, error))?
            .into_async())
    }

    /// Give the file `path` of the skill `name` of `layer` the bytes of `body`, as
    /// `caller` asks, making the directories it is in; a `SKILL.md` only if the library
    /// admits it. The body is staged first, and the directories are made in the turn
    /// that commits the file, so an upload makes nothing in a skill until it lands.
    pub(crate) async fn put(
        &self,
        caller: &Caller,
        layer: Layer,
        name: SkillName,
        path: String,
        mut body: impl AsyncRead + Unpin,
    ) -> Result<(), Error> {
        let leave = caller.leave_in(layer)?;
        let directory = self.skills(layer, caller.account.id).join(name.as_str());
        let root = skyhook_base::blocking(move || anchored(&directory)).await?;
        let destination = within(&root, &path, PathKind::Writable).await?;
        if destination.directory {
            return Err(Error::Directory(path));
        }
        let destination = PathBuf::from(destination.path.as_str());
        let instructions = instructions(&root, &destination).await;
        let staging = self.staging().to_owned();
        let made = skyhook_base::blocking(move || {
            skyhook_worker::fs::private_directory(&staging).map(|()| staging)
        });
        let staging = made.await.map_err(io::Error::from)?;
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
        let change = move |account: &Account, _: &Db| {
            let made = Made::directory(&parent)?;
            staged
                .commit(CommitMode::Replace)
                .map_err(io::Error::from)?;
            made.keep();
            let (account, skill) = (account.name.as_str(), name.as_str());
            tracing::info!(account, %layer, skill, file = ?path, bytes, "put a skill's file");
            Ok::<_, Error>(())
        };
        self.turn(leave, change).await
    }

    /// Delete the file or directory `path` of the skill `name` of `layer`, as `caller`
    /// asks; never its `SKILL.md`, which goes with the skill.
    pub(crate) async fn delete_file(
        &self,
        caller: &Caller,
        layer: Layer,
        name: SkillName,
        path: String,
    ) -> Result<(), Error> {
        let leave = caller.leave_in(layer)?;
        let root = self.root(layer, caller.account.id, name.clone()).await?;
        let entry = within(&root, &path, PathKind::Removable).await?;
        if instructions(&root, Path::new(entry.path.as_str())).await {
            return Err(Error::Instructions);
        }
        let change = move |account: &Account, _: &Db| {
            removed(&entry).map_err(|error| Error::Unread(path.clone(), error))?;
            let (account, skill) = (account.name.as_str(), name.as_str());
            tracing::info!(account, %layer, skill, file = ?path, "deleted a skill's file");
            Ok(())
        };
        self.turn(leave, change).await
    }

    pub(crate) async fn delete(
        &self,
        caller: &Caller,
        layer: Layer,
        name: SkillName,
    ) -> Result<(), Error> {
        let leave = caller.leave_in(layer)?;
        let skills = self.skills(layer, caller.account.id);
        let absent = || Error::NoSkill(name.clone());
        let skills =
            tokio::fs::canonicalize(&skills)
                .await
                .map_err(|error| match error.kind() {
                    io::ErrorKind::NotFound => absent(),
                    _ => error.into(),
                })?;
        let entry = match within(&skills, name.as_str(), PathKind::Removable).await {
            Err(Error::NoFile(_)) => return Err(absent()),
            entry => entry?,
        };
        let change = move |account: &Account, _: &Db| {
            removed(&entry).map_err(|error| Error::Unread(name.as_str().to_owned(), error))?;
            let (account, skill) = (account.name.as_str(), name.as_str());
            tracing::info!(account, %layer, skill, "deleted a skill");
            Ok(())
        };
        self.turn(leave, change).await
    }

    /// The directory of the skill `name` of `layer` as `account` has it, its links
    /// resolved.
    async fn root(
        &self,
        layer: Layer,
        account: AccountId,
        name: SkillName,
    ) -> Result<PathBuf, Error> {
        let skill = self.skills(layer, account).join(name.as_str());
        match tokio::fs::canonicalize(&skill).await {
            Ok(root) => Ok(root),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Err(Error::NoSkill(name)),
            Err(error) => Err(error.into()),
        }
    }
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

/// The regular files the skill directory `root` [holds](held), its `SKILL.md` first and
/// the rest in path order.
async fn files(root: &Path) -> Result<Vec<File>, Error> {
    let root = root.to_owned();
    let held = skyhook_base::blocking(move || held(&root)).await;
    let files = held.map_err(Error::Unlisted)?.into_iter();
    let mut files: Vec<_> = (files.filter_map(|(path, node)| match node {
        Held::File(_, bytes) => Some(File { path, bytes }),
        Held::Directory => None,
    }))
    .collect();
    let order = |file: &File| (file.path != INSTRUCTIONS_FILE, PathBuf::from(&file.path));
    files.sort_by_cached_key(order);
    Ok(files)
}

fn removed(entry: &ResolvedPath) -> Result<(), FsError> {
    let path = entry.path.native();
    match entry.directory {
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
    use tokio::io::AsyncWriteExt as _;

    use super::*;
    use crate::{
        Server,
        account::{Caller, tests::caller},
        tests::{bounded, server, until},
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

    fn listed(listed: Listed) -> serde_json::Value {
        serde_json::to_value(listed).unwrap()
    }

    /// An account is offered the system's skills but those it has one of the name of,
    /// which it is offered its own of, and its own others.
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
        let expected = serde_json::json!({"skills": [
            {"name": "own", "description": "user own"},
            {"name": "review", "description": "user review"},
            {"name": "shared", "description": "system shared"},
        ]});
        assert_eq!(listed(offered), expected);
    }

    /// An upload makes nothing in its skill until it lands: one cancelled while another
    /// into the same new directory still arrives leaves that one to land.
    #[tokio::test]
    async fn a_cancelled_upload_leaves_another_into_its_skill_to_land() {
        let (data, server, _, alice) = fixture().await;
        let server = std::sync::Arc::new(server);
        let staging = data.path().join("staging");
        let staged = move || std::fs::read_dir(&staging).map_or(0, |entries| entries.count());
        let upload = |file: &str| {
            let (sending, body) = tokio::io::duplex(64);
            let (server, alice, path) = (server.clone(), alice.clone(), file.to_owned());
            let name = "demo".parse().unwrap();
            let put = async move {
                server
                    .layers
                    .put(&alice, Layer::User, name, path, body)
                    .await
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
        let name = || "demo".parse::<SkillName>().unwrap();
        let invalid = b"---\ndescription: [x]\n---\nBody";
        for path in [INSTRUCTIONS_FILE, "docs/real.md"] {
            let put = server
                .layers
                .put(&root, Layer::System, name(), path.into(), &invalid[..]);
            let put = put.await;
            assert!(matches!(put, Err(Error::Invalid(_))), "{path}: {put:?}");
        }
        for path in [INSTRUCTIONS_FILE, "docs/real.md", "docs"] {
            let deleted = server
                .layers
                .delete_file(&root, Layer::System, name(), path.into());
            let deleted = deleted.await;
            assert!(
                matches!(deleted, Err(Error::Instructions)),
                "{path}: {deleted:?}"
            );
        }
        let kept = serde_json::json!([{"name": "demo", "description": "What it does"}]);
        assert_eq!(
            listed(server.layers.list(&root, Layer::System).await)["skills"],
            kept
        );
    }

    /// A skill directory an admin places by hand is listed as any is; one that is no
    /// skill is skipped, and a listing of its layer tells a caller who may change the
    /// layer which it is, within the layer, and why.
    #[tokio::test]
    async fn a_directory_placed_by_hand_is_listed_and_one_that_is_no_skill_is_skipped() {
        let (data, server, root, alice) = fixture().await;
        let system = data.path().join("skills");
        placed(&system, "review", "# Review\n\nChecks a change");
        placed(&system, "broken", "---\ndescription: [x]\n---\nBody");
        std::fs::create_dir_all(system.join("empty")).unwrap();
        let own = data
            .path()
            .join(format!("users/{}/skills", alice.account.id.0));
        std::fs::create_dir_all(own.join("draft")).unwrap();
        let review = serde_json::json!({"name": "review", "description": "Checks a change"});
        let admins = listed(server.layers.list(&root, Layer::System).await);
        assert_eq!(admins["skills"], serde_json::json!([review]));
        let skipped = admins["skipped"].as_array().unwrap();
        let skipped: Vec<_> = (skipped.iter())
            .map(|skipped| (skipped["path"].as_str(), skipped["reason"].as_str()))
            .collect();
        std::assert_matches!(
            skipped[..],
            [
                (Some("broken/SKILL.md"), Some(yaml)),
                (Some("empty/SKILL.md"), Some("not found")),
            ] if yaml.starts_with("invalid YAML frontmatter"),
            "{skipped:?}"
        );
        let told_nothing = serde_json::json!({"skills": [review]});
        assert_eq!(
            listed(server.layers.list(&alice, Layer::System).await),
            told_nothing
        );
        let effective = server.layers.effective(alice.account.id).await;
        assert_eq!(listed(effective), told_nothing);
        assert_eq!(
            listed(server.layers.list(&alice, Layer::User).await),
            serde_json::json!({"skills": [], "skipped": [
                {"path": "draft/SKILL.md", "reason": "not found"},
            ]})
        );
    }
}
