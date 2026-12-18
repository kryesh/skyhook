//! Configured credentials: written literally, read from the environment or a private
//! file, or printed by a command, on the machine that uses them.

use std::{fmt, path::Path, process::Stdio};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use tokio::io::AsyncReadExt as _;
use zeroize::Zeroizing;

use crate::{
    op::FsError,
    process::{CommandLine, InvalidCommand, Shell},
};
use skyhook_base::{
    decode::{
        self, Context, Decode, Node, Reach, SecretSource, Shape, SourceChoice, Sources, one_of,
    },
    enums::NamedEnum,
    host::Platform,
    path::TargetPath,
};

#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows::check_private;

/// A value read from its source, erased from memory when dropped.
pub type Secret = Zeroizing<String>;

/// Credentials should be small; cap even unsuccessful or never-ending output.
const MAX_COMMAND_OUTPUT: usize = 64 * 1024;
const MAX_FILE_BYTES: u64 = 4096;

// A configured credential and where it is read from. Its serde spelling of the sources is
// `SecretSource`'s, which the tests below hold it to.
#[derive(Clone, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Credential {
    /// Environment variable holding the value
    Env(String),
    /// Command printing the value; text runs with the origin's shell
    Command(CommandLine),
    /// Private file (readable only by the origin's user) holding the value; ~/ is the home directory
    File(TargetPath),
    /// The value itself
    #[serde(untagged)]
    Literal(String),
}

/// What a credential is: its value itself, or read from a source, as `SecretSource` spells
/// it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CredentialKind {
    Literal,
    Source(SecretSource),
}

impl NamedEnum for CredentialKind {
    const ALL: &'static [Self] = &[
        Self::Literal,
        Self::Source(SecretSource::ALL[0]),
        Self::Source(SecretSource::ALL[1]),
        Self::Source(SecretSource::ALL[2]),
    ];
    const NAMES: &'static [&'static str] = &[
        "literal",
        SecretSource::NAMES[0],
        SecretSource::NAMES[1],
        SecretSource::NAMES[2],
    ];

    fn as_str(self) -> &'static str {
        match self {
            Self::Literal => Self::NAMES[0],
            Self::Source(source) => source.as_str(),
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value == Self::NAMES[0] {
            true => Some(Self::Literal),
            false => SecretSource::parse(value).map(Self::Source),
        }
    }
}

/// A string is the value itself; a mapping names exactly one source, each refusal
/// where it is written.
impl Decode for Credential {
    fn decode(node: &Node, cx: &mut Context) -> Option<Self> {
        if let Some(text) = node.as_str() {
            return Some(Self::Literal(text.to_owned()));
        }
        let names = SecretSource::NAMES;
        if node.as_map().is_none() {
            let expected = one_of(names);
            cx.expected(
                node,
                &format!("a literal string or a mapping with one of {expected}"),
            );
            return None;
        }
        decode::variant(
            node,
            cx,
            names,
            |key, value, cx| match SecretSource::parse(key)? {
                // The document's author may not have the process that reads it consult
                // its environment, its files or its commands.
                _ if cx.reach(value) == Reach::Document => {
                    let message = format!("only a literal value is admitted here, not `{key}`");
                    cx.error(value, message);
                    None
                }
                SecretSource::Env => String::decode(value, cx).map(Self::Env),
                SecretSource::Command => CommandLine::decode(value, cx).map(Self::Command),
                SecretSource::File => TargetPath::decode(value, cx).map(Self::File),
            },
        )
    }

    /// A document that may not have the process consult anything for it writes only
    /// the value itself.
    fn describe(reach: Reach) -> Shape {
        let source = |source: SecretSource| match source {
            SecretSource::Env => SourceChoice::new(source, "Environment variable", Shape::Text),
            SecretSource::Command => {
                SourceChoice::new(source, "Command", CommandLine::describe(reach))
            }
            SecretSource::File => SourceChoice::new(source, "File", TargetPath::describe(reach)),
        };
        Shape::Secret(match reach {
            Reach::Process => Sources::Any(SecretSource::ALL.iter().copied().map(source).collect()),
            Reach::Document => Sources::None,
        })
    }
}

/// A literal may be a secret and a command may name one's location; only the kind
/// of source, the variable's name or the file's path is shown.
impl fmt::Debug for Credential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Literal(_) => f.write_str("Literal(..)"),
            Self::Env(name) => f.debug_struct("Env").field("name", name).finish(),
            Self::Command(_) => f.write_str("Command(..)"),
            Self::File(path) => f.debug_struct("File").field("path", path).finish(),
        }
    }
}

/// Why a configured credential was refused before it is read.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error, serde::Deserialize, serde::Serialize)]
pub enum SourceProblem {
    #[error("must not be blank")]
    Blank,
    #[error("env must name a nonempty environment variable")]
    InvalidEnvName,
    #[error(transparent)]
    Command(#[from] InvalidCommand),
    #[error("file must be an absolute path or start with ~/")]
    RelativeFile,
}

/// Why a credential could not be had. Never carries the value or where it is read from:
/// no variable's name, command's text or output, or file's path or contents. Every
/// failure says only that the credential could not be read.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error, serde::Deserialize, serde::Serialize)]
#[error("its credential could not be read")]
pub enum ResolveError {
    Refused(#[from] SourceProblem),
    NotSet,
    Command(CommandProblem),
    File(FileProblem),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub enum CommandProblem {
    NotRun,
    Failed,
    TooLarge,
    Text(TextProblem),
}

impl From<TextProblem> for CommandProblem {
    fn from(problem: TextProblem) -> Self {
        Self::Text(problem)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error, serde::Deserialize, serde::Serialize)]
pub enum FileProblem {
    #[error("starts with ~/, but there is no home directory")]
    NoHome,
    #[error("{}", file_failure(.0))]
    File(#[from] FsError),
    #[error("not owned by you")]
    NotOwned,
    #[error("accessible to other users; restrict it with chmod 600")]
    Shared,
    #[error("owned by {0}, not by you, SYSTEM or Administrators")]
    ForeignOwner(Sid),
    #[error("grants access to {0}; allow only you, SYSTEM and Administrators")]
    Granted(Sid),
    #[error(
        "has an access entry of type {0} that cannot be checked; allow only you, SYSTEM and Administrators"
    )]
    Unchecked(u8),
    #[error(transparent)]
    Text(#[from] TextProblem),
}

/// A credential file's own failure: its size against the credential limit, and an OS
/// error by its kind alone.
fn file_failure(error: &FsError) -> String {
    match error {
        FsError::TooLarge { .. } => format!("exceeds the {MAX_FILE_BYTES}-byte limit"),
        FsError::Os(error) => format!("could not be read: {}", error.kind.io()),
        error @ (FsError::NotRegular | FsError::Live(_)) => error.to_string(),
    }
}

/// A Windows security identifier in its text form, such as `S-1-5-32-545`.
#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub struct Sid(pub String);

impl fmt::Display for Sid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Why printed or stored text holds no value.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, thiserror::Error, serde::Deserialize, serde::Serialize,
)]
pub enum TextProblem {
    #[error("output was not valid UTF-8")]
    NotUtf8,
    #[error("output was empty")]
    Empty,
}

impl Credential {
    /// Check the credential's own form, which holds wherever it is read, or nowhere: a
    /// literal is not blank, a variable's name is a name, a command names a program.
    pub fn check(&self) -> Result<(), SourceProblem> {
        match self {
            Self::Literal(value) if value.trim().is_empty() => Err(SourceProblem::Blank),
            Self::Env(name) if name.trim().is_empty() || name.contains(['=', '\0']) => {
                Err(SourceProblem::InvalidEnvName)
            }
            Self::Command(command) => command.program().map(drop).map_err(Into::into),
            _ => Ok(()),
        }
    }

    /// Check the credential as configured, to be read on this machine, by its rules,
    /// without reading the environment, running a command or opening a file. Every read
    /// is admitted so first: no credential is read by another machine's rules.
    fn admit(&self) -> Result<(), SourceProblem> {
        self.check()?;
        let reader = Platform::current().os;
        match self {
            Self::File(file)
                if !file.is_absolute(reader) && file.home_relative(reader).is_none() =>
            {
                Err(SourceProblem::RelativeFile)
            }
            _ => Ok(()),
        }
    }

    pub fn kind(&self) -> CredentialKind {
        match self {
            Self::Literal(_) => CredentialKind::Literal,
            Self::Env(_) => CredentialKind::Source(SecretSource::Env),
            Self::Command(_) => CredentialKind::Source(SecretSource::Command),
            Self::File(_) => CredentialKind::Source(SecretSource::File),
        }
    }

    /// A literal's text.
    pub fn literal(&self) -> Option<&str> {
        match self {
            Self::Literal(value) => Some(value),
            Self::Env(_) | Self::Command(_) | Self::File(_) => None,
        }
    }

    /// The credential as a table's columns hold it: its kind, the text of a literal, a
    /// variable or shell text, a file's path, and a program's argument vector.
    pub fn parts(&self) -> (CredentialKind, Option<&str>, Option<&TargetPath>, &[String]) {
        let (text, file, argv) = match self {
            Self::Literal(text) | Self::Env(text) | Self::Command(CommandLine::Shell(text)) => {
                (Some(text.as_str()), None, &[][..])
            }
            Self::Command(CommandLine::Argv(argv)) => (None, None, &argv[..]),
            Self::File(path) => (None, Some(path), &[][..]),
        };
        (self.kind(), text, file, argv)
    }

    /// The credential whose [`Self::parts`] these are; none when they describe none.
    pub fn from_parts(
        kind: CredentialKind,
        text: Option<String>,
        file: Option<TargetPath>,
        argv: Vec<String>,
    ) -> Option<Self> {
        Some(match (kind, text, file, argv.is_empty()) {
            (CredentialKind::Literal, Some(value), None, true) => Self::Literal(value),
            (CredentialKind::Source(SecretSource::Env), Some(name), None, true) => Self::Env(name),
            (CredentialKind::Source(SecretSource::Command), Some(text), None, true) => {
                Self::Command(CommandLine::Shell(text))
            }
            (CredentialKind::Source(SecretSource::Command), None, None, _) => {
                Self::Command(CommandLine::Argv(argv))
            }
            (CredentialKind::Source(SecretSource::File), None, Some(path), true) => {
                Self::File(path)
            }
            _ => return None,
        })
    }

    /// The value, when reading it starts no process and opens no file: a literal's
    /// or an environment variable's. Others are read by [`Self::resolve`] alone.
    pub fn read_now(&self) -> Option<Result<Secret, ResolveError>> {
        if let Err(refused) = self.admit() {
            return Some(Err(refused.into()));
        }
        match self {
            Self::Literal(value) => Some(Ok(Zeroizing::new(value.clone()))),
            Self::Env(name) => Some(match std::env::var(name) {
                Ok(value) if !value.is_empty() => Ok(Zeroizing::new(value)),
                _ => Err(ResolveError::NotSet),
            }),
            Self::Command(_) | Self::File(_) => None,
        }
    }

    /// The value, read now, once this machine admits it.
    pub async fn resolve(&self) -> Result<Secret, ResolveError> {
        self.admit()?;
        match self {
            Self::Command(command) => run(command).await.map_err(ResolveError::Command),
            Self::File(file) => read_file(file).await.map_err(ResolveError::File),
            Self::Literal(_) | Self::Env(_) => self.read_now().expect("read without waiting"),
        }
    }
}

/// Stdout of a successful run. Stdin is closed and stderr discarded.
async fn run(command: &CommandLine) -> Result<Secret, CommandProblem> {
    let program = command.program().map_err(|_| CommandProblem::NotRun)?;
    let mut command = program.command(Shell::Plain);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let mut child = crate::process::spawn(&mut command).map_err(|_| CommandProblem::NotRun)?;
    let stdout = child.stdout.take().ok_or(CommandProblem::NotRun)?;
    let mut bytes = Zeroizing::new(Vec::new());
    stdout
        .take((MAX_COMMAND_OUTPUT + 1) as u64)
        .read_to_end(&mut bytes)
        .await
        .map_err(|_| CommandProblem::NotRun)?;
    if bytes.len() > MAX_COMMAND_OUTPUT {
        return Err(CommandProblem::TooLarge);
    }
    if !child
        .wait()
        .await
        .map_err(|_| CommandProblem::NotRun)?
        .success()
    {
        return Err(CommandProblem::Failed);
    }
    Ok(value(&bytes)?)
}

/// A private file's contents.
async fn read_file(path: &TargetPath) -> Result<Secret, FileProblem> {
    let path = crate::fs::expand_home(path).ok_or(FileProblem::NoHome)?;
    Ok(value(&private_file(&path).await?)?)
}

/// The bytes of the private file at `path`, which holds no more than a credential
/// does. A file other users could read or replace is refused.
pub async fn private_file(path: &Path) -> Result<Zeroizing<Vec<u8>>, FileProblem> {
    #[cfg(unix)]
    // SAFETY: geteuid has no preconditions and does not mutate process state.
    return private_file_of(path, unsafe { libc::geteuid() }).await;
    #[cfg(windows)]
    {
        let file = crate::fs::open_regular(path, MAX_FILE_BYTES).await?;
        check_private(&file)?;
        let bytes = crate::fs::read_to_limit(file, MAX_FILE_BYTES).await?;
        Ok(Zeroizing::new(bytes))
    }
}

/// [`private_file`], private to the user `owner` rather than to this process's: read by
/// root for another user, a file that user does not own is refused.
#[cfg(unix)]
pub async fn private_file_of(path: &Path, owner: u32) -> Result<Zeroizing<Vec<u8>>, FileProblem> {
    let file = crate::fs::open_regular(path, MAX_FILE_BYTES).await?;
    check_private(&file, owner)?;
    let bytes = crate::fs::read_to_limit(file, MAX_FILE_BYTES).await?;
    Ok(Zeroizing::new(bytes))
}

/// Like OpenSSH for private keys, refuse a file that is not `owner`'s, or that other
/// users could read or replace.
#[cfg(unix)]
fn check_private(file: &std::fs::File, owner: u32) -> Result<(), FileProblem> {
    use std::os::unix::fs::MetadataExt as _;
    let metadata = file
        .metadata()
        .map_err(|error| FileProblem::File(error.into()))?;
    if metadata.uid() != owner {
        return Err(FileProblem::NotOwned);
    }
    if metadata.mode() & 0o077 != 0 {
        return Err(FileProblem::Shared);
    }
    Ok(())
}

/// Produced text without one trailing line ending, which must leave more than
/// whitespace.
fn value(bytes: &[u8]) -> Result<Secret, TextProblem> {
    let text = std::str::from_utf8(bytes).map_err(|_| TextProblem::NotUtf8)?;
    let text = text.strip_suffix('\n').unwrap_or(text);
    match text.strip_suffix('\r').unwrap_or(text) {
        text if text.trim().is_empty() => Err(TextProblem::Empty),
        text => Ok(Zeroizing::new(text.to_owned())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A credential parses as one named source or a literal. What this machine does not
    /// admit is refused when it is read, before anything is read: a relative file is
    /// never looked up from the reader's working directory.
    #[tokio::test]
    async fn credentials_parse_one_named_source_or_a_literal() {
        let shell = CommandLine::Shell("pass show x".into());
        let argv = CommandLine::Argv(vec!["pass".into(), "show".into(), "x".into()]);
        for (text, expected) in [
            (r#""plain""#, Credential::Literal("plain".into())),
            (r#"{"env": "KEY"}"#, Credential::Env("KEY".into())),
            (r#"{"command": "pass show x"}"#, Credential::Command(shell)),
            (
                r#"{"command": ["pass", "show", "x"]}"#,
                Credential::Command(argv),
            ),
            (r#"{"file": "~/pw"}"#, Credential::File("~/pw".into())),
        ] {
            let parsed = serde_json::from_str::<Credential>(text).unwrap();
            assert_eq!(parsed, expected, "{text}");
            let written = serde_json::to_value(&parsed).unwrap();
            assert_eq!(
                serde_json::from_value::<Credential>(written).unwrap(),
                parsed
            );
            assert_eq!(parsed.admit(), Ok(()), "{text}");
        }
        for (text, problem) in [
            (r#"" ""#, SourceProblem::Blank),
            (r#"{"env": "A=B"}"#, SourceProblem::InvalidEnvName),
            (r#"{"command": ""}"#, InvalidCommand::Empty.into()),
            (r#"{"command": []}"#, InvalidCommand::Empty.into()),
            (r#"{"file": "pw"}"#, SourceProblem::RelativeFile),
        ] {
            let parsed = serde_json::from_str::<Credential>(text).unwrap();
            assert_eq!(parsed.admit(), Err(problem.clone()), "{text}");
            let read = parsed.resolve().await.map(drop);
            assert_eq!(read, Err(ResolveError::Refused(problem)), "{text}");
            // What is refused is still a credential a table's columns hold.
            let (kind, value, file, argv) = parsed.parts();
            let (value, file) = (value.map(str::to_owned), file.cloned());
            let held = Credential::from_parts(kind, value, file, argv.to_vec());
            assert_eq!(held.as_ref(), Some(&parsed), "{text}");
        }
        for text in [r#"{"bogus": "x"}"#, r#"{"env": "A", "file": "/b"}"#, "{}"] {
            assert!(serde_json::from_str::<Credential>(text).is_err(), "{text}");
        }
    }

    /// A credential is described as its value and, where the process may consult what a
    /// document names, the sources it may be read from instead, a command as shell text
    /// or a program and its arguments; and, bound to a machine its writer owns, those
    /// sources there alone. Each decodes exactly where it is described.
    #[test]
    fn a_credential_is_described_with_the_sources_its_reach_admits() {
        use serde_json::json;
        let argv = Shape::List {
            item: Box::new(Shape::Text),
            empty: true,
        };
        let command = Shape::Either(vec![Shape::Text, argv]);
        let sources = vec![
            SourceChoice::new(SecretSource::Env, "Environment variable", Shape::Text),
            SourceChoice::new(SecretSource::Command, "Command", command),
            SourceChoice::new(SecretSource::File, "File", Shape::Text),
        ];
        let any = Shape::Secret(Sources::Any(sources.clone()));
        assert_eq!(Credential::describe(Reach::Process), any);
        let none = Shape::Secret(Sources::None);
        assert_eq!(Credential::describe(Reach::Document), none);
        let mut bound = Credential::describe(Reach::Process);
        bound.bind();
        assert_eq!(bound, Shape::Secret(Sources::Bound(sources)));
        let written = [
            json!({"env": "KEY"}),
            json!({"command": "pass show x"}),
            json!({"command": ["pass", "show", "x"]}),
            json!({"file": "~/pw"}),
        ];
        let machine = skyhook_base::machine::MachineId(1);
        let at = decode::Bound {
            path: decode::Path::default(),
            machine,
        };
        let walks = [
            (Reach::Process, Vec::new(), true),
            (Reach::Document, Vec::new(), false),
            (Reach::Document, vec![at], true),
        ];
        for (reach, bound, sourced) in walks {
            let decodes = |value| {
                let cx = Context::reaching(reach, bound.clone());
                crate::tests::decodes::<Credential>(value, cx)
            };
            assert!(decodes(json!("plain")));
            for source in &written {
                assert_eq!(
                    decodes(source.clone()),
                    sourced,
                    "{source} {reach:?} {bound:?}"
                );
            }
        }
        // The file's spelling of each source is the description's, which is what a front
        // end writes, and a credential serializes by it too.
        let spelled = Vec::from_iter(
            written
                .iter()
                .filter_map(|value| value.as_object()?.keys().next().cloned()),
        );
        assert_eq!(spelled, ["env", "command", "command", "file"]);
        assert_eq!(SecretSource::NAMES, ["env", "command", "file"]);
        let credentials = [
            Credential::Env("KEY".into()),
            Credential::Command(CommandLine::Shell("pass show x".into())),
            Credential::File("~/pw".into()),
        ];
        for (credential, source) in credentials.iter().zip(SecretSource::ALL) {
            let value = serde_json::to_value(credential).unwrap();
            assert!(value.get(source.as_str()).is_some(), "{value}");
            assert_eq!(credential.kind(), CredentialKind::Source(source));
        }
    }

    /// A file is admitted as home-relative exactly when this machine reads it from the
    /// home directory.
    #[test]
    fn home_relative_files_are_the_ones_read_from_home() {
        let home = std::env::home_dir().unwrap();
        for path in ["~/pw", "~//pw", "~pw", "~", "~user/pw", r"~\pw"] {
            let file = Credential::File(path.into());
            let admitted = file.admit().is_ok();
            let expanded = crate::fs::expand_home(&path.into()).unwrap();
            assert_eq!(admitted, expanded.starts_with(&home), "{path}");
        }
    }

    #[tokio::test]
    async fn commands_and_files_drop_one_line_ending_and_files_must_be_private() {
        use std::os::unix::fs::PermissionsExt as _;
        let directory = tempfile::tempdir().unwrap();
        let file = |name: &str, contents: &[u8], mode: u32| {
            let path = directory.path().join(name);
            std::fs::write(&path, contents).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
            Credential::File(path.to_str().unwrap().into())
        };
        let argv = |argv: &[&str]| {
            let argv = argv.iter().map(|&arg| arg.to_owned()).collect();
            Credential::Command(CommandLine::Argv(argv))
        };
        for (source, expected) in [
            (file("crlf", b" pass word \r\n\n", 0o600), " pass word \r\n"),
            (file("bare", b"pw\r\n", 0o400), "pw"),
            (argv(&["printf", "%s\\n", "a b"]), "a b"),
        ] {
            assert_eq!(source.resolve().await.unwrap().as_str(), expected);
        }
        let file_problem = |problem| ResolveError::File(problem);
        let empty = TextProblem::Empty.into();
        for (source, expected) in [
            (
                file("shared", b"pw", 0o640),
                file_problem(FileProblem::Shared),
            ),
            (
                file("large", &[b'x'; 4097], 0o600),
                file_problem(
                    FsError::TooLarge {
                        limit: MAX_FILE_BYTES,
                    }
                    .into(),
                ),
            ),
            (
                file("binary", b"\xff", 0o600),
                file_problem(TextProblem::NotUtf8.into()),
            ),
            (file("blank", b" \n", 0o600), file_problem(empty)),
            (
                Credential::File(directory.path().to_str().unwrap().into()),
                file_problem(FsError::NotRegular.into()),
            ),
            (
                Credential::File(directory.path().join("absent").to_str().unwrap().into()),
                file_problem(FsError::from(std::io::Error::from_raw_os_error(libc::ENOENT)).into()),
            ),
            (
                argv(&["false"]),
                ResolveError::Command(CommandProblem::Failed),
            ),
            (
                argv(&["printf", "\\n"]),
                ResolveError::Command(TextProblem::Empty.into()),
            ),
        ] {
            assert_eq!(source.resolve().await.unwrap_err(), expected);
        }
    }

    /// Every kind of failure to read a credential is told as one sentence that names
    /// nothing of its source: no variable, path or command, and nothing a command printed.
    #[tokio::test]
    async fn a_read_failure_names_nothing_of_its_source() {
        use std::os::unix::fs::PermissionsExt as _;
        let directory = tempfile::tempdir().unwrap();
        let path = |name: &str| directory.path().join(name).to_str().unwrap().to_owned();
        let shared = path("shared-secret-file");
        std::fs::write(&shared, "pw").unwrap();
        std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o644)).unwrap();
        let absent = path("absent-secret-file");
        let shell = "printf printed-by-shell; exit 3";
        let argv = ["sh", "-c", "printf printed-by-argv; exit 3"].map(String::from);
        for (credential, printed) in [
            (Credential::Env("SKYHOOK_TEST_UNSET_SOURCE".into()), None),
            (Credential::Env("SOURCE=NAME".into()), None),
            (Credential::File("relative-secret-file".into()), None),
            (Credential::File(absent.as_str().into()), None),
            (Credential::File(shared.as_str().into()), None),
            (
                Credential::Command(CommandLine::Shell(shell.into())),
                Some("printed-by-shell"),
            ),
            (
                Credential::Command(CommandLine::Argv(argv.to_vec())),
                Some("printed-by-argv"),
            ),
        ] {
            let told = credential.resolve().await.unwrap_err().to_string();
            assert_eq!(told, "its credential could not be read", "{credential:?}");
            let (_, text, file, argv) = credential.parts();
            let file = file.map(|file| file.native().to_str().unwrap());
            let argv = argv.iter().map(String::as_str);
            for part in text.into_iter().chain(file).chain(argv).chain(printed) {
                assert!(!told.contains(part), "{told} holds {part}");
            }
        }
    }
}
