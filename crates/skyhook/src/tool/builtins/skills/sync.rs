//! A skill the session's host holds, copied onto a root the host reaches through a
//! connector: the call that asks for the skill brings the session's copy on the root in
//! step with the host's directory, so the root's own tools reach its files.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    io,
    path::{Path, PathBuf},
};

use skyhook_base::{
    failure::{Failure, Fault, Operation, Subject, Unkeepable},
    files::{Entry, EntryKind},
    host::Os,
    path::TargetPath,
};
use skyhook_root::Digest;
use skyhook_worker::fs::{FileKind, PermissionPolicy};
use skyhook_worker::op::{self, Input, Mode};
use skyhook_worker::target::Target;

use crate::job::CancellationToken;
use crate::remote::Caller;
use crate::target::{RootMachine, files};
use crate::tool::{ToolError, target_tools::ExecutionTarget};
use skyhook_display::config::Revision;
use skyhook_display::identity::SessionId;

/// The copies a session keeps on its root of skills its host holds, brought in step one
/// at a time: bringing one in step removes what is not the host's, as a file another
/// call is still writing would be.
pub(super) struct Copies {
    session: SessionId,
    one: tokio::sync::Mutex<()>,
}

impl Copies {
    pub(super) fn new(session: SessionId) -> Self {
        Self {
            session,
            one: tokio::sync::Mutex::default(),
        }
    }

    /// Bring the session's copy on `root` of the host's skill `name`, whose directory the
    /// host resolved as `directory`, in step with that directory, and where the root keeps
    /// it: `skills/<session>/<name>` in its user's Skyhook cache directory, laid out as its
    /// spills are, beside the copies of the other skills the host holds, `beside`. Only
    /// files the host's directory holds as its own are sent, never one a link leads to,
    /// and only those the copy does not already hold.
    pub(super) async fn copy<'a>(
        &self,
        root: &RootMachine,
        name: &str,
        beside: impl IntoIterator<Item = &'a str>,
        directory: &TargetPath,
    ) -> Result<TargetPath, ToolError> {
        let _one = self.one.lock().await;
        let target = root
            .machine()
            .reached(&CancellationToken::new(), Caller::Session)
            .await?;
        let facts = target.facts();
        let cache = facts.cache.ok_or_else(|| {
            let subject = Subject::Label("skill copies".into());
            Failure::at(Operation::Resolve, subject, Fault::NoCacheDirectory)
        })?;
        let host = PathBuf::from(directory.native());
        let read = host.clone();
        let held = skyhook_base::blocking(move || held(&read)).await?;
        let id = self.session.to_string();
        let session = format!("{SKILLS}/{id}");
        let paths = [
            SKILLS.to_owned(),
            session.clone(),
            format!("{session}/{name}"),
        ]
        .map(|path| (path.into(), op::PathKind::Existing));
        let resolved = files::resolve_each(&target, &cache, paths).await?;
        let [skills, session, copy] = resolved.map(|sought| sought.spelled);
        if let Some((entry, why)) = unkeepable(facts.platform.os, name, beside, &held) {
            let separator = match facts.platform.os {
                Os::Linux => "/",
                Os::Windows => "\\",
            };
            let entry = (entry.split('/').filter(|name| !name.is_empty()))
                .fold(copy.to_string(), |path, name| path + separator + name);
            let subject = Subject::DirectoryEntry(entry.into());
            return Err(Failure::at(Operation::Validate, subject, Fault::Unkeepable(why)).into());
        }
        let resolved = files::resolve(&target, &copy, held.keys().map(String::as_str)).await?;
        let on_root: HashMap<&str, TargetPath> = (held.keys().map(String::as_str))
            .zip(spelled(resolved))
            .collect();
        // The cache's directory of copies, the session's, and the copy's own are each a
        // directory or nothing: anything else there is removed, a link never followed.
        // The session's is the user's alone, made or found as a spill's directory is,
        // before anything in it is read or written: the copies keep their host files'
        // permission bits, and no other user reaches them through it. Then every entry
        // of the copy the host's directory does not hold as it is goes; a directory it
        // holds is walked, never a link.
        for (parent, entry, path) in [(&cache, SKILLS, &skills), (&skills, id.as_str(), &session)] {
            if !directory_or_nothing(&target, parent, entry, path).await? {
                break;
            }
        }
        let private = op::CreateDirs {
            path: session.clone(),
            mode: PermissionPolicy::Private,
        };
        target.call(private).await??;
        let mut pending = match directory_or_nothing(&target, &session, name, &copy).await? {
            true => vec![(String::new(), copy.clone())],
            false => Vec::new(),
        };
        let (mut kept, mut directories) = (Vec::new(), HashSet::new());
        while let Some((relative, listed)) = pending.pop() {
            let mut stale = Vec::new();
            for entry in listing(&target, &listed).await? {
                let path = joined(&relative, &entry.name);
                match (entry.kind, held.get(&path)) {
                    (EntryKind::Directory, Some(Node::Directory)) => {
                        let listing = on_root[path.as_str()].clone();
                        directories.insert(path.clone());
                        pending.push((path, listing));
                    }
                    (EntryKind::File { .. }, Some(Node::File(..))) => kept.push(path),
                    _ => stale.push(entry.name),
                }
            }
            for path in spelled(files::resolve(&target, &listed, stale).await?) {
                remove(&target, path).await?;
            }
        }
        let theirs = kept.iter().map(|path| on_root[path.as_str()].clone());
        let digest = Digest {
            files: theirs.collect(),
        };
        let theirs = root.run(digest, Caller::Session).await?.end().await??;
        let ours = kept.iter().map(|path| text(&host.join(path)));
        let here = skyhook_root::Root::from(skyhook_worker::local::Local::new(host.clone()));
        let digest = Digest {
            files: ours.collect(),
        };
        let Ok(ours) = here.run(digest).end().await;
        let unchanged: HashSet<_> = (kept.iter().zip(theirs.iter().zip(ours?.iter())))
            .filter_map(|(path, (theirs, ours))| (theirs == ours).then_some(path))
            .collect();
        for (path, node) in &held {
            let mode = match *node {
                Node::File(mode, ..) => mode,
                // A file's write makes the directories above it, so only one that holds
                // nothing is made by itself.
                Node::Directory => {
                    let beneath = format!("{path}/");
                    let mut inside = held.range(beneath.clone()..);
                    let holds = (inside.next()).is_some_and(|(next, _)| next.starts_with(&beneath));
                    if !holds && !directories.contains(path) {
                        let path = on_root[path.as_str()].clone();
                        let mode = PermissionPolicy::Inherit;
                        target.call(op::CreateDirs { path, mode }).await??;
                    }
                    continue;
                }
            };
            if unchanged.contains(path) {
                continue;
            }
            let source = host.join(path);
            let opened = skyhook_worker::fs::open_regular(&source, u64::MAX).await;
            let opened = opened.map_err(|error| {
                Failure::at(Operation::Read, Subject::path(text(&source)), error)
            })?;
            let write = op::Write {
                path: on_root[path.as_str()].clone(),
                content: op::Content::Streamed(Input::new(opened.into_async())),
                mode,
                expected: None,
            };
            target.run(write).await?.end().await??;
        }
        Ok(copy)
    }
}

/// The directory of every session's copies of skills, in a root's user's Skyhook cache
/// directory.
const SKILLS: &str = "skills";

/// The entries of the directory `directory` on `target`: none where there is none.
async fn listing(
    target: &ExecutionTarget,
    directory: &TargetPath,
) -> Result<impl Iterator<Item = Entry>, ToolError> {
    match files::list(target, directory).await? {
        Ok(entries) => Ok(entries.into_iter()),
        Err(failure) if files::absent(&failure) => Ok(Vec::new().into_iter()),
        Err(failure) => Err(failure.into()),
    }
}

/// Whether `entry` of the directory `parent` on `target`, at `path`, is a directory; one
/// that is anything else, a link included, is removed. A process of the same user may
/// still put a link there between this look and a later use of the path.
async fn directory_or_nothing(
    target: &ExecutionTarget,
    parent: &TargetPath,
    entry: &str,
    path: &TargetPath,
) -> Result<bool, ToolError> {
    let listed = (listing(target, parent).await?).find(|listed| listed.name == entry);
    match listed.map(|listed| listed.kind) {
        Some(EntryKind::Directory) => Ok(true),
        Some(_) => {
            remove(target, path.clone()).await?;
            Ok(false)
        }
        None => Ok(false),
    }
}

/// Remove the entry at `path` on `target`, a tree whole and a link itself, if it is
/// still there.
async fn remove(target: &ExecutionTarget, path: TargetPath) -> Result<(), ToolError> {
    let recursive = true;
    match target.call(op::Remove { path, recursive }).await? {
        Err(failure) if !files::absent(&failure) => Err(failure.into()),
        _ => Ok(()),
    }
}

/// What an entry of a skill's directory is to the host that holds it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Node {
    Directory,
    /// A regular file, with its permission bits, which a Windows file has none of, its
    /// bytes, and which file it is when.
    File(Option<Mode>, u64, Stamp),
}

/// Which file an entry is, and when it last changed: a file a staged write replaces is
/// another, and one changed in place has changed since.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stamp {
    file: u64,
    modified: i128,
}

impl Stamp {
    pub fn of(metadata: &std::fs::Metadata) -> Self {
        #[cfg(unix)]
        let file = std::os::unix::fs::MetadataExt::ino(metadata);
        #[cfg(not(unix))]
        let file = 0;
        let modified = (metadata.modified().ok())
            .and_then(|modified| modified.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |since| since.as_nanos() as i128);
        Self { file, modified }
    }

    /// What the file is now, of `bytes` bytes, which a later change of it is not.
    pub fn revision(self, bytes: u64) -> Revision {
        let Self { file, modified } = self;
        Revision::new(format!("{file:x}-{bytes:x}-{modified:x}"))
    }
}

/// What the skill's directory `directory` holds on this machine, by each entry's path
/// from there with `/` between its names: its directories and regular files. A link is
/// never followed and no part of a skill, nor is any other entry, so a copy of the skill
/// and a listing of its files hold neither. An entry gone by the time it is read, as one
/// a change made meanwhile removed, is held as it now is: not at all.
pub fn held(directory: &Path) -> Result<BTreeMap<String, Node>, Failure> {
    let mut held = BTreeMap::new();
    let mut pending = vec![(directory.to_owned(), String::new())];
    while let Some((listed, relative)) = pending.pop() {
        let failed = |error| {
            Failure::at(
                Operation::ReadDirectory,
                Subject::path(text(&listed)),
                error,
            )
        };
        let entries = match std::fs::read_dir(&listed) {
            Err(error) if !relative.is_empty() && error.kind() == io::ErrorKind::NotFound => {
                continue;
            }
            entries => entries.map_err(failed)?,
        };
        for entry in entries {
            let entry = entry.map_err(failed)?;
            let native = entry.path();
            let inspecting = |error| {
                Failure::at(
                    Operation::Inspect,
                    Subject::DirectoryEntry(text(&native)),
                    error,
                )
            };
            let name = entry.file_name().into_string().map_err(|_| {
                let unnamed = "a skill's copy cannot name this entry on another machine";
                inspecting(io::Error::new(io::ErrorKind::InvalidInput, unnamed))
            })?;
            let path = joined(&relative, &name);
            let metadata = match entry.metadata() {
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                metadata => metadata.map_err(inspecting)?,
            };
            match FileKind::from(metadata.file_type()) {
                FileKind::Directory => {
                    pending.push((native, path.clone()));
                    held.insert(path, Node::Directory);
                }
                FileKind::File => {
                    let file = Node::File(mode(&metadata), metadata.len(), Stamp::of(&metadata));
                    held.insert(path, file);
                }
                FileKind::Symlink | FileKind::Other => {}
            }
        }
    }
    Ok(held)
}

fn mode(metadata: &std::fs::Metadata) -> Option<Mode> {
    #[cfg(unix)]
    let bits = Some(std::os::unix::fs::PermissionsExt::mode(&metadata.permissions()) & 0o777);
    #[cfg(not(unix))]
    let bits = {
        let _ = metadata;
        None
    };
    bits.map(|bits| Mode::try_from(bits).expect("masked to the permission bits"))
}

/// The first of `held`'s entries, or the skill's own directory `name` (an empty path),
/// that a filesystem of `os` cannot keep as a plain entry of its own beside the copies of
/// `beside`, and why. A Linux filesystem keeps every name and tells names of different
/// case apart; on Windows names are refused as Windows refuses them, and as its
/// filesystems ignore case, as [folded](folded).
fn unkeepable<'a>(
    os: Os,
    name: &str,
    beside: impl IntoIterator<Item = &'a str>,
    held: &BTreeMap<String, Node>,
) -> Option<(String, Unkeepable)> {
    if os == Os::Linux {
        return None;
    }
    if let Some(why) = windows(name) {
        return Some((String::new(), why));
    }
    let (mut beside, own) = (beside.into_iter(), folded(name));
    if let Some(other) = beside.find(|other| *other != name && folded(other) == own) {
        return Some((String::new(), Unkeepable::Case(other.to_owned())));
    }
    let mut seen = HashMap::new();
    for path in held.keys() {
        let (parent, entry) = path.rsplit_once('/').unwrap_or(("", path));
        if let Some(why) = windows(entry) {
            return Some((path.clone(), why));
        }
        if let Some(other) = seen.insert((parent, folded(entry)), entry) {
            return Some((path.clone(), Unkeepable::Case(other.to_owned())));
        }
    }
    None
}

/// `name` as Windows compares names, or coarser: each character by the uppercase of its
/// lowercase, where each is one character. Windows upcases each UTF-16 unit one for one, by
/// its volume's table of Unicode's mappings, so names it takes for one are one here too;
/// some it tells apart are one here, and are refused rather than written over one another.
fn folded(name: &str) -> String {
    fn one(character: char, mut mapped: impl Iterator<Item = char>) -> char {
        match (mapped.next(), mapped.next()) {
            (Some(one), None) => one,
            _ => character,
        }
    }
    let fold = |character: char| {
        let lower = one(character, character.to_lowercase());
        one(lower, lower.to_uppercase())
    };
    name.chars().map(fold).collect()
}

/// Why Windows refuses `name` as a file's, if it does.
fn windows(name: &str) -> Option<Unkeepable> {
    let refused = |character: &char| "<>:\"|?*\\".contains(*character) || *character < ' ';
    if let Some(character) = name.chars().find(refused) {
        return Some(Unkeepable::Character(character));
    }
    if name.ends_with(['.', ' ']) {
        return Some(Unkeepable::Trailing);
    }
    let stem = name
        .split('.')
        .next()
        .unwrap_or(name)
        .trim_end()
        .to_uppercase();
    let numbered = |device| {
        (stem.strip_prefix(device)).is_some_and(|number| {
            let mut digits = number.chars();
            (digits.next()).is_some_and(|digit| "123456789¹²³".contains(digit))
                && digits.next().is_none()
        })
    };
    let reserved = matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    );
    (reserved || numbered("COM") || numbered("LPT")).then_some(Unkeepable::Reserved)
}

fn joined(relative: &str, name: &str) -> String {
    match relative.is_empty() {
        true => name.to_owned(),
        false => format!("{relative}/{name}"),
    }
}

fn spelled(sought: Vec<files::Sought>) -> Vec<TargetPath> {
    sought.into_iter().map(|sought| sought.spelled).collect()
}

fn text(path: &Path) -> TargetPath {
    TargetPath::new(path.to_string_lossy())
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;
    use std::sync::Arc;

    use serde_json::json;

    use super::*;
    use crate::remote::tests::ServingConnector;
    use crate::target::TargetRouter;
    use crate::tests::{TestRuntime, bounded};
    use crate::tool::{ToolRegistryBuilder, executor::ToolExecutor};

    /// A root another machine might serve, in `served`, with `cache` as its user's
    /// Skyhook cache directory, and the host's own directory of skills, which is
    /// elsewhere.
    struct Fixture {
        _scratch: tempfile::TempDir,
        served: PathBuf,
        cache: PathBuf,
        host: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let scratch = tempfile::tempdir().unwrap();
            let base = std::fs::canonicalize(scratch.path()).unwrap();
            let (served, cache, host) =
                (base.join("served"), base.join("cache"), base.join("host"));
            std::fs::create_dir_all(&served).unwrap();
            Self {
                _scratch: scratch,
                served,
                cache,
                host,
            }
        }

        /// What serves the root, with `cache` as its user's cache directory if any.
        fn connector(&self, cache: Option<&Path>) -> Arc<ServingConnector> {
            ServingConnector::configured(
                &self.served,
                Default::default(),
                cache.map(Path::to_owned),
            )
        }

        /// The skill `name` the host keeps, holding `files`.
        fn skill(&self, name: &str, files: &[(&str, &[u8])]) -> PathBuf {
            let skill = self.host.join(name);
            std::fs::create_dir_all(&skill).unwrap();
            std::fs::write(skill.join("SKILL.md"), format!("# {name}\n\nOn the host.")).unwrap();
            for (file, bytes) in files {
                let path = skill.join(file);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, bytes).unwrap();
            }
            skill
        }

        /// The `skill` and `write` tools of `runtime`'s session on the root `connector`
        /// serves, offered the skills the host keeps.
        async fn session(
            &self,
            runtime: &TestRuntime,
            connector: Arc<ServingConnector>,
        ) -> (ToolExecutor, TargetRouter) {
            let mut builder = ToolRegistryBuilder::default();
            crate::tool::target_tools::register(&mut builder).unwrap();
            let policy = Arc::new(crate::tool::policy::AllowAll);
            let router = TargetRouter::connected(&runtime.jobs, connector, policy);
            let skills = super::super::HostSkills::kept([self.host.clone()]).await;
            let (store, root) = (runtime.store.clone(), router.root_machine().clone());
            super::super::register(&mut builder, skills, store, root).unwrap();
            let facts = skyhook_worker::local::Local::new(self.served.clone()).facts();
            let executor =
                ToolExecutor::new(builder.build(), runtime.jobs.clone(), router.clone(), facts);
            (executor, router)
        }
    }

    /// The location a `skill` call for `name` reports, once it answered.
    async fn load(executor: &ToolExecutor, runtime: &TestRuntime, name: &str) -> PathBuf {
        let loaded = executor.run_host(&runtime.agent, "skill", json!({"name": name}));
        let loaded = bounded(loaded).await.unwrap().output.value;
        PathBuf::from(loaded["location"]["path"].as_str().unwrap())
    }

    fn mode(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    const BINARY: &[u8] = &[0, 159, 146, 150, 255, b'\n', 0];

    /// A skill the host holds is copied onto a root the host reaches through a
    /// connector, into the session's own directory of copies, byte for byte, with its
    /// empty directories and its host files' permission bits, and its location is the
    /// copy's, from which a following `write` takes its source on the root.
    #[tokio::test]
    async fn a_host_skill_is_copied_into_the_sessions_directory_and_sourced_there() {
        let runtime = TestRuntime::new().await;
        let fixture = Fixture::new();
        let skill = fixture.skill(
            "tools",
            &[("bin/run.sh", b"#!/bin/sh\n"), ("data.bin", BINARY)],
        );
        for (file, bits) in [("bin/run.sh", 0o755), ("data.bin", 0o640)] {
            let permissions = std::fs::Permissions::from_mode(bits);
            std::fs::set_permissions(skill.join(file), permissions).unwrap();
        }
        std::fs::create_dir_all(skill.join("empty/inner")).unwrap();
        let connector = fixture.connector(Some(&fixture.cache));
        let (executor, router) = fixture.session(&runtime, connector).await;
        let copy = load(&executor, &runtime, "tools").await;
        assert!(copy.join("empty/inner").is_dir());
        let session = fixture
            .cache
            .join("skills")
            .join(runtime.store.id().to_string());
        assert_eq!(copy, session.join("tools"));
        assert_eq!(mode(&session), 0o700);
        assert_eq!(std::fs::read(copy.join("data.bin")).unwrap(), BINARY);
        assert_eq!(
            std::fs::read(copy.join("SKILL.md")).unwrap(),
            std::fs::read(skill.join("SKILL.md")).unwrap()
        );
        assert_eq!(
            (mode(&copy.join("bin/run.sh")), mode(&copy.join("data.bin"))),
            (0o755, 0o640)
        );
        let source = copy.join("data.bin");
        let write = json!({"path": "copied.bin", "source": {"path": source.to_str().unwrap()}});
        bounded(executor.run_host(&runtime.agent, "write", write))
            .await
            .unwrap();
        assert_eq!(
            std::fs::read(fixture.served.join("copied.bin")).unwrap(),
            BINARY
        );
        router.shutdown().await;
    }

    /// A later call for the skill brings the copy in step with the host's as it is
    /// then: a changed and an added file are sent, a removed one and a link leave the
    /// copy, and nothing unchanged is sent again.
    #[tokio::test]
    async fn a_later_call_brings_the_copy_in_step_sending_only_what_changed() {
        let runtime = TestRuntime::new().await;
        let fixture = Fixture::new();
        let files: [(&str, &[u8]); 3] = [
            ("same.bin", BINARY),
            ("changed.txt", b"before"),
            ("removed.txt", b"gone"),
        ];
        let skill = fixture.skill("tools", &files);
        let connector = fixture.connector(Some(&fixture.cache));
        let (executor, router) = fixture.session(&runtime, connector.clone()).await;
        let copy = load(&executor, &runtime, "tools").await;
        std::fs::write(skill.join("changed.txt"), "after").unwrap();
        std::fs::create_dir(skill.join("nested")).unwrap();
        std::fs::write(skill.join("nested/added.txt"), "added").unwrap();
        std::fs::remove_file(skill.join("removed.txt")).unwrap();
        std::os::unix::fs::symlink(&fixture.served, copy.join("planted")).unwrap();
        connector.served();
        assert_eq!(load(&executor, &runtime, "tools").await, copy);
        let served = connector.served();
        let count = |name: &str| served.iter().filter(|served| *served == name).count();
        assert_eq!((count("Write"), count("Remove")), (2, 2));
        assert_eq!(std::fs::read(copy.join("changed.txt")).unwrap(), b"after");
        assert_eq!(
            std::fs::read(copy.join("nested/added.txt")).unwrap(),
            b"added"
        );
        assert_eq!(std::fs::read(copy.join("same.bin")).unwrap(), BINARY);
        assert!(!copy.join("removed.txt").exists());
        assert!(std::fs::symlink_metadata(copy.join("planted")).is_err());
        assert!(fixture.served.exists());
        router.shutdown().await;
    }

    /// A link planted where the session's directory of copies goes is removed, never
    /// followed: what it leads to is left as it was, and the copy is made in the cache.
    #[tokio::test]
    async fn a_link_at_the_sessions_directory_is_removed_not_followed() {
        let runtime = TestRuntime::new().await;
        let fixture = Fixture::new();
        fixture.skill("tools", &[("a.txt", b"a")]);
        let outside = fixture.served.join("precious");
        std::fs::create_dir_all(outside.join("tools")).unwrap();
        std::fs::write(outside.join("tools/keep.txt"), "mine").unwrap();
        let skills = fixture.cache.join("skills");
        std::fs::create_dir_all(&skills).unwrap();
        let session = skills.join(runtime.store.id().to_string());
        std::os::unix::fs::symlink(&outside, &session).unwrap();
        let connector = fixture.connector(Some(&fixture.cache));
        let (executor, router) = fixture.session(&runtime, connector).await;
        let copy = load(&executor, &runtime, "tools").await;
        assert_eq!(copy, session.join("tools"));
        assert!(std::fs::symlink_metadata(&session).unwrap().is_dir());
        assert_eq!(std::fs::read(copy.join("a.txt")).unwrap(), b"a");
        let left = std::fs::read_dir(outside.join("tools")).unwrap();
        let left = Vec::from_iter(left.map(|entry| entry.unwrap().file_name()));
        assert_eq!(left, ["keep.txt"]);
        router.shutdown().await;
    }

    /// A session's directory of copies that others can use is refused, as spill refuses
    /// its own, on every call and before anything in it is read or written.
    #[tokio::test]
    async fn a_shared_sessions_directory_is_refused_before_its_copy_is_used() {
        let runtime = TestRuntime::new().await;
        let fixture = Fixture::new();
        fixture.skill("tools", &[("a.txt", b"a")]);
        let connector = fixture.connector(Some(&fixture.cache));
        let (executor, router) = fixture.session(&runtime, connector.clone()).await;
        let copy = load(&executor, &runtime, "tools").await;
        let session = copy.parent().unwrap();
        std::fs::set_permissions(session, std::fs::Permissions::from_mode(0o777)).unwrap();
        let spill = skyhook_worker::fs::private_directory(session);
        assert!(matches!(spill, Err(skyhook_worker::fs::Unprivate::Shared)));
        connector.served();
        let loaded = executor.run_host(&runtime.agent, "skill", json!({"name": "tools"}));
        let error = bounded(loaded).await.unwrap_err().to_string();
        assert!(
            error.contains("not a directory only its user can use"),
            "{error}"
        );
        let served = connector.served();
        assert_eq!(served.last().map(String::as_str), Some("CreateDirs"));
        router.shutdown().await;
    }

    /// A copy that cannot be made fails the call with why, and reports no location.
    #[tokio::test]
    async fn a_copy_that_cannot_be_made_fails_the_call() {
        let runtime = TestRuntime::new().await;
        let fixture = Fixture::new();
        fixture.skill("tools", &[]);
        let (executor, router) = fixture.session(&runtime, fixture.connector(None)).await;
        let loaded = executor.run_host(&runtime.agent, "skill", json!({"name": "tools"}));
        let error = bounded(loaded).await.unwrap_err().to_string();
        assert!(
            error.contains("this user has no cache directory"),
            "{error}"
        );
        router.shutdown().await;
    }

    /// A Windows root cannot keep a device's name, a name ending in a dot or a space, a
    /// character Windows refuses, or two entries of a directory that differ only by
    /// case as Windows has it (both sigmas upcase to one), a file and a directory alike,
    /// and two skills' copies among them; what it can
    /// keep, and every name on Linux, passes.
    #[test]
    fn a_windows_root_finds_the_names_it_cannot_keep() {
        let tree = |entries: &[(&str, Node)]| -> BTreeMap<String, Node> {
            (entries.iter())
                .map(|(path, node)| ((*path).to_owned(), *node))
                .collect()
        };
        let text = Node::File(None, 0, Stamp::default());
        let kept = tree(&[
            ("docs", Node::Directory),
            ("docs/readme.md", text),
            ("README.md", text),
            ("console.txt", text),
            ("com10", text),
        ]);
        let offered = ["Tools", "other", "tools"];
        assert_eq!(unkeepable(Os::Windows, "other", offered, &kept), None);
        let refused = [
            ("con", tree(&[]), "", Unkeepable::Reserved),
            ("Tools", tree(&[]), "", Unkeepable::Case("tools".into())),
            ("tools", tree(&[]), "", Unkeepable::Case("Tools".into())),
            (
                "other",
                tree(&[("LPT1.txt", text)]),
                "LPT1.txt",
                Unkeepable::Reserved,
            ),
            (
                "other",
                tree(&[("notes.", text)]),
                "notes.",
                Unkeepable::Trailing,
            ),
            (
                "other",
                tree(&[("a:b", text)]),
                "a:b",
                Unkeepable::Character(':'),
            ),
            (
                "other",
                tree(&[("a\\b", text)]),
                "a\\b",
                Unkeepable::Character('\\'),
            ),
            (
                "other",
                tree(&[("Docs", Node::Directory), ("docs", text)]),
                "docs",
                Unkeepable::Case("Docs".into()),
            ),
            (
                "other",
                tree(&[("\u{3c2}.txt", text), ("\u{3c3}.txt", text)]),
                "\u{3c3}.txt",
                Unkeepable::Case("\u{3c2}.txt".into()),
            ),
        ];
        for (skill, tree, entry, why) in refused {
            let found = unkeepable(Os::Windows, skill, offered, &tree);
            assert_eq!(found, Some((entry.to_owned(), why)));
            assert_eq!(unkeepable(Os::Linux, skill, offered, &tree), None);
        }
    }
}
