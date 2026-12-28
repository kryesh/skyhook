use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

mod sync;

pub use sync::{Node as Held, Stamp, held};

use crate::session::SessionStore;
use crate::target::{Machine, RootMachine, files};
use crate::tool::catalog::{Admitted, Invocation, RegistryError, TARGET, ToolOptions, serialized};
use crate::tool::{ToolError, ToolOutput, ToolRegistryBuilder};
use skyhook_base::{
    failure::{Failure, Fault, Operation, Subject},
    files::{Entry, EntryKind, ReadFrom},
    label::escape_controls,
    limits::MAX_TEXT_BYTES,
    path::{ResolvedPath, TargetPath},
};
use skyhook_display::Described;
use skyhook_display::config::skill::{SkillName, Skip, names_within};
use skyhook_display::tool::policy::{Capability, CapabilitySet};
use skyhook_media::{Finished, MAX_IMAGE_BYTES};
use skyhook_tools::{
    diagnostic::{Diagnostic, FailureSite, PartialContext},
    error::AdmissionError,
};
use skyhook_worker::local::Local;
use skyhook_worker::target::Target;

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SkillArgs {
    /// Skill to use; omit to list available skills
    #[schemars(regex(pattern = r"\S"))]
    name: Option<String>,
    /// Relative file or directory within the skill; `.` lists its root. Omitted or null loads instructions
    #[serde(default)]
    #[schemars(regex(pattern = r"\S"))]
    path: Option<String>,
}

enum SkillRequest {
    List,
    Instructions { name: String },
    Inspect { name: String, asset: String },
}

impl TryFrom<SkillArgs> for SkillRequest {
    type Error = AdmissionError;

    fn try_from(args: SkillArgs) -> Result<Self, Self::Error> {
        match (args.name, args.path) {
            (None, None) => Ok(Self::List),
            (None, Some(_)) => Err(AdmissionError::invalid_arguments("path requires name")),
            (Some(name), None) => Ok(Self::Instructions { name }),
            (Some(name), Some(asset)) => Ok(Self::Inspect { name, asset }),
        }
    }
}

const MAX_DESCRIPTION_CHARS: usize = 512;
/// Where skills live, under the user's home and each workspace ancestor.
const SKILLS_DIR: &str = ".agents/skills";
pub use skyhook_display::config::skill::INSTRUCTIONS_FILE;
/// The most bytes of a skill's file the `skill` tool presents; a larger one is only
/// copied, from the skill's location.
const MAX_ASSET_BYTES: u64 = if MAX_IMAGE_BYTES > MAX_TEXT_BYTES {
    MAX_IMAGE_BYTES
} else {
    MAX_TEXT_BYTES
};

pub struct SkillInstructions {
    text: String,
    description: String,
    frontmatter: serde_json::Value,
}

#[derive(Debug, thiserror::Error)]
pub enum InvalidSkillInstructions {
    #[error("{INSTRUCTIONS_FILE} exceeds {MAX_TEXT_BYTES} bytes")]
    TooLarge,
    #[error(transparent)]
    NotText(#[from] std::str::Utf8Error),
    #[error("unterminated YAML frontmatter")]
    Unterminated,
    #[error("invalid YAML frontmatter: {0}")]
    Frontmatter(String),
    #[error("skill has no description or prose")]
    NoDescription,
}

impl From<&InvalidSkillInstructions> for Skip {
    fn from(invalid: &InvalidSkillInstructions) -> Self {
        match invalid {
            InvalidSkillInstructions::TooLarge => Self::TooLarge,
            InvalidSkillInstructions::NotText(_) => Self::NotText,
            InvalidSkillInstructions::Unterminated => Self::Unterminated,
            InvalidSkillInstructions::Frontmatter(reason) => Self::Frontmatter(reason.clone()),
            InvalidSkillInstructions::NoDescription => Self::NoDescription,
        }
    }
}

impl SkillInstructions {
    /// `bytes` as a skill's instructions: UTF-8 text of at most [`MAX_TEXT_BYTES`] whose
    /// YAML frontmatter, if it has any, is a mapping, with a description or prose to
    /// summarize the skill by.
    pub fn read(bytes: Vec<u8>) -> Result<Self, InvalidSkillInstructions> {
        if bytes.len() as u64 > MAX_TEXT_BYTES {
            return Err(InvalidSkillInstructions::TooLarge);
        }
        let text = String::from_utf8(bytes).map_err(|error| error.utf8_error())?;
        let (description, frontmatter) = parse_instructions(&text)?;
        Ok(Self {
            text,
            description,
            frontmatter,
        })
    }
}

/// The skills a session offers: those its host supplies and, over them, those of its
/// workspace. Each is read on the machine that keeps it, with the operations tools run
/// there.
#[derive(Clone, Default)]
pub struct HostSkills {
    entries: BTreeMap<String, Arc<SkillEntry>>,
    warnings: Vec<SkillWarning>,
}

/// Where a description says each skill and each problem is.
#[derive(Clone, Copy, Debug)]
pub enum Shown<'a> {
    /// At its path on the machine that keeps it, each problem as its whole diagnostic.
    Paths,
    /// Held by the named holder, whose paths are not shown: each problem by its place
    /// in the skills directory it was met in, and why.
    Held(&'a str),
}

/// What discovery skipped, and why. It reads as the whole diagnostic, which names the
/// paths its machine resolved.
#[derive(Clone, Debug)]
pub struct SkillWarning {
    path: String,
    /// The entry of a skills directory discovery skipped, by its name there, and why: none
    /// where what failed is a skills directory itself, or a skill's file it describes.
    skipped: Option<(String, Skip)>,
    diagnostic: Diagnostic,
}

impl SkillWarning {
    fn new(path: impl Into<String>, error: ToolError) -> Self {
        Self {
            path: path.into(),
            skipped: None,
            diagnostic: at_host(error),
        }
    }

    /// Discovery skipped the entry `entry`, for `skip`, or where that is none because
    /// `error` read it, for that.
    fn skipped(path: String, entry: &str, skip: Option<Skip>, error: ToolError) -> Self {
        let diagnostic = at_host(error);
        let skip = skip.unwrap_or_else(|| Skip::Unreadable(diagnostic.reason()));
        Self {
            path,
            skipped: Some((entry.to_owned(), skip)),
            diagnostic,
        }
    }

    /// The directory or file skipped, relative to the directory discovery was given:
    /// `.` for that directory itself.
    pub fn path(&self) -> &str {
        &self.path
    }

    /// The entry of a skills directory skipped, by its name there, and why.
    pub fn entry(&self) -> Option<(&str, &Skip)> {
        let (entry, skip) = self.skipped.as_ref()?;
        Some((entry, skip))
    }

    pub fn reason(&self) -> String {
        self.diagnostic.reason()
    }
}

impl std::fmt::Display for SkillWarning {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&host_view(&self.diagnostic))
    }
}

struct SkillEntry {
    name: String,
    /// The machine that keeps the skill: the session host for one its host supplies,
    /// the root for one of its workspace.
    machine: Machine,
    root: ResolvedPath,
    instructions: SkillInstructions,
}

impl HostSkills {
    /// The user's own skills, kept under their home directory on this machine.
    pub async fn user() -> Self {
        let home = std::env::home_dir().filter(|home| !home.as_os_str().is_empty());
        Self::kept(home.map(|home| home.join(SKILLS_DIR))).await
    }

    /// The skills `directories` hold on this machine, in order: of skills of one name,
    /// the one in the last directory that holds one is offered. A directory that does
    /// not exist holds none.
    pub async fn kept(directories: impl IntoIterator<Item = PathBuf>) -> Self {
        Self::kept_except(directories, None).await
    }

    /// Like [`Self::kept`], leaving out an entry the host reserves for itself.
    pub async fn kept_except(
        directories: impl IntoIterator<Item = PathBuf>,
        reserved: Option<&str>,
    ) -> Self {
        let mut skills = Self::default();
        for directory in directories {
            if let Some((machine, directory)) = skills.here(&directory).await {
                let Ok(()) = skills.scan(&machine, &directory, ".", reserved).await;
            }
        }
        skills
    }

    /// The skill `name` alone of those `directory` holds on this machine, as
    /// [`kept`](Self::kept) admits it there, or why it skips it: the entry the directory
    /// lists by that name, with no other entry inspected, resolved or read.
    pub async fn named(directory: &Path, name: &str) -> Self {
        let mut skills = Self::default();
        if let Some((machine, directory)) = skills.here(directory).await {
            // A skill's name is its entry's as the directory lists it: resolving the name
            // asked for would find whichever entry the file system takes that name for.
            match files::lists(&directory, name).await {
                Ok(true) => {
                    let names = vec![name.to_owned()];
                    let Ok(()) = skills.load(&machine, &directory, ".", names).await;
                }
                Ok(false) => {}
                Err(error) => skills.warnings.push(SkillWarning::new(".", error)),
            }
        }
        skills
    }

    async fn here(&mut self, directory: &Path) -> Option<(Local, TargetPath)> {
        match files::here(directory).await {
            Ok(machine) => machine.map(|machine| {
                let directory = machine.facts().authorization_root;
                (machine, directory)
            }),
            Err(error) => {
                self.warnings.push(SkillWarning::new(".", error));
                None
            }
        }
    }

    /// These skills under those the root `root` keeps for its workspace on this machine,
    /// as a session rooted there lays them.
    pub async fn with_workspace(self, root: &Local) -> Self {
        let Ok(skills) = self.with_root(root, &root.facts().authorization_root).await;
        skills
    }

    /// These skills under those `root` keeps for its `workspace`, in the workspace and
    /// in each directory above it: of skills of one name, the one nearest the workspace
    /// is offered, and any of them rather than the host's.
    pub(crate) async fn with_root<T>(
        mut self,
        root: &T,
        workspace: &TargetPath,
    ) -> Result<Self, T::Unreachable>
    where
        T: Target + Clone,
        Machine: From<T>,
    {
        // Only its machine splits a path, so it says how many directories hold the
        // workspace, and names each from there.
        let depth = match files::find(root, workspace, ".").await? {
            Ok(workspace) => workspace.components.len(),
            Err(failure) => {
                self.warnings.push(SkillWarning::new(".", failure.into()));
                return Ok(self);
            }
        };
        let directories: Vec<_> = (0..depth)
            .rev()
            .map(|above| format!("{}{SKILLS_DIR}", "../".repeat(above)))
            .collect();
        let spellings = directories.iter().map(String::as_str);
        let resolved = files::resolve(root, workspace, spellings).await?;
        let mut scanned = None;
        for (spelled, directory) in directories.iter().zip(resolved) {
            match directory.found {
                // Above its machine's top a path names the top again.
                Ok(directory) if scanned.as_ref() == Some(&directory.path) => {}
                Ok(directory) => {
                    self.scan(root, &directory.path, spelled, None).await?;
                    scanned = Some(directory.path);
                }
                Err(failure) if files::absent(&failure) => {}
                Err(failure) => self
                    .warnings
                    .push(SkillWarning::new(spelled, failure.into())),
            }
        }
        Ok(self)
    }

    async fn scan<T>(
        &mut self,
        machine: &T,
        directory: &TargetPath,
        spelled: &str,
        reserved: Option<&str>,
    ) -> Result<(), T::Unreachable>
    where
        T: Target + Clone,
        Machine: From<T>,
    {
        let mut names: Vec<_> = match files::list(machine, directory).await? {
            Ok(entries) => entries
                .into_iter()
                .map(|entry| entry.name)
                .filter(|name| Some(name.as_str()) != reserved)
                .collect(),
            Err(failure) => {
                self.warnings
                    .push(SkillWarning::new(spelled, failure.into()));
                return Ok(());
            }
        };
        // A machine spells a name that is not text with U+FFFD, so two entries can be listed
        // by one spelling, which names the same entry for both.
        names.sort();
        names.dedup();
        self.load(machine, directory, spelled, names).await
    }

    async fn load<T>(
        &mut self,
        machine: &T,
        directory: &TargetPath,
        spelled: &str,
        names: Vec<String>,
    ) -> Result<(), T::Unreachable>
    where
        T: Target + Clone,
        Machine: From<T>,
    {
        let paths =
            (names.iter()).flat_map(|name| [name.clone(), format!("{name}/{INSTRUCTIONS_FILE}")]);
        let mut resolved = files::resolve(machine, directory, paths).await?.into_iter();
        let pairs = std::iter::from_fn(move || Some([resolved.next()?, resolved.next()?]));
        let inside = |path: String| match spelled {
            "." => path,
            _ => format!("{spelled}/{path}"),
        };
        use futures_util::StreamExt;
        // Each read can hold MAX_TEXT_BYTES. Overlap a few, keeping discovery order
        // for warnings and the first error that stops the scan.
        const READS: usize = 4;
        let skills = futures_util::stream::iter(names.into_iter().zip(pairs));
        let loads = skills.map(|(name, [skill, instructions])| async move {
            let entry = inside(name.clone());
            let file = inside(format!("{name}/{INSTRUCTIONS_FILE}"));
            let skipped = |path, (skip, error)| SkillWarning::skipped(path, &name, skip, error);
            let loaded = match skill_files(&name, skill, instructions) {
                Ok((root, found)) => {
                    let read =
                        files::read_regular(machine, &found.path, ReadFrom::Start, MAX_TEXT_BYTES)
                            .await?;
                    let keeper = Machine::from(machine.clone());
                    let unread = |failure: &Failure| match failure.fault {
                        Fault::TooLarge { .. } => Some(Skip::TooLarge),
                        Fault::NotRegular => Some(Skip::InstructionsNotAFile),
                        _ => None,
                    };
                    let read = read.map_err(|failure| (unread(&failure), failure.into()));
                    (read.and_then(|bytes| load_skill(keeper, name.clone(), root, found, bytes)))
                        .map_err(|unloaded| skipped(file, unloaded))
                }
                Err(Unadmitted::Entry(skip, error)) => Err(skipped(entry, (skip, error))),
                Err(Unadmitted::Instructions(skip, error)) => Err(skipped(file, (skip, error))),
            };
            Ok::<_, T::Unreachable>(loaded)
        });
        let mut pending = loads.buffered(READS);
        while let Some(loaded) = pending.next().await {
            match loaded? {
                Ok(entry) => {
                    self.entries.insert(entry.name.clone(), Arc::new(entry));
                }
                Err(warning) => self.warnings.push(warning),
            }
        }
        Ok(())
    }

    /// Render every winning skill's source, description, frontmatter and asset
    /// tree without reading asset contents, with every error met, each placed as `shown`
    /// says.
    pub async fn describe(&self, shown: Shown<'_>) -> Described {
        let mut skills = BTreeMap::new();
        let mut warnings = self.warnings.clone();
        let mut unreadable = Vec::new();
        for entry in self.entries.values() {
            let yaml = serde_saphyr::to_string(&entry.instructions.frontmatter)
                .unwrap_or_else(|error| format!("[cannot render YAML: {error}]"));
            let root = &entry.root.path;
            let listed = asset_tree(&entry.machine, root, true, Some(&mut unreadable)).await;
            let unread = unreadable
                .drain(..)
                .map(|error| SkillWarning::new(&entry.name, error));
            warnings.extend(unread);
            let assets = listed.unwrap_or_else(|error| {
                warnings.push(SkillWarning::new(&entry.name, error));
                String::new()
            });
            let source = match shown {
                Shown::Paths => root.as_str(),
                Shown::Held(holder) => holder,
            };
            let mut text = format!(
                "{}\n  source: {}\n  description: {}\n",
                escape_controls(&entry.name),
                escape_controls(source),
                escape_controls(&entry.instructions.description)
            );
            for (title, body) in [("frontmatter", yaml), ("assets", assets)] {
                text.push_str(&format!("  {title}:\n"));
                for line in body.lines() {
                    text.push_str(&format!("    {}\n", escape_controls(line)));
                }
            }
            skills.insert(entry.name.clone(), text);
        }
        let errors = warnings.iter().map(|warning| match shown {
            Shown::Paths => warning.to_string(),
            Shown::Held(holder) => format!("{holder}: {}: {}", warning.path(), warning.reason()),
        });
        Described {
            skills,
            errors: errors.collect(),
        }
    }

    pub fn warnings(&self) -> &[SkillWarning] {
        &self.warnings
    }

    pub fn skills(&self) -> impl Iterator<Item = KeptSkill<'_>> {
        self.entries.values().map(|entry| KeptSkill(entry))
    }

    fn summaries(&self) -> Vec<SkillSummary> {
        self.entries
            .values()
            .map(|entry| SkillSummary {
                name: entry.name.clone(),
                description: entry.instructions.description.clone(),
            })
            .collect()
    }

    fn get(&self, name: &str) -> Result<&SkillEntry, ToolError> {
        let unknown = || {
            ToolError::failed("unknown skill")
                .operation(Operation::Lookup, Subject::argument(["name"]))
        };
        (self.entries.get(name).map(|entry| &**entry)).ok_or_else(unknown)
    }
}

pub struct KeptSkill<'a>(&'a SkillEntry);

impl KeptSkill<'_> {
    pub fn name(&self) -> &str {
        &self.0.name
    }

    pub fn description(&self) -> &str {
        &self.0.instructions.description
    }
}

/// Why `failure` kept a skill directory's files from being listed, naming no path.
pub fn unlisted(failure: Failure) -> String {
    at_host(failure.into()).reason()
}

/// Discovery and describe report outside tool dispatch, which would otherwise bind the site.
fn at_host(error: ToolError) -> Diagnostic {
    error.at(FailureSite::Host).diagnostic()
}

fn host_view(diagnostic: &Diagnostic) -> String {
    diagnostic.render(CapabilitySet::default().target_view())
}

/// Why a skill's entry or its instructions file is not admitted: what it is skipped for,
/// none where it could not be read, and the failure.
enum Unadmitted {
    Entry(Option<Skip>, ToolError),
    Instructions(Option<Skip>, ToolError),
}

fn skill_files(
    name: &str,
    directory: files::Sought,
    instructions: files::Sought,
) -> Result<(ResolvedPath, ResolvedPath), Unadmitted> {
    let entry = || Subject::Path(directory.spelled.clone());
    let root = directory
        .found
        .map_err(|failure| Unadmitted::Entry(None, failure.into()))?;
    if !root.directory {
        let error = ToolError::failed("entry is not a directory");
        let error = error.operation(Operation::Load, entry());
        return Err(Unadmitted::Entry(Some(Skip::NotADirectory), error));
    }
    if let Err(invalid) = name.parse::<SkillName>() {
        let error = ToolError::failed(invalid).operation(Operation::Validate, entry());
        return Err(Unadmitted::Entry(Some(Skip::Name), error));
    }
    let file = instructions.found.map_err(|failure| {
        let absent = files::absent(&failure).then_some(Skip::NoInstructions);
        Unadmitted::Instructions(absent, failure.into())
    })?;
    if !file.components.starts_with(&root.components) {
        let error = ToolError::failed(format!("{INSTRUCTIONS_FILE} escapes its skill directory"))
            .operation(Operation::Validate, Subject::Path(file.path));
        return Err(Unadmitted::Instructions(Some(Skip::Escapes), error));
    }
    Ok((root, file))
}

/// The skill `name` that `machine` keeps in `root`, whose instruction `file` holds
/// `bytes`; else what it is skipped for, and why.
fn load_skill(
    machine: Machine,
    name: String,
    root: ResolvedPath,
    file: ResolvedPath,
    bytes: Vec<u8>,
) -> Result<SkillEntry, (Option<Skip>, ToolError)> {
    let instructions = SkillInstructions::read(bytes).map_err(|error| {
        let skip = Skip::from(&error);
        let error = ToolError::failed(error);
        (
            Some(skip),
            error.operation(Operation::Deserialize, Subject::Path(file.path)),
        )
    })?;
    Ok(SkillEntry {
        name,
        machine,
        root,
        instructions,
    })
}

/// The frontmatter fields discovery reads; the rest is kept as metadata.
#[derive(Deserialize)]
struct Frontmatter {
    description: Option<String>,
}

fn parse_instructions(
    instructions: &str,
) -> Result<(String, serde_json::Value), InvalidSkillInstructions> {
    use serde_json::Value;

    // Normalize only for parsing: the stored instructions retain their original bytes.
    let normalized = instructions.replace("\r\n", "\n");
    let instructions = normalized.as_str();
    let mut metadata = Value::Null;
    let body = if let Some(rest) = instructions.strip_prefix("---\n") {
        let (frontmatter, body) = rest
            .split_once("\n---\n")
            .or_else(|| {
                rest.strip_suffix("\n---")
                    .map(|frontmatter| (frontmatter, ""))
            })
            .ok_or(InvalidSkillInstructions::Unterminated)?;
        let invalid = |error: &dyn std::fmt::Display| {
            InvalidSkillInstructions::Frontmatter(error.to_string())
        };
        let value = skyhook_config::yaml::from_str(frontmatter).map_err(|error| invalid(&error))?;
        // A derived struct would also accept a sequence positionally.
        let fields = Option::<serde_json::Map<String, Value>>::deserialize(value)
            .map_err(|error| invalid(&error))?;
        let description = fields
            .as_ref()
            .map(Frontmatter::deserialize)
            .transpose()
            .map_err(|error| invalid(&error))?
            .and_then(|frontmatter| frontmatter.description)
            .unwrap_or_default();
        metadata = fields.map_or(Value::Null, Value::Object);
        if !description.trim().is_empty() {
            return Ok((compact_description(description.trim()), metadata));
        }
        body
    } else {
        instructions
    };
    body.lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && !line.starts_with('#'))
        .map(compact_description)
        .map(|description| (description, metadata))
        .ok_or(InvalidSkillInstructions::NoDescription)
}

fn compact_description(description: &str) -> String {
    let mut summary: String = description.chars().take(MAX_DESCRIPTION_CHARS).collect();
    if summary.len() < description.len() {
        summary.pop();
        summary.push('…');
    }
    summary
}

const DESCRIPTION: &str = "List skills, load instructions, or inspect assets (directory listings, text, images, binary metadata)";
const COPY_HINT: &str = ". Use `copy` for files under the skill's `location`";

pub(super) fn register(
    builder: &mut ToolRegistryBuilder,
    skills: HostSkills,
    store: SessionStore,
    root: RootMachine,
) -> Result<(), RegistryError> {
    // Skills are discovered once, so a session without any never needs the tool.
    if skills.entries.is_empty() {
        return Ok(());
    }
    let skills = Arc::new(skills);
    let copies = Arc::new(sync::Copies::new(store.id()));
    builder.register(
        "skill",
        format!("{DESCRIPTION}{COPY_HINT}"),
        ToolOptions::new(vec![Capability::Read])
            .without(Capability::Write, |_, description| {
                description.truncate(DESCRIPTION.len())
            })
            .result::<SkillOutput>()
            .conditional_output(
                skyhook_tools::target::TargetedPath::SCHEMA,
                TARGET,
                Capability::Targets,
                skyhook_tools::target::TargetedPath::target_schema(
                    &schemars::generate::Contract::Serialize,
                ),
            ),
        move |args: SkillArgs| {
            let request = SkillRequest::try_from(args)?;
            let (skills, store, root) = (skills.clone(), store.clone(), root.clone());
            let copies = copies.clone();
            Ok(Admitted::host(Invocation::new(move |context| async move {
                match request {
                    SkillRequest::List => serialized(SkillOutput::List {
                        skills: skills.summaries(),
                    }),
                    SkillRequest::Instructions { name } => {
                        let entry = skills.get(&name)?;
                        let location = match root_target(&context) {
                            Some(target) => Some(skyhook_tools::target::TargetedPath {
                                path: on_root(&root, &copies, &skills, entry).await?,
                                target,
                            }),
                            None => None,
                        };
                        let assets = asset_tree(&entry.machine, &entry.root.path, true, None);
                        serialized(SkillOutput::Skill {
                            location,
                            content: entry.instructions.text.clone(),
                            assets: nonempty(assets.await?),
                        })
                    }
                    SkillRequest::Inspect { name, asset } => {
                        inspect_asset(skills.get(&name)?, asset, &store, &context).await
                    }
                }
            })))
        },
    )?;
    Ok(())
}

async fn inspect_asset(
    entry: &SkillEntry,
    asset: String,
    store: &SessionStore,
    context: &crate::tool::ToolContext,
) -> Result<ToolOutput, ToolError> {
    let source = resolve_asset(entry, &asset).await?;
    if source.directory {
        let tree = asset_tree(&entry.machine, &source.path, false, None).await?;
        return serialized(SkillOutput::Directory {
            assets: nonempty(tree),
        });
    }
    let subject = || Subject::Path(source.path.clone());
    let too_large = |kind: &str, limit: u64| {
        let hint = if context.capabilities().contains(&Capability::Write)
            && root_target(context).is_some()
        {
            COPY_HINT
        } else {
            ""
        };
        ToolError::failed(format!("{kind} exceeds {limit} bytes{hint}"))
            .operation(Operation::Read, subject())
    };
    let read = files::read_regular(
        &entry.machine,
        &source.path,
        ReadFrom::Start,
        MAX_ASSET_BYTES,
    )
    .await?;
    let bytes = read.map_err(|failure| match failure.fault {
        Fault::TooLarge { limit } => too_large("skill asset", limit),
        _ => failure.into(),
    })?;
    let size = bytes.len();
    let classified = skyhook_media::classify(bytes)
        .await
        .map_err(|error| ToolError::failed(error).operation(Operation::Deserialize, subject()))?;
    match classified {
        Finished::Image(image) => {
            let storing = PartialContext::new(Operation::StoreImage, subject());
            let image = store
                .store_image(Some(asset.clone()), image)
                .await
                .map_err(ToolError::annotated(storing))?;
            Ok(serialized(SkillOutput::Image {
                image: skyhook_tools::builtins::ImageSummary::from(&image),
            })?
            .with_images(vec![image]))
        }
        Finished::Text(content) if content.len() as u64 > MAX_TEXT_BYTES => {
            Err(too_large("text skill asset", MAX_TEXT_BYTES))
        }
        Finished::Text(content) => serialized(SkillOutput::Text {
            bytes: content.len(),
            content,
        }),
        Finished::Binary => serialized(SkillOutput::Binary { bytes: size }),
    }
}

/// How the caller names a path on the root, as ordinary tools reach it there: the
/// target is named only for callers that can select one, and a remote caller without
/// that capability cannot reach the root at all.
fn root_target(
    context: &crate::tool::ToolContext,
) -> Option<Option<skyhook_config::target::TargetRef>> {
    let target = context
        .capabilities()
        .visible_target(&skyhook_config::target::TargetRef::Root)
        .cloned();
    (target.is_some() || context.caller_location().is_root()).then_some(target)
}

/// The skill's directory on the root: where it is, for one on the root's machine, and
/// for one its host holds on another, the session's copy there, brought in step first,
/// beside where the copy of each other skill of `skills` its host holds goes.
async fn on_root(
    root: &RootMachine,
    copies: &sync::Copies,
    skills: &HostSkills,
    entry: &SkillEntry,
) -> Result<TargetPath, ToolError> {
    match (root, &entry.machine) {
        (RootMachine::Connected(_), Machine::Here(_)) => {
            let held = (skills.entries.values())
                .filter(|other| matches!(other.machine, Machine::Here(_)))
                .map(|other| other.name.as_str());
            copies.copy(root, &entry.name, held, &entry.root.path).await
        }
        _ => Ok(entry.root.path.clone()),
    }
}

// Render the complete tree of the resolved directory `root` on `machine`; the output
// schema, not discovery, controls model-view truncation. Keep an explicit stack so
// deeply nested assets do not recurse. With an error sink, an unreadable directory is
// marked and reported instead of failing the listing.
async fn asset_tree(
    machine: &Machine,
    root: &TargetPath,
    exclude_instructions: bool,
    mut unreadable: Option<&mut Vec<ToolError>>,
) -> Result<String, ToolError> {
    let is_directory = |entry: &Entry| matches!(entry.kind, EntryKind::Directory);
    let mut tree = String::new();
    // Each entry still to show: its line, which the root has none of; where its machine
    // lists it, when it is a directory; and what the lines of its own entries start with.
    let mut pending = vec![(String::new(), Some(Ok(root.clone())), String::new())];
    while let Some((line, listing, prefix)) = pending.pop() {
        tree.push_str(&line);
        // Never traverse a symlink, including links back to a parent directory.
        let Some(listing) = listing else { continue };
        let is_root = line.is_empty();
        let listed = match listing {
            Ok(path) => (files::list(machine, &path).await?).map(|entries| (path, entries)),
            Err(failure) => Err(failure),
        };
        let (path, mut children) = match (listed, unreadable.as_deref_mut()) {
            (Ok(listed), _) => listed,
            (Err(failure), Some(unreadable)) => {
                if !is_root {
                    tree.insert_str(tree.len() - 1, " [unreadable]");
                }
                unreadable.push(failure.into());
                continue;
            }
            (Err(failure), None) => return Err(failure.into()),
        };
        if is_root && exclude_instructions {
            children.retain(|child| child.name != INSTRUCTIONS_FILE);
        }
        // Directories first, then other entries; each group is name-sorted.
        children.sort_by(|a, b| (!is_directory(a), &a.name).cmp(&(!is_directory(b), &b.name)));
        let inside = children.iter().filter(|child| is_directory(child));
        let inside = inside.map(|child| child.name.as_str());
        let inside = files::resolve(machine, &path, inside).await?;
        let mut inside = (inside.into_iter()).map(|sought| sought.found.map(|found| found.path));
        let count = children.len();
        let shown = children.into_iter().enumerate().map(|(index, child)| {
            let (mark, listing) = match child.kind {
                EntryKind::File { .. } => ("", None),
                EntryKind::Directory => ("/", inside.next()),
                EntryKind::Symlink => (" [symlink]", None),
                EntryKind::Other => (" [special]", None),
            };
            let (branch, below) = match index + 1 == count {
                true => ("└── ", "    "),
                false => ("├── ", "│   "),
            };
            // Control characters in filenames must not create fake tree lines.
            let name = escape_controls(&child.name);
            let line = format!("{prefix}{branch}{name}{mark}\n");
            (line, listing, format!("{prefix}{below}"))
        });
        pending.extend(shown.collect::<Vec<_>>().into_iter().rev());
    }
    // No trailing newline keeps empty trees an ordinary empty string.
    tree.pop();
    Ok(tree)
}

fn check_asset_syntax(asset: &str) -> Result<(), ToolError> {
    match names_within(asset) {
        true => Ok(()),
        false => Err(ToolError::invalid_arguments(
            "asset path must be relative and cannot contain `..`",
        )),
    }
}

// Its machine resolves the asset as it is used, through every link, which is what
// containment is checked against.
async fn resolve_asset(entry: &SkillEntry, asset: &str) -> Result<ResolvedPath, ToolError> {
    check_asset_syntax(asset)
        .map_err(|error| error.operation(Operation::Validate, Subject::argument(["path"])))?;
    let source = files::find(&entry.machine, &entry.root.path, asset).await??;
    if !source.components.starts_with(&entry.root.components) {
        return Err(ToolError::failed("skill asset escapes its skill directory")
            .operation(Operation::Validate, Subject::Path(source.path)));
    }
    Ok(source)
}

#[derive(Serialize, JsonSchema)]
struct SkillSummary {
    name: String,
    description: String,
}

#[serde_with::skip_serializing_none]
#[derive(Serialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum SkillOutput {
    List {
        skills: Vec<SkillSummary>,
    },
    Skill {
        /// The skill directory
        location: Option<skyhook_tools::target::TargetedPath>,
        /// The skill's instructions, never shortened
        #[schemars(transform = skyhook_tools::output::complete)]
        content: String,
        #[schemars(transform = skyhook_tools::schema::Absence::Text)]
        assets: Option<String>,
    },
    Directory {
        #[schemars(transform = skyhook_tools::schema::Absence::Text)]
        assets: Option<String>,
    },
    Image {
        image: skyhook_tools::builtins::ImageSummary,
    },
    Binary {
        bytes: usize,
    },
    Text {
        content: String,
        bytes: usize,
    },
}

fn nonempty(tree: String) -> Option<String> {
    (!tree.is_empty()).then_some(tree)
}

#[cfg(test)]
mod tests {
    use std::assert_matches;
    use std::sync::Arc;

    use serde_json::json;

    use super::*;
    use crate::{tests::TestRuntime, tool::ToolRegistryBuilder};
    use skyhook_tools::diagnostic::Cause;
    use tokio::fs;

    /// The skills of `workspace` and the directories above it, as a session rooted there
    /// with a host that supplies none reads them.
    async fn workspace_skills(workspace: &Path) -> HostSkills {
        let root = Local::new(workspace.to_owned());
        HostSkills::default().with_workspace(&root).await
    }

    #[test]
    fn summary_comes_from_a_string_description_else_the_first_prose() {
        for (yaml, expected) in [
            ("description: a summary", Some("a summary")),
            ("description: '  a summary  '", Some("a summary")),
            (
                "description: >-\n  a folded\n  summary",
                Some("a folded summary"),
            ),
            ("description: null", Some("Fallback prose")),
            ("description: '  '", Some("Fallback prose")),
            ("other: value", Some("Fallback prose")),
            ("description: 'true'", Some("true")),
            ("description: true", None),
            ("description: [invalid]", None),
            ("description: {invalid: value}", None),
            ("scalar", None),
        ] {
            let parsed = parse_instructions(&format!("---\n{yaml}\n---\nFallback prose"));
            assert_eq!(
                parsed.ok().map(|parsed| parsed.0).as_deref(),
                expected,
                "{yaml}"
            );
        }
        let summary = |text: &str| parse_instructions(text).map(|parsed| parsed.0);
        assert_eq!(
            parse_instructions("# Heading\r\n\r\nProse here").unwrap(),
            ("Prose here".to_owned(), serde_json::Value::Null)
        );
        assert_eq!(
            summary("---\r\ndescription: summary\r\n---\r\nBody").unwrap(),
            "summary"
        );
        let unterminated = summary("---\ndescription: unterminated");
        assert!(matches!(
            unterminated,
            Err(InvalidSkillInstructions::Unterminated)
        ));
        let undescribed = summary("# Heading only");
        assert!(matches!(
            undescribed,
            Err(InvalidSkillInstructions::NoDescription)
        ));
        let full = "é".repeat(512);
        assert_eq!(summary(&full).unwrap(), full);
        assert_eq!(
            summary(&format!("{full}x")).unwrap(),
            format!("{}…", "é".repeat(511))
        );
        // The frontmatter is a mapping, retained whole as metadata.
        let (_, metadata) =
            parse_instructions("---\ndescription: summary\nextra: [1, {two: null}]\n---\nBody")
                .unwrap();
        assert_eq!(
            metadata,
            json!({"description": "summary", "extra": [1, {"two": null}]})
        );
        let error = parse_instructions("---\n- text\n---\nBody").unwrap_err();
        assert!(
            matches!(error, InvalidSkillInstructions::Frontmatter(_)),
            "{error}"
        );
    }

    #[tokio::test]
    async fn discovery_warnings_identify_the_operation_and_instruction_file() {
        let temp = tempfile::tempdir().unwrap();
        let missing = temp.path().join(".agents/skills/missing-instructions");
        fs::create_dir_all(&missing).await.unwrap();
        // Reading this file finishes after discovery already knows the other is
        // missing, but its warning still comes first in name order.
        let broken = temp.path().join(".agents/skills/broken");
        fs::create_dir(&broken).await.unwrap();
        fs::write(broken.join("SKILL.md"), [0xff]).await.unwrap();
        let skills = workspace_skills(temp.path()).await;
        let [first, warning] = skills.warnings() else {
            panic!("{:?}", skills.warnings());
        };
        assert_matches!(first.entry(), Some(("broken", Skip::NotText)));
        let text = warning.to_string();
        assert!(
            text.starts_with("resolve path") && text.contains("missing-instructions/SKILL.md"),
            "{text}"
        );
        // The warning names what it skipped as discovery was given the workspace.
        let path = ".agents/skills/missing-instructions/SKILL.md";
        assert_eq!(
            (warning.path(), warning.reason().as_str()),
            (path, "not found")
        );
        // Without discovered skills the session offers no skill tool at all.
        let runtime = TestRuntime::new().await;
        assert!(builder(&runtime, skills).build().get("skill").is_none());
    }

    #[tokio::test]
    async fn describe_renders_frontmatter_and_assets_and_reports_every_error() {
        let temp = tempfile::tempdir().unwrap();
        let skills = workspace_skills(temp.path()).await;
        let described = skills.describe(Shown::Paths).await;
        assert_eq!(described, Described::default());
        assert_eq!(described.text(), "skills (empty)\n");

        let root = temp.path().join(".agents/skills");
        for (name, text) in [
            (
                "good",
                "---\ndescription: Useful\nextra: [1, {two: null}]\n---\nBody",
            ),
            ("bad", "---\ndescription: [invalid]\n---\nBody"),
        ] {
            std::fs::create_dir_all(root.join(name).join("refs")).unwrap();
            std::fs::write(root.join(name).join("SKILL.md"), text).unwrap();
        }
        std::fs::write(root.join("good/refs/a\u{1b}.md"), "private").unwrap();
        std::os::unix::fs::symlink("/", root.join("good/link")).unwrap();
        // Unreadable directories are marked and reported; the rest is still listed.
        use std::os::unix::fs::PermissionsExt as _;
        let locked = ["locked", "sealed"].map(|name| root.join("good").join(name));
        for path in &locked {
            std::fs::create_dir(path).unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o000)).unwrap();
        }
        let is_root = crate::tests::as_root();
        let described = workspace_skills(temp.path())
            .await
            .describe(Shown::Paths)
            .await;
        let (text, errors) = (described.text(), described.errors);
        for path in &locked {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let mark = if is_root { "" } else { " [unreadable]" };
        for expected in [
            "good\n  source: ".to_owned(),
            "  description: Useful\n  frontmatter:\n    description: Useful\n    extra:\n"
                .to_owned(),
            format!(
                "  assets:\n    ├── locked/{mark}\n    ├── refs/\n    │   └── a\\u{{1b}}.md\n    \
                 ├── sealed/{mark}\n    └── link [symlink]\n"
            ),
        ] {
            assert!(text.contains(&expected), "missing {expected:?}: {text}");
        }
        assert!(!text.contains("private") && !text.contains("bad\n"));
        assert!(errors[0].contains("bad") && errors[0].contains("invalid YAML frontmatter"));
        if !is_root {
            assert_eq!(errors.len(), 3, "{errors:?}");
            assert!(errors[1].contains("good/locked") && errors[2].contains("good/sealed"));
        }

        // A root replaced after discovery is an error, never an empty listing.
        let skills = workspace_skills(temp.path()).await;
        std::fs::remove_dir_all(root.join("good")).unwrap();
        std::fs::write(root.join("good"), "not a directory").unwrap();
        let errors = skills.describe(Shown::Paths).await.errors;
        assert!(
            errors.iter().any(|error| error.contains("not a directory")),
            "{errors:?}"
        );
    }

    #[test]
    fn asset_syntax_is_confined_without_normalizing_spelling() {
        for value in ["", "/absolute", "a/../b"] {
            assert!(check_asset_syntax(value).is_err(), "{value:?}");
        }
        for value in ["./a//b", " leading ", "..."] {
            check_asset_syntax(value).unwrap();
        }
    }

    fn builder(runtime: &TestRuntime, skills: HostSkills) -> ToolRegistryBuilder {
        let mut builder = ToolRegistryBuilder::default();
        let root = Local::new(runtime.root.path().to_owned()).into();
        super::register(&mut builder, skills, runtime.store.clone(), root).unwrap();
        builder
    }

    #[tokio::test]
    async fn malformed_requests_never_authorize_and_assets_stay_confined() {
        use crate::tool::policy::{Approval, Policy};
        use skyhook_display::tool::policy::AuthorizationRequest;
        struct UnexpectedAuthorization;
        impl Policy for UnexpectedAuthorization {
            fn authorize(&self, _: AuthorizationRequest) -> Approval<'_> {
                panic!("malformed skill arguments must not request authorization");
            }
        }
        let runtime = TestRuntime::new().await;
        let agent = &runtime.agent;
        let skill = runtime.root.path().join(".agents/skills/mixed-assets");
        fs::create_dir_all(&skill).await.unwrap();
        fs::write(
            skill.join("SKILL.md"),
            "---\ndescription: Assets\n---\nBody",
        )
        .await
        .unwrap();
        let skills = workspace_skills(runtime.root.path()).await;
        let strict = runtime.executor_with_policy(
            builder(&runtime, skills.clone()),
            Arc::new(UnexpectedAuthorization),
        );
        let before = runtime.jobs.list(agent).await.unwrap().len();
        for args in [
            json!({"path":"."}),
            json!({"name":""}),
            json!({"name":1}),
            json!({"name":" \t\n"}),
            json!({"name":"mixed-assets", "path":""}),
            json!({"name":"mixed-assets", "path":"references/note.txt", "to":"copied"}),
        ] {
            let error = strict.run_host(agent, "skill", args).await.unwrap_err();
            assert_matches!(error.diagnostic().cause, Cause::InvalidArguments(_));
        }
        assert_eq!(runtime.jobs.list(agent).await.unwrap().len(), before);

        let executor = runtime.executor(builder(&runtime, skills));
        for path in ["../mixed-assets/SKILL.md", "/etc/passwd"] {
            let args = json!({"name":"mixed-assets", "path":path});
            assert!(
                executor.run_host(agent, "skill", args).await.is_err(),
                "{path}"
            );
        }
    }

    #[tokio::test]
    async fn symlink_discovery_does_not_allow_asset_escape() {
        use std::os::unix::fs::symlink;
        let runtime = TestRuntime::new().await;
        let root = runtime.root.path().join(".agents/skills/demo");
        fs::create_dir_all(&root).await.unwrap();
        fs::write(root.join("SKILL.md"), "# Demo\nSafe instructions.")
            .await
            .unwrap();
        fs::write(runtime.root.path().join("secret"), "outside")
            .await
            .unwrap();
        symlink(runtime.root.path().join("secret"), root.join("escape")).unwrap();
        symlink("SKILL.md", root.join("inside")).unwrap();
        symlink(".", root.join("loop")).unwrap();
        let skills = workspace_skills(runtime.root.path()).await;
        let executor = runtime.executor(builder(&runtime, skills));
        let skill = async |args| executor.run_host(&runtime.agent, "skill", args).await;
        let listed = skill(json!({"name":"demo"})).await.unwrap();
        assert_eq!(
            listed.output.value["assets"],
            "├── escape [symlink]\n├── inside [symlink]\n└── loop [symlink]"
        );
        assert!(
            skill(json!({"name":"demo", "path":"escape"}))
                .await
                .is_err()
        );
        let loaded = skill(json!({"name":"demo", "path":"inside"}))
            .await
            .unwrap();
        assert_eq!(loaded.output.value["kind"], "text");
    }

    /// A skill asked for by name is admitted as discovery admits it, whatever its
    /// directory holds beside it: under the name its entry has, a link's its own, and no
    /// other, whichever names its file system takes for that entry.
    #[tokio::test]
    async fn a_named_skill_is_read_without_the_others_of_its_directory() {
        let temp = tempfile::tempdir().unwrap();
        let wanted = temp.path().join("wanted");
        fs::create_dir_all(&wanted).await.unwrap();
        fs::write(wanted.join(INSTRUCTIONS_FILE), "# Wanted\n\nprose")
            .await
            .unwrap();
        fs::create_dir(temp.path().join("empty")).await.unwrap();
        std::os::unix::fs::symlink("wanted", temp.path().join("linked")).unwrap();
        let named = async |name: &str| {
            let skills = HostSkills::named(temp.path(), name).await;
            let kept = skills.skills().map(|skill| skill.name().to_owned());
            let skipped = skills.warnings().iter().map(|warning| warning.path.clone());
            (Vec::from_iter(kept), Vec::from_iter(skipped))
        };
        for listed in ["wanted", "linked"] {
            assert_eq!(named(listed).await, (vec![listed.to_owned()], vec![]));
        }
        let skipped = format!("empty/{INSTRUCTIONS_FILE}");
        assert_eq!(named("empty").await, (vec![], vec![skipped]));
        for unlisted in ["WANTED", "absent"] {
            assert_eq!(named(unlisted).await, (vec![], vec![]), "{unlisted}");
        }
    }

    /// A skill asked for by name is found among the names its directory lists, with no
    /// entry beside it inspected: one that cannot be, its path longer than the system
    /// takes, keeps nobody from the skill.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_named_skill_is_found_beside_an_entry_that_cannot_be_inspected() {
        let temp = tempfile::tempdir().unwrap();
        let mut directory = temp.path().to_owned();
        while directory.as_os_str().len() < 3840 {
            directory.push("d".repeat(200));
        }
        let wanted = directory.join("wanted");
        fs::create_dir_all(&wanted).await.unwrap();
        fs::write(wanted.join(INSTRUCTIONS_FILE), "# Wanted\n\nprose")
            .await
            .unwrap();
        // Too long to name where it is, the entry is made through a link to its directory.
        let (link, beside) = (temp.path().join("link"), "b".repeat(255));
        std::os::unix::fs::symlink(&directory, &link).unwrap();
        fs::create_dir(link.join(&beside)).await.unwrap();
        assert!(fs::symlink_metadata(directory.join(&beside)).await.is_err());

        let skills = HostSkills::named(&directory, "wanted").await;
        let kept = Vec::from_iter(skills.skills().map(|skill| skill.name().to_owned()));
        assert_eq!(kept, ["wanted"]);
    }

    /// The workspace's skills are read through the root and the host's where the host
    /// keeps them; a caller names a skill, never where it comes from.
    #[tokio::test]
    async fn nearest_skill_wins_and_its_location_sources_asset_copies() {
        let runtime = TestRuntime::new().await;
        let user = runtime.root.path().join("user-skills");
        let outer = runtime.root.path().join("project");
        let workspace = outer.join("workspace");
        for (skills_root, name, marker) in [
            (user.clone(), "common", "user"),
            (user.clone(), "own", "host"),
            (outer.join(".agents/skills"), "common", "outer"),
            (workspace.join(".agents/skills"), "common", "nearest"),
        ] {
            let skill = skills_root.join(name);
            std::fs::create_dir_all(&skill).unwrap();
            std::fs::write(skill.join("SKILL.md"), format!("# Common\n\n{marker}")).unwrap();
            std::fs::write(skill.join("asset.bin"), marker.as_bytes()).unwrap();
            std::fs::write(skill.join(" asset "), "spaced content").unwrap();
        }
        let workspace = std::fs::canonicalize(workspace).unwrap();
        let root = Local::new(workspace.clone());
        let skills = HostSkills::kept([user.clone()])
            .await
            .with_workspace(&root)
            .await;
        let location =
            skyhook_tools::target::ExecutionLocation::root(crate::tests::text(&workspace));
        let mut builder = builder(&runtime, skills);
        crate::tool::target_tools::register(&mut builder).unwrap();
        let executor = runtime.executor(builder).with_location(location);
        let skill = async |args| {
            executor
                .run_host(&runtime.agent, "skill", args)
                .await
                .unwrap()
        };
        // The host skill tool is always read-only.
        let capabilities = executor.registry().get("skill").unwrap().capabilities();
        assert_eq!(capabilities, vec![Capability::Read]);
        let listed = skill(json!({})).await;
        assert_eq!(
            listed.output.value,
            json!({"kind":"list", "skills":[
                {"name":"common", "description":"nearest"},
                {"name":"own", "description":"host"},
            ]})
        );
        let own = skill(json!({"name":"own"})).await.output.value;
        let kept = std::fs::canonicalize(user.join("own")).unwrap();
        assert_eq!(
            (&own["location"], &own["assets"]),
            (&json!({"path": kept}), &json!("├──  asset \n└── asset.bin"))
        );
        let asset = skill(json!({"name":"own","path":"asset.bin"})).await;
        assert_eq!(asset.output.value["content"], "host");
        let loaded = skill(json!({"name":"common"})).await;
        assert!(
            loaded.output.value["content"]
                .as_str()
                .unwrap()
                .contains("nearest")
        );
        // The target is named only for callers that can select targets, and a
        // remote caller that cannot gets no location at all.
        let nearest = workspace.join(".agents/skills/common");
        let path = nearest.to_str().unwrap();
        assert_eq!(loaded.output.value["location"], json!({"path":path}));
        let mut targets = CapabilitySet::default();
        targets.insert(Capability::Targets);
        let agent = &runtime.agent;
        let location = async |executor: crate::tool::executor::ToolExecutor| {
            let args = json!({"name":"common"});
            let loaded = executor.run_host(agent, "skill", args).await.unwrap();
            loaded.output.value.get("location").cloned()
        };
        assert_eq!(
            location(executor.clone().with_capabilities(targets)).await,
            Some(json!({"path":path, "target":"root"}))
        );
        let remote = skyhook_tools::target::ExecutionLocation {
            target: "remote".parse().unwrap(),
            workspace: crate::tests::text(&workspace),
        };
        assert_eq!(location(executor.clone().with_location(remote)).await, None);
        let source = nearest.join("asset.bin");
        let copy = json!({"from":{"path":source.to_str().unwrap()}, "to":{"path":"copied.bin"}});
        let copied = executor
            .run_host(&runtime.agent, "copy", copy)
            .await
            .unwrap();
        assert_eq!(copied.output.value["bytes"], 7);
        assert_eq!(
            std::fs::read(workspace.join("copied.bin")).unwrap(),
            b"nearest"
        );
        // Spaced asset spellings round-trip untrimmed.
        let loaded = skill(json!({"name":"common","path":" asset "}))
            .await
            .output
            .value;
        assert_eq!(
            (&loaded["kind"], &loaded["content"]),
            (&json!("text"), &json!("spaced content"))
        );
        let large = std::fs::File::create(nearest.join("large.bin")).unwrap();
        large.set_len(MAX_ASSET_BYTES + 1).unwrap();
        std::fs::write(
            nearest.join("large.txt"),
            "a".repeat(MAX_TEXT_BYTES as usize + 1),
        )
        .unwrap();
        let reader = executor
            .clone()
            .with_capabilities([Capability::Read].into_iter().collect());
        for caller in [executor, reader] {
            let surface = caller.surface_for_agent(agent);
            let can_copy = surface.get("copy").is_some();
            let skill = surface.offered("skill").unwrap();
            assert_eq!(skill.description.contains("copy"), can_copy);
            for path in ["large.bin", "large.txt"] {
                let error = caller
                    .run_host(agent, "skill", json!({"name":"common","path":path}))
                    .await
                    .unwrap_err();
                assert_matches!(error.diagnostic().cause, Cause::Message(text)
                    if text.contains("exceeds") && text.contains("copy") == can_copy);
            }
        }
    }
}
