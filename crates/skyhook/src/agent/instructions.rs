//! The instructions agents are given: the system's and the user's, which the session's
//! host supplies, and the workspace's file, which the session reads through its root. A
//! file is found and read on the machine that keeps it, with the operations tools run
//! there.

use crate::target::files;
use crate::tool::ToolError;
use skyhook_base::{
    failure::{Failure, Fault, Operation, Subject},
    files::ReadFrom,
    limits::MAX_TEXT_BYTES,
    path::TargetPath,
};
use skyhook_worker::op::FsError;
use skyhook_worker::target::Target;
use std::path::PathBuf;

/// What an instruction file is named, most preferred first: a directory's is the first
/// of these that exists there.
const NAMES: [&str; 4] = ["AGENTS.md", "agents.md", "Agents.md", "AGENTS.MD"];

/// The instructions a session's host gives its agents, with a warning for each file it
/// passed over: the system's, where the host serves many users and keeps instructions
/// for them all, then the user's own. None by default.
#[derive(Clone, Default)]
pub struct HostInstructions {
    system: Option<String>,
    user: Option<String>,
    warnings: Vec<String>,
}

/// A directory's instruction file: its text, or the warning for one that is too large
/// or not a regular file, which is passed over.
enum Discovered {
    Loaded(String),
    Skipped(String),
}

/// The instruction file of `directory` on `machine`, found and read there. Any failure
/// but an unusable file fails the read: no other spelling is tried.
async fn read<T: Target>(
    machine: &T,
    directory: &TargetPath,
) -> Result<Option<Discovered>, ToolError>
where
    ToolError: From<T::Unreachable>,
{
    for candidate in files::resolve(machine, directory, NAMES).await? {
        let file = match candidate.found {
            Ok(file) => file,
            Err(failure) if files::absent(&failure) => continue,
            Err(failure) => return Err(failure.into()),
        };
        let unusable = match files::read_regular(
            machine,
            &file.path,
            ReadFrom::Start,
            MAX_TEXT_BYTES,
        )
        .await?
        {
            Ok(bytes) => {
                let text = String::from_utf8(bytes).map_err(|error| {
                    let subject = Subject::Path(candidate.spelled);
                    ToolError::failed(error.utf8_error()).operation(Operation::Deserialize, subject)
                })?;
                return Ok(Some(Discovered::Loaded(text)));
            }
            Err(Failure {
                fault: Fault::NotRegular,
                ..
            }) => FsError::NotRegular,
            Err(Failure {
                fault: Fault::TooLarge { limit },
                ..
            }) => FsError::TooLarge { limit },
            Err(failure) => return Err(failure.into()),
        };
        let path = candidate.spelled;
        return Ok(Some(Discovered::Skipped(format!(
            "AGENTS.md instruction file {path} skipped: {unusable}"
        ))));
    }
    Ok(None)
}

impl HostInstructions {
    /// Instructions the host keeps as text rather than in a file: the system's and the
    /// user's, where it keeps any.
    pub fn written(system: Option<String>, user: Option<String>) -> Self {
        Self {
            system,
            user,
            warnings: Vec::new(),
        }
    }

    /// The user's instruction file: that of the first of `directories` on this machine
    /// that holds one, most preferred first. A file that is too large or not a regular
    /// file is passed over with a warning; any other failure fails the load, naming every
    /// location that failed, unless a file loads elsewhere.
    pub async fn load(directories: &[PathBuf]) -> Result<Self, std::io::Error> {
        let mut found = Self::default();
        let mut failures = Vec::new();
        for directory in directories {
            let read = match files::here(directory).await {
                Ok(Some(machine)) => read(&machine, &machine.facts().authorization_root).await,
                Ok(None) => Ok(None),
                Err(error) => Err(error),
            };
            match read {
                Ok(Some(Discovered::Loaded(text))) => {
                    found.user = Some(text);
                    return Ok(found);
                }
                Ok(Some(Discovered::Skipped(warning))) => found.warnings.push(warning),
                Ok(None) => {}
                Err(error) => failures.push(error.to_string()),
            }
        }
        // Missing locations are harmless, but do not hide a failure at another location.
        match failures.is_empty() {
            true => Ok(found),
            false => Err(std::io::Error::other(failures.join("; "))),
        }
    }

    /// What agents working in `workspace` on `root` are given: these instructions, then
    /// the workspace's, each under its source unless one before it says the same; and a
    /// warning for each instruction file passed over.
    pub(super) async fn with_workspace<T: Target>(
        &self,
        root: &T,
        workspace: &TargetPath,
    ) -> Result<(Vec<String>, Vec<String>), ToolError>
    where
        ToolError: From<T::Unreachable>,
    {
        let mut warnings = self.warnings.clone();
        let workspace = match read(root, workspace).await? {
            Some(Discovered::Loaded(text)) => Some(text),
            Some(Discovered::Skipped(warning)) => {
                warnings.push(warning);
                None
            }
            None => None,
        };
        let sources = [
            ("system", self.system.as_ref()),
            ("user", self.user.as_ref()),
            ("workspace", workspace.as_ref()),
        ];
        let mut given: Vec<(&str, &String)> = Vec::new();
        for (source, text) in sources {
            if let Some(text) = text
                && given.iter().all(|(_, said)| *said != text)
            {
                given.push((source, text));
            }
        }
        let given = given
            .iter()
            .map(|(source, text)| format!("{source} AGENTS.md:\n{text}"));
        Ok((given.collect(), warnings))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::tests::*;
    use std::assert_matches;
    use std::path::Path;

    fn instruction_file(directory: &Path, name: &str, content: impl AsRef<[u8]>) {
        std::fs::create_dir_all(directory).unwrap();
        std::fs::write(directory.join(name), content).unwrap();
    }

    fn contains_path(error: &impl std::fmt::Display, path: PathBuf) -> bool {
        error.to_string().contains(&path.display().to_string())
    }

    /// What a session rooted in `workspace` gives its agents when its host looked for the
    /// user's instructions in `users`: the texts, then the warnings.
    async fn agent_instructions(
        workspace: &Path,
        users: &[PathBuf],
    ) -> Result<(Vec<String>, Vec<String>), ToolError> {
        let user = HostInstructions::load(users).await.unwrap();
        let root = skyhook_worker::local::Local::new(workspace.to_owned());
        let workspace = root.facts().authorization_root;
        user.with_workspace(&root, &workspace).await
    }

    #[tokio::test]
    async fn instructions_are_labeled_in_order_and_the_same_text_is_given_once() {
        // (files as (directory, name, content), user directories, expected)
        type Case<'a> = (
            &'a [(&'a str, &'a str, &'a str)],
            &'a [&'a str],
            &'a [&'a str],
        );
        let cases: &[Case] = &[
            // User then workspace; whitespace is preserved.
            (
                &[
                    ("user", "AGENTS.md", "user rules\n"),
                    ("workspace", "AGENTS.md", " \n\t"),
                ],
                &["user"],
                &[
                    "user AGENTS.md:\nuser rules\n",
                    "workspace AGENTS.md:\n \n\t",
                ],
            ),
            // An empty file selects its location and casing without fallback.
            (
                &[
                    ("user", "agents.md", "alternate"),
                    ("user", "AGENTS.md", ""),
                    ("fallback", "AGENTS.md", "fallback"),
                ],
                &["user", "fallback"],
                &["user AGENTS.md:\n"],
            ),
            (
                &[
                    ("workspace", "agents.md", "alternate"),
                    ("workspace", "AGENTS.md", ""),
                ],
                &[],
                &["workspace AGENTS.md:\n"],
            ),
            // A workspace file that says what the user's does is given once, whether or
            // not it is the same file.
            (
                &[("workspace", "AGENTS.md", "shared")],
                &["workspace"],
                &["user AGENTS.md:\nshared"],
            ),
            (
                &[
                    ("user", "AGENTS.md", "same text"),
                    ("workspace", "AGENTS.md", "same text"),
                ],
                &["user"],
                &["user AGENTS.md:\nsame text"],
            ),
            // The first user location holding a file wins; later ones are fallbacks.
            (
                &[
                    ("xdg", "AGENTS.md", "preferred"),
                    ("home", "AGENTS.md", "fallback"),
                ],
                &["xdg", "home"],
                &["user AGENTS.md:\npreferred"],
            ),
            (
                &[("home", "AGENTS.md", "fallback")],
                &["xdg", "home"],
                &["user AGENTS.md:\nfallback"],
            ),
        ];
        for (files, users, expected) in cases {
            let root = tempfile::tempdir().unwrap();
            let workspace = root.path().join("workspace");
            std::fs::create_dir_all(&workspace).unwrap();
            for (directory, name, content) in *files {
                instruction_file(&root.path().join(directory), name, content);
            }
            let users = users
                .iter()
                .map(|user| root.path().join(user))
                .collect::<Vec<_>>();
            let loaded = agent_instructions(&workspace, &users).await.unwrap();
            assert_eq!(
                loaded,
                (
                    expected.iter().map(|text| text.to_string()).collect(),
                    Vec::new()
                ),
                "{files:?}"
            );
        }
    }

    #[tokio::test]
    async fn casing_selects_first_existing_for_user_and_workspace() {
        for (index, name) in NAMES.iter().enumerate() {
            let root = tempfile::tempdir().unwrap();
            let instructions = root.path().join("instructions");
            let empty = root.path().join("empty");
            std::fs::create_dir(&empty).unwrap();
            // Create in reverse order so creation order cannot choose the winner.
            for candidate in NAMES[index..].iter().rev() {
                instruction_file(&instructions, candidate, candidate);
            }
            // A link to nothing is no file there, so no candidate.
            for candidate in &NAMES[..index] {
                std::os::unix::fs::symlink("missing", instructions.join(candidate)).unwrap();
            }
            let users = std::slice::from_ref(&instructions);
            let user = agent_instructions(&empty, users).await.unwrap();
            assert_eq!(user.0, vec![format!("user AGENTS.md:\n{name}")]);
            let workspace = agent_instructions(&instructions, &[]).await.unwrap();
            assert_eq!(workspace.0, vec![format!("workspace AGENTS.md:\n{name}")]);
        }
    }

    #[tokio::test]
    async fn a_broken_candidate_fails_its_location_without_trying_another_casing() {
        // ENOTDIR is a discovery error, unlike a missing candidate.
        for case in ["not-a-directory", "utf8"] {
            let root = tempfile::tempdir().unwrap();
            let (user, fallback) = (root.path().join("user"), root.path().join("fallback"));
            let broken = user.join("AGENTS.md");
            match case {
                "not-a-directory" => std::fs::write(&user, "a file").unwrap(),
                _ => {
                    instruction_file(&user, "AGENTS.md", [0xff]);
                    instruction_file(&user, "agents.md", "must not load");
                }
            }
            // Fatal for a workspace, and for users unless another location loads.
            let error = agent_instructions(&user, &[]).await.unwrap_err();
            assert!(contains_path(&error, broken.clone()), "{case}: {error}");
            let users = [user, root.path().join("missing"), fallback.clone()];
            let error = HostInstructions::load(&users).await.err().unwrap();
            assert!(contains_path(&error, broken.clone()), "{case}: {error}");
            // Every failing location is reported.
            instruction_file(&fallback, "Agents.md", [0xfe]);
            let error = HostInstructions::load(&users).await.err().unwrap();
            assert!(contains_path(&error, broken), "{case}: {error}");
            assert!(contains_path(&error, fallback.join("Agents.md")));
            instruction_file(&fallback, "AGENTS.md", "fallback");
            let loaded = HostInstructions::load(&users).await.unwrap();
            assert_eq!(loaded.user.unwrap(), "fallback", "{case}");
        }
    }

    /// An instruction file that is too large or not a regular file is skipped
    /// with a warning naming it, and the next user location still loads.
    #[tokio::test]
    async fn unusable_instruction_files_are_skipped_with_warnings() {
        for case in ["directory", "oversized"] {
            let root = tempfile::tempdir().unwrap();
            let (user, fallback) = (root.path().join("user"), root.path().join("fallback"));
            let skipped = user.join("AGENTS.md");
            match case {
                "directory" => std::fs::create_dir_all(&skipped).unwrap(),
                _ => instruction_file(&user, "AGENTS.md", vec![b'x'; MAX_TEXT_BYTES as usize + 1]),
            }
            instruction_file(&fallback, "AGENTS.md", "fallback");
            let (loaded, warnings) = agent_instructions(&user, &[user.clone(), fallback])
                .await
                .unwrap();
            assert_eq!(loaded, vec!["user AGENTS.md:\nfallback"], "{case}");
            assert_eq!(warnings.len(), 2, "{case}: {warnings:?}");
            assert!(
                warnings
                    .iter()
                    .all(|warning| warning.contains(&skipped.display().to_string())),
                "{case}: {warnings:?}"
            );
        }
    }

    /// A session reads its workspace's instruction file as it opens, through a link too:
    /// its agents are given it after the user's, and its host is told of a file passed
    /// over.
    #[tokio::test]
    async fn a_session_gives_its_agents_its_workspaces_instructions_after_the_users() {
        let root = tempfile::tempdir().unwrap();
        let (user, workspace) = (root.path().join("user"), root.path().join("workspace"));
        std::fs::create_dir_all(user.join("AGENTS.md")).unwrap();
        instruction_file(&root.path().join("fallback"), "AGENTS.md", "user rules");
        instruction_file(&workspace, "rules.md", "workspace rules");
        std::os::unix::fs::symlink("rules.md", workspace.join("agents.md")).unwrap();
        let users = [user, root.path().join("fallback")];
        let requests = Requests::default();
        let provider = scripted_provider(&requests, [answer("done")]);
        let sessions = root.path().join("sessions");
        let harness = Harness::new(HarnessConfig {
            instructions: HostInstructions::load(&users).await.unwrap(),
            ..test_config(&workspace, &sessions, provider, false)
        });
        let harness = harness.await.unwrap();
        let session = open_session(&harness).await;
        assert_matches!(&session.store().observe().snapshot.warnings[..], [warning] if warning.contains("skipped"));
        session.prompt("go").await.unwrap();
        let system = requests.lock().unwrap()[0].system[0].text.clone();
        let given = [
            "user AGENTS.md:\nuser rules",
            "workspace AGENTS.md:\nworkspace rules",
        ];
        let [user, workspace] = given.map(|text| system.find(text));
        assert!(user.is_some() && user < workspace, "{system}");
        shutdown_session(session).await;
    }
}
