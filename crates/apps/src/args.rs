//! Syntax-only CLI admission, shared by the binaries. Paths and inputs remain unread until
//! their session starts.
use crate::batch::BatchRequest;
use crate::config::ConfigFile;
use crate::dump::DumpRequest;
use crate::stats::{StatsRequest, StatsTarget};
use crate::tui::InteractiveRequest;
use clap::builder::{PossibleValuesParser, TypedValueParser};
use clap::{ArgMatches, CommandFactory, FromArgMatches, Parser, Subcommand, ValueEnum};
use skyhook::launch::request::{ExecutionRequest, InitialInput};
use skyhook::product::Product;
use skyhook_base::enums::NamedEnum;
use skyhook_display::config::delegation::{DelegationName, ModelChoice};
use skyhook_display::config::mode::ModeName;
use skyhook_display::identity::SessionId;
use skyhook_display::product::{Profile, RootMode};
use skyhook_display::provider::model::{ModelRef, ProviderName};
use skyhook_display::tool::policy::{
    Capability, CapabilitySet, InvalidCapability, ModeCapabilities, UnknownCapability,
};
use std::path::{Path, PathBuf};

/// Session options belong to session execution only: a subcommand takes just its own.
#[derive(Parser)]
#[group(skip)]
#[command(
    version,
    args_conflicts_with_subcommands = true,
    disable_help_subcommand = true
)]
struct Args<A: clap::Args = NoArgs, C: Subcommand = NoCommand> {
    #[command(subcommand)]
    command: Option<Command<A, C>>,
    #[command(flatten)]
    session: SessionArgs<A>,
    /// Attach to the server of the daemon whose file this is, through that daemon's key,
    /// whatever the configuration says.
    #[arg(long, global = true, value_name = "FILE")]
    attach: Option<PathBuf>,
}

// A doc comment here would replace the description of the command it augments.
#[derive(clap::Args)]
#[group(skip)]
struct Mode {
    /// Start a new session in this mode. With --resume, change mode on the next
    /// prompt; cannot be combined with both --resume and --script.
    #[arg(long, value_name = "NAME")]
    mode: Option<ModeName>,
}

/// What a session runs with, in the terminal or as a batch job.
#[derive(clap::Args)]
#[group(skip)]
#[command(group = clap::ArgGroup::new("new").multiple(true).conflicts_with("resume"))]
struct SessionArgs<A: clap::Args> {
    #[command(flatten)]
    product: A,
    #[command(flatten)]
    config: SourceArgs,
    /// Resume an existing session id.
    #[arg(long)]
    resume: Option<SessionId>,
    /// Select the root model for a new session; a resumed session
    /// switches its root to it before anything runs, a prompt or script included.
    #[arg(short = 'm', long = "model", value_name = "PROVIDER/MODEL")]
    model: Option<ModelRef>,
    /// Select a delegation for a new session: its model for the root, and
    /// its models for children; a resumed session switches its root to it before
    /// anything runs, a prompt or script included.
    #[arg(long = "delegation", value_name = "NAME", conflicts_with = "model")]
    delegation: Option<DelegationName>,
    /// Attach images to the first prompt.
    #[arg(long = "image", requires = "prompt", conflicts_with = "script")]
    images: Vec<PathBuf>,
    /// Submit this initial prompt.
    #[arg(short, long, conflicts_with = "script", group = "input")]
    prompt: Option<String>,
    /// Run this JavaScript workflow.
    #[arg(
        short,
        long,
        value_name = "PATH",
        conflicts_with = "prompt",
        group = "input"
    )]
    script: Option<PathBuf>,
    /// Remove these comma-separated policy capabilities from every mode of a new session.
    #[arg(
        long,
        value_name = "LIST",
        value_parser = |value: &str| parse_capabilities(value, &skyhook::product::Skyhook.profile()),
        conflicts_with = "resume"
    )]
    block_capabilities: Option<ModeCapabilities>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum DumpKind {
    Config,
    Skills,
}

/// How a session's report is formatted.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum StatsFormat {
    /// The agent, model, and tool tables as a Markdown document.
    Markdown,
    /// The agent tree with each agent's figures on its line.
    Tree,
    /// Every figure, including per-agent tool breakdowns.
    Json,
}

/// The capabilities `value` lists, by commas, as a mode of `profile`'s product may list them,
/// and none its root cannot run without. A name that is none of those is told what is.
fn parse_capabilities(value: &str, profile: &Profile) -> Result<ModeCapabilities, String> {
    let blockable = |name: String| {
        let mut unknown = UnknownCapability::named(name, &profile.capabilities);
        let alone = |capability: &Capability| CapabilitySet::from_iter([capability.clone()]);
        let blocks =
            |set: CapabilitySet| set.try_into().is_ok_and(|set| profile.blocks(&set).is_ok());
        unknown.valid.retain(|capability| blocks(alone(capability)));
        unknown.to_string()
    };
    let names = value.split(',').filter(|_| !value.is_empty());
    let listed = names.map(|name| match name.trim().parse::<Capability>() {
        Err(InvalidCapability::Unknown(unknown)) => Err(blockable(unknown.name)),
        parsed => parsed.map_err(|invalid| invalid.to_string()),
    });
    let listed = listed.collect::<Result<CapabilitySet, _>>()?;
    if let Some(unknown) = UnknownCapability::among(listed.iter(), &profile.capabilities).next() {
        return Err(blockable(unknown.name));
    }
    let blocked = ModeCapabilities::try_from(listed).map_err(|listed| listed.to_string())?;
    profile
        .blocks(&blocked)
        .map_err(|required| required.to_string())?;
    Ok(blocked)
}

#[derive(Subcommand)]
enum Command<A: clap::Args, C: Subcommand> {
    #[command(flatten)]
    Product(C),
    /// Run one prompt or script without terminal interaction, printing the session id.
    /// Uses configured defaults or explicit choices for new sessions, never terminal preferences.
    Batch {
        #[command(flatten)]
        session: SessionArgs<A>,
    },
    /// Manage provider credentials.
    Auth {
        #[command(subcommand)]
        command: AuthCommand,
    },
    /// Inspect effective config (default) or loaded skills without starting a session.
    /// The config dump takes the product's session options and shows what a session
    /// started with them would run with.
    #[command(group = clap::ArgGroup::new("new").multiple(true))]
    Dump {
        #[arg(value_enum, default_value = "config")]
        what: DumpKind,
        #[command(flatten)]
        product: A,
        #[command(flatten)]
        config: SourceArgs,
    },
    /// Register this command line with the server its configuration file's `server`
    /// names, as a client of your account, by your account's enrolment token.
    Register {
        /// Read `server` from this YAML config instead of the user config.
        #[arg(short, long)]
        config: Option<PathBuf>,
        // A command line registers by its own configuration, through no daemon's key: in
        // the global `--attach`'s place, this refuses it as clap refuses any argument a
        // command does not take.
        #[arg(
            long,
            hide = true,
            value_name = "FILE",
            value_parser = clap::builder::UnknownArgumentValueParser::suggest_arg("--config")
        )]
        attach: Option<String>,
    },
    /// Report a saved session's token usage, model requests, delegation, and tool calls.
    Stats {
        /// The session id, as printed by a headless run or listed by --list.
        #[arg(required_unless_present = "list", conflicts_with = "list")]
        session: Option<SessionId>,
        /// List the workspace's sessions with their totals instead.
        #[arg(short, long, conflicts_with = "format")]
        list: bool,
        /// Workspace whose session history holds the session.
        #[arg(short, long, default_value = ".")]
        workspace: PathBuf,
        /// Machine-readable output; omitted, the tables are rendered for reading.
        #[arg(short, long, value_enum)]
        format: Option<StatsFormat>,
    },
}
/// A configured provider whose credentials Skyhook manages.
#[derive(clap::Args)]
#[group(skip)]
pub struct AuthTarget {
    /// The provider's name in the configuration.
    pub(crate) provider: ProviderName,
    #[command(flatten)]
    pub(crate) source: SourceArgs,
}

#[derive(Subcommand)]
pub enum AuthCommand {
    /// Sign in using a browser, or the public device flow on a headless machine.
    Login {
        #[command(flatten)]
        target: AuthTarget,
        #[arg(long)]
        headless: bool,
    },
    /// Inspect managed credentials without displaying tokens.
    Status {
        #[command(flatten)]
        target: AuthTarget,
        /// Also present them to the service, in a request that spends no quota.
        #[arg(long)]
        check: bool,
    },
}

/// Configuration discovery, shared by execution, config inspection and login.
#[derive(clap::Args)]
#[group(skip)]
pub struct SourceArgs {
    /// Workspace whose `.skyhook/config.yaml` overlays the user config; sessions' coding tools work in it.
    #[arg(short, long, default_value = ".")]
    pub(crate) workspace: PathBuf,
    /// Use only this YAML config, regardless of extension; disable user/workspace discovery and merging.
    #[arg(short, long)]
    pub(crate) config: Option<PathBuf>,
}

/// A product's session options as its command line gives them, choosing `L` for a launch.
/// One in the `new` group applies to a new session only, so it conflicts with `--resume`.
pub trait ProductArgs<L> {
    /// The file the product's settings are layered from as `config.yaml` is, if it has
    /// one; what it reads and refuses is reported after the main configuration's.
    const SETTINGS: Option<ConfigFile> = None;

    /// The one settings file the command line names, read in place of the discovered ones.
    fn settings(&self) -> Option<&Path> {
        None
    }

    fn launch(self) -> L;
}

/// Product options/subcommands for a binary that adds none.
#[derive(clap::Args)]
pub struct NoArgs {}
impl ProductArgs<()> for NoArgs {
    fn launch(self) {}
}
#[derive(clap::Subcommand)]
pub enum NoCommand {}

/// Parse a product option into a [`NamedEnum`], offering its spellings as the possible values.
pub fn named<T: NamedEnum + Send + Sync>() -> impl TypedValueParser<Value = T> {
    PossibleValuesParser::new(T::NAMES).map(|name| T::parse(&name).expect("a possible value"))
}

/// What the command line asked for: a product command `C`, a shared command, or a session
/// with the product's options as it gave them, `A`.
pub enum Invocation<C, A> {
    Product(C),
    Auth(AuthCommand),
    Dump(DumpRequest<A>),
    Register(Option<PathBuf>),
    Stats(StatsRequest),
    Batch(BatchRequest<A>),
    Interactive(InteractiveRequest<A>),
}

impl<C, A> Invocation<C, A> {
    fn source(&self) -> Option<&SourceArgs> {
        match self {
            Self::Auth(AuthCommand::Login { target, .. } | AuthCommand::Status { target, .. }) => {
                Some(&target.source)
            }
            Self::Dump(DumpRequest::Config { config, .. }) => Some(config),
            Self::Batch(request) => Some(&request.config),
            Self::Interactive(request) => Some(&request.config),
            Self::Dump(DumpRequest::Skills(_))
            | Self::Stats(_)
            | Self::Register(_)
            | Self::Product(_) => None,
        }
    }

    /// The configuration file the command line names, if any.
    pub fn config(&self) -> Option<&Path> {
        match self {
            Self::Register(config) => config.as_deref(),
            _ => self.source()?.config.as_deref(),
        }
    }

    /// The workspace the command line names, except for a product's own command.
    pub fn workspace(&self) -> Option<&Path> {
        Some(match self {
            Self::Dump(DumpRequest::Skills(workspace)) => workspace,
            Self::Stats(request) => &request.workspace,
            _ => &self.source()?.workspace,
        })
    }
}

/// What the command line asked for, and the daemon's file it names to attach through, if
/// it names one.
pub struct Invoked<C, A> {
    pub invocation: Invocation<C, A>,
    pub attach: Option<PathBuf>,
}

/// The process's command line for `product`, whose session options are `A` and whose own
/// commands are `C`, described by `about`; help, version and syntax errors exit here.
///
/// `Product::profile` and clap's value parsers must not write stdout or start threads: the
/// invocation's `.env` is loaded after this.
pub fn parse<A, C, P>(product: &P, about: &'static str) -> Invoked<C, A>
where
    A: clap::Args,
    C: Subcommand,
    P: Product,
{
    parse_from::<A, C, P>(product, about, std::env::args_os()).unwrap_or_else(|error| error.exit())
}

fn parse_from<A, C, P>(
    product: &P,
    about: &'static str,
    args: impl IntoIterator<Item = impl Into<std::ffi::OsString> + Clone>,
) -> Result<Invoked<C, A>, clap::Error>
where
    A: clap::Args,
    C: Subcommand,
    P: Product,
{
    let profile = product.profile();
    // What a session's modes may list is the product's to declare, and what its root
    // cannot run without is never blocked.
    let blocking = profile.clone();
    let blocks = move |argument: clap::Arg| {
        let profile = blocking.clone();
        argument.value_parser(move |value: &str| parse_capabilities(value, &profile))
    };
    let mut command = Args::<A, C>::command()
        .name(profile.name().to_owned())
        .about(about)
        .mut_arg("block_capabilities", blocks.clone())
        .mut_subcommand("batch", |batch| batch.mut_arg("block_capabilities", blocks));
    if profile.root_mode == RootMode::Switchable {
        command = <Mode as clap::Args>::augment_args(command)
            .mut_subcommand("batch", <Mode as clap::Args>::augment_args);
    }
    let matches = command.try_get_matches_from_mut(args)?;
    let attach = selected(&matches, "attach");
    let invocation = invoked(&matches)?;
    Ok(Invoked { invocation, attach })
}

/// What `matches`, of the whole command line, ask for.
fn invoked<A: clap::Args, C: Subcommand>(
    matches: &ArgMatches,
) -> Result<Invocation<C, A>, clap::Error> {
    if let Some((_, sub)) = matches.subcommand() {
        admit_command(Command::from_arg_matches(matches)?, sub)
    } else {
        let session = SessionArgs::<A>::from_arg_matches(matches)?;
        let mode = session.mode(matches)?;
        let (config, (execution, choice), blocked, input, options) = session.into_request();
        Ok(Invocation::Interactive(InteractiveRequest {
            config,
            execution,
            choice,
            mode,
            blocked,
            input,
            options,
        }))
    }
}

/// What the command line gave for `id`, if the command offers it.
fn selected<T: Clone + Send + Sync + 'static>(matches: &ArgMatches, id: &str) -> Option<T> {
    matches.try_get_one(id).ok().flatten().cloned()
}

fn conflict(message: &str) -> clap::Error {
    clap::Error::raw(clap::error::ErrorKind::ArgumentConflict, message)
}

/// The product options the command line gave, as it spells them, which clap cannot
/// tie to a subcommand's own value for a generic product.
fn given<A: clap::Args>(matches: &ArgMatches) -> Vec<String> {
    let product = A::augment_args(clap::Command::new("product"));
    let given = product.get_arguments().filter(|argument| {
        matches
            .try_get_raw(argument.get_id().as_str())
            .is_ok_and(|_| {
                matches.value_source(argument.get_id().as_str())
                    == Some(clap::parser::ValueSource::CommandLine)
            })
    });
    let spelled = given.map(|argument| match argument.get_long() {
        Some(long) => format!("--{long}"),
        None => argument.get_id().to_string(),
    });
    spelled.collect()
}

/// `matches` are the command's own. Only the commands that start or inspect a session
/// take product session options.
fn admit_command<A: clap::Args, C: Subcommand>(
    command: Command<A, C>,
    matches: &ArgMatches,
) -> Result<Invocation<C, A>, clap::Error> {
    use Invocation as Inv;
    // Clap enforces the external grammar; only the supplemental conflicts
    // that it cannot express are checked here.
    match command {
        Command::Product(command) => Ok(Inv::Product(command)),
        Command::Auth { command } => Ok(Inv::Auth(command)),
        Command::Register { config, attach: _ } => Ok(Inv::Register(config)),
        Command::Dump {
            what: DumpKind::Skills,
            config,
            product: _,
        } => {
            if config.config.is_some() || !given::<A>(matches).is_empty() {
                return Err(conflict(
                    "dump skills uses skill discovery, not --config or session options",
                ));
            }
            Ok(Inv::Dump(DumpRequest::Skills(config.workspace)))
        }
        Command::Dump {
            what: DumpKind::Config,
            config,
            product,
        } => Ok(Inv::Dump(DumpRequest::Config {
            config,
            options: product,
            given: given::<A>(matches),
        })),
        Command::Stats {
            session,
            list: _,
            workspace,
            format,
        } => {
            let target = match session {
                Some(session) => StatsTarget::Session(session, format),
                None => StatsTarget::List,
            };
            Ok(Inv::Stats(StatsRequest { target, workspace }))
        }
        Command::Batch { session } => {
            let mode = session.mode(matches)?;
            let (config, (execution, choice), blocked, input, options) = session.into_request();
            let input = input.ok_or_else(|| {
                clap::Error::raw(
                    clap::error::ErrorKind::MissingRequiredArgument,
                    "batch requires --prompt or --script\n",
                )
            })?;
            Ok(Inv::Batch(BatchRequest {
                config,
                execution,
                choice,
                mode,
                blocked,
                input,
                options,
            }))
        }
    }
}

impl<A: clap::Args> SessionArgs<A> {
    fn mode(&self, matches: &ArgMatches) -> Result<Option<ModeName>, clap::Error> {
        let mode = selected(matches, "mode");
        if self.resume.is_some() && mode.is_some() && self.script.is_some() {
            return Err(conflict(
                "--mode cannot be used with --resume and --script together: \
                 a resumed session changes mode with its next prompt",
            ));
        }
        Ok(mode)
    }

    /// The request, with what it blocks: nothing where the command line names nothing.
    fn into_request(
        self,
    ) -> (
        SourceArgs,
        (ExecutionRequest, Option<ModelChoice>),
        ModeCapabilities,
        Option<InitialInput>,
        A,
    ) {
        // Clap rejects both together: `--prompt` is `conflicts_with = "script"`.
        let input = match self.prompt {
            Some(text) => Some(InitialInput::Prompt {
                text,
                images: self.images,
            }),
            None => self.script.map(InitialInput::Script),
        };
        let request = ExecutionRequest {
            resume: self.resume,
        };
        let blocked = self.block_capabilities.unwrap_or(ModeCapabilities::empty());
        let delegation = self.delegation.map(ModelChoice::Delegation);
        let request = (request, delegation.or(self.model.map(ModelChoice::Model)));
        (self.config, request, blocked, input, self.product)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    const ID: &str = "00000000000000000000000000000001";

    /// Skyhook's invocation for `args`.
    pub(crate) fn invocation<T: Into<std::ffi::OsString> + Clone>(
        args: impl IntoIterator<Item = T>,
    ) -> Result<Invocation<NoCommand, NoArgs>, clap::Error> {
        parse_from::<NoArgs, NoCommand, _>(&skyhook::product::Skyhook, "", args)
            .map(|invoked| invoked.invocation)
    }

    fn parse(args: &[&str]) -> Option<Args> {
        Args::try_parse_from(std::iter::once(&"skyhook").chain(args)).ok()
    }

    /// The daemon's file to attach through is named with any command but `register`, as a
    /// session's options are, and nothing names none.
    #[test]
    fn a_daemons_file_to_attach_through_is_named_beside_any_command() {
        let parsed = |args: &[&str]| {
            let args = [&["skyhook"], args].concat();
            parse_from::<NoArgs, NoCommand, _>(&skyhook::product::Skyhook, "", args)
        };
        let attach = |args: &[&str]| parsed(args).unwrap().attach;
        let file = Some(PathBuf::from("/run/user/1000/skyhook/daemons/key"));
        let named = "/run/user/1000/skyhook/daemons/key";
        assert_eq!(attach(&["--attach", named]), file);
        assert_eq!(attach(&["stats", "--list", "--attach", named]), file);
        assert_eq!(attach(&["batch", "-p", "x", "--attach", named]), file);
        assert_eq!(attach(&["dump", "--attach", named]), file);
        assert_eq!(attach(&["stats", "--list"]), None);
        let register = parsed(&["register", "--attach", named])
            .err()
            .map(|error| error.kind());
        assert_eq!(register, Some(clap::error::ErrorKind::UnknownArgument));
    }

    #[test]
    fn auth_batch_and_permission_arguments_parse_or_are_rejected() {
        let command = |args: &[&str]| parse(args).unwrap().command;
        assert!(matches!(
            command(&["auth", "login", "work", "--headless"]),
            Some(Command::Auth {
                command: AuthCommand::Login { headless: true, .. }
            })
        ));
        let Some(Command::Auth { command: status }) =
            command(&["auth", "status", "work", "-w", "w"])
        else {
            panic!("auth invocation");
        };
        let AuthCommand::Status { target, .. } = status else {
            panic!("status invocation");
        };
        assert_eq!(target.provider.as_str(), "work");
        assert_eq!(target.source.workspace, Path::new("w"));
        assert!(command(&["--prompt", "hello"]).is_none());
        // A batch job takes exactly one input; blocked capabilities must be real ones.
        let block = "--block-capabilities";
        for (args, valid) in [
            (&["batch"][..], false),
            (&["batch", "-p", "hello"], true),
            (&["batch", "-s", "run.js"], true),
            (&["batch", "-p", "hello", "-s", "run.js"], false),
            (&["batch", "-p", "x", "--mode", "readonly"], true),
            (&["batch", "-p", "x", "--mode", "m", block, "exec"], true),
            (&["--mode", "readonly", "-p", "hello"], true),
            (&["--mode", "readonly", "batch", "-p", "hello"], false),
            (
                &["batch", "--resume", ID, "--model", "p/m", "-s", "x"],
                true,
            ),
            (&["batch", "-p", "x", "--delegation", "deep"], true),
            (&["--delegation", "deep", "--model", "p/m"], false),
            (
                &["batch", "-p", "x", "--model", "p/m", "--delegation", "deep"],
                false,
            ),
        ] {
            let parsed = invocation(std::iter::once(&"skyhook").chain(args));
            assert_eq!(parsed.is_ok(), valid, "{args:?}");
        }
        // A resumed session changes mode with a prompt, not with a script.
        for command in [&["skyhook"][..], &["skyhook", "batch"]] {
            let parse = |args: &[&str]| invocation([command, &["--mode", "m"], args].concat());
            assert!(parse(&["-s", "x"]).is_ok());
            assert!(parse(&["--resume", ID, "-p", "x"]).is_ok());
            let conflict = parse(&["--resume", ID, "-s", "x"]).err().unwrap();
            assert_eq!(conflict.kind(), clap::error::ErrorKind::ArgumentConflict);
        }
        let batch = |args: &[&str]| match invocation([&["skyhook"], args].concat()) {
            Ok(Invocation::Batch(request)) => request,
            _ => panic!("batch invocation"),
        };
        // Every product's terminal and batch block, for a new session, what a mode of the
        // product may list, and nothing where the command line names nothing.
        let security = |args: Vec<String>| {
            parse_from::<NoArgs, NoCommand, _>(&skyhook_security::Security, "", args)
                .map(|invoked| invoked.invocation)
        };
        let sessions = [&["p", "batch", "-p", "x"][..], &["p"]];
        type Parse = fn(Vec<String>) -> Result<Invocation<NoCommand, NoArgs>, clap::Error>;
        let products: [(Parse, bool); 2] = [(invocation::<String>, false), (security, true)];
        for (parse, declares) in products {
            for session in sessions {
                let blocked = |args: &[&str]| {
                    let args = session.iter().chain(args);
                    parse(args.map(ToString::to_string).collect())
                };
                let blocked = |args: &[&str]| match blocked(args) {
                    Ok(Invocation::Batch(BatchRequest { blocked, .. }))
                    | Ok(Invocation::Interactive(InteractiveRequest { blocked, .. })) => {
                        Ok(Vec::from_iter(blocked.iter().cloned()))
                    }
                    Ok(_) => panic!("a session's invocation"),
                    Err(error) => Err(error.kind()),
                };
                assert_eq!(blocked(&[]), Ok(Vec::new()));
                assert_eq!(blocked(&["--block-capabilities="]), Ok(Vec::new()));
                assert_eq!(
                    blocked(&[block, "mcp,exec,targets"]),
                    Ok(vec![Capability::Exec, Capability::Targets, Capability::Mcp])
                );
                for refused in ["read,typo", "read,", "interactive", "foo.bar"] {
                    let refused = blocked(&[block, refused]);
                    assert_eq!(refused, Err(clap::error::ErrorKind::ValueValidation));
                }
                assert_eq!(blocked(&[block, "security.live"]).is_ok(), declares);
                // What a product's root cannot run without is refused.
                let required = blocked(&[block, "exec,agents"]).err();
                let refused = declares.then_some(clap::error::ErrorKind::ValueValidation);
                assert_eq!(required, refused);
                let resumed = blocked(&["--resume", ID, block, "exec"]);
                assert_eq!(resumed, Err(clap::error::ErrorKind::ArgumentConflict));
            }
        }
        // A name the flag does not know is told the names it accepts for the product.
        let typo = ["p", "batch", "-p", "x", block, "typo"].map(String::from);
        let refused = security(typo.into()).err().unwrap().to_string();
        let offered = refused
            .lines()
            .next()
            .unwrap()
            .split("expected one of ")
            .nth(1);
        let offered = Vec::from_iter(
            offered
                .unwrap()
                .split(", ")
                .map(|name| name.trim_matches('`')),
        );
        assert_eq!(
            offered,
            ["exec", "network", "targets", "mcp", "security.live"]
        );
        let request = batch(&["batch", "-p", "x", "--mode", "m"]);
        assert_eq!(request.mode.unwrap().as_str(), "m");
        let request = batch(&["batch", "-s", "x"]);
        assert!(request.mode.is_none() && request.blocked == ModeCapabilities::empty());
        assert!(matches!(
            invocation(["skyhook", "--mode", "m"]),
            Ok(Invocation::Interactive(request)) if request.mode.as_ref().is_some_and(|mode| mode.as_str() == "m")
        ));
        // A model is named where it is given: an unqualified name says how.
        assert!(matches!(
            invocation(["skyhook", "-m", "local/first"]),
            Ok(Invocation::Interactive(request))
                if request.choice == Some(ModelChoice::Model("local/first".parse().unwrap()))
        ));
        assert!(matches!(
            invocation(["skyhook", "--delegation", "deep"]),
            Ok(Invocation::Interactive(request))
                if request.choice == Some(ModelChoice::Delegation("deep".parse().unwrap()))
        ));
        let Err(unqualified) = invocation(["skyhook", "batch", "-p", "x", "-m", "first"]) else {
            panic!("an unqualified model is rejected");
        };
        let unqualified = unqualified.to_string();
        assert!(
            unqualified.contains("a model is named provider/model"),
            "{unqualified}"
        );
    }

    #[test]
    fn dump_and_stats_subcommands_take_only_their_own_options() {
        for (args, expected) in [
            (&["dump"][..], DumpKind::Config),
            (&["dump", "config"], DumpKind::Config),
            (&["dump", "skills", "-w", "w"], DumpKind::Skills),
        ] {
            assert!(matches!(
                parse(args).unwrap().command,
                Some(Command::Dump { what, .. }) if what == expected
            ));
        }
        // Session options are rejected around a subcommand, not silently ignored.
        for extra in [
            &["--prompt", "hello"][..],
            &["--script", "run.js"],
            &["--model", "local/first"],
            &["--resume", ID],
            &["auth", "status", "codex"],
        ] {
            assert!(parse(&[&["dump", "config"], extra].concat()).is_none());
            assert!(parse(&[extra, &["dump", "config"]].concat()).is_none());
        }
        assert!(parse(&["--workspace", "w", "dump"]).is_none());
        assert!(parse(&["batch", "-p", "x", "dump"]).is_none());
        assert!(invocation(["skyhook", "dump", "--block-capabilities", "read"]).is_err());
        assert!(parse(&["dump", "unknown"]).is_none());
        assert!(invocation(["skyhook", "dump", "skills", "--config", "other.yaml"]).is_err());
        let stats = |args: &[&str]| match invocation([&["skyhook", "stats"], args].concat()) {
            Ok(Invocation::Stats(request)) => request,
            _ => panic!("stats invocation"),
        };
        let session = |format| StatsTarget::Session(ID.parse().unwrap(), format);
        let request = stats(&[ID]);
        assert_eq!(request.target, session(None));
        assert_eq!(request.workspace, Path::new("."));
        let request = stats(&[ID, "-w", "w", "-f", "json"]);
        assert_eq!(request.workspace, Path::new("w"));
        assert_eq!(request.target, session(Some(StatsFormat::Json)));
        assert_eq!(
            stats(&["--format", "tree", ID]).target,
            session(Some(StatsFormat::Tree))
        );
        assert_eq!(
            stats(&[ID, "--format", "markdown"]).target,
            session(Some(StatsFormat::Markdown))
        );
        assert_eq!(stats(&["-l"]).target, StatsTarget::List);
        for args in [
            &["stats"][..],
            &["stats", ID, "--list"],
            &["stats", "--list", "--format", "json"],
            &["stats", "not-an-id"],
            &["stats", ID, "--format", "csv"],
            &["stats", ID, "--config", "c.yaml"],
        ] {
            assert!(parse(args).is_none(), "{args:?}");
        }
    }

    #[test]
    fn invocation_conversion_matrix_preserves_input_presence_and_modes() {
        assert!(matches!(
            invocation(["skyhook", "auth", "status", "codex"]).unwrap(),
            Invocation::Auth(AuthCommand::Status { check: false, .. })
        ));
        assert!(matches!(
            invocation(["skyhook", "dump"]).unwrap(),
            Invocation::Dump(DumpRequest::Config { .. })
        ));
        assert!(matches!(
            invocation(["skyhook", "dump", "skills"]).unwrap(),
            Invocation::Dump(DumpRequest::Skills(_))
        ));
        assert!(matches!(
            invocation(["skyhook"]).unwrap(),
            Invocation::Interactive(InteractiveRequest { input: None, .. })
        ));
        for headless in [false, true] {
            for script in [false, true] {
                let mode = if headless { &["batch"][..] } else { &[] };
                let input = if script {
                    &["--script", "relative/workflow.js"][..]
                } else {
                    &["--prompt", "", "--image", "relative/image.png"]
                };
                let args = [&["skyhook"], mode, input].concat();
                let input = match invocation(args).unwrap() {
                    Invocation::Batch(request) if headless => request.input,
                    Invocation::Interactive(request) if !headless => request.input.unwrap(),
                    _ => panic!("wrong invocation mode"),
                };
                match input {
                    InitialInput::Prompt { text, images } if !script => {
                        assert!(text.is_empty());
                        assert_eq!(images, [PathBuf::from("relative/image.png")]);
                    }
                    InitialInput::Script(path) if script => {
                        assert_eq!(path, Path::new("relative/workflow.js"))
                    }
                    _ => panic!("wrong input kind"),
                }
            }
        }
    }

    #[derive(clap::Args)]
    struct ResearchArgs {
        #[arg(long)]
        run: Option<String>,
    }
    #[derive(Subcommand)]
    enum ResearchCommand {
        Runs,
    }
    struct Research;
    impl Product for Research {
        type Settings = skyhook::product::NoSettings;
        type Launch = ();
        fn profile(&self) -> skyhook_display::product::Profile {
            skyhook_display::product::Profile {
                host: "research".parse().unwrap(),
                ..skyhook::product::Skyhook.profile()
            }
        }
    }
    /// The `Research` invocation for `args`.
    fn research(args: &[&str]) -> Result<Invocation<ResearchCommand, ResearchArgs>, clap::Error> {
        parse_from::<ResearchArgs, ResearchCommand, _>(&Research, "", args)
            .map(|invoked| invoked.invocation)
    }

    /// Product options join the session grammar at the root, under `batch` and for the
    /// config dump; shared commands and the product's own take only their own arguments.
    #[test]
    fn products_compose_session_args_and_commands_without_changing_shared_grammar() {
        let product = ["--run", "first", "-m", "provider/model", "--prompt", "go"];
        match research(&[&["research"], &product[..]].concat()).unwrap() {
            Invocation::Interactive(InteractiveRequest {
                choice,
                input: Some(InitialInput::Prompt { text, .. }),
                options,
                ..
            }) => {
                assert_eq!(choice.unwrap().to_string(), "provider/model");
                assert_eq!(options.run.as_deref(), Some("first"));
                assert_eq!(text, "go");
            }
            _ => panic!("interactive invocation"),
        }
        match research(&[&["research", "batch"], &product[..]].concat()).unwrap() {
            Invocation::Batch(request) => assert_eq!(request.options.run.as_deref(), Some("first")),
            _ => panic!("batch invocation"),
        }
        assert!(matches!(
            research(&["research", "dump", "--run", "first"]).unwrap(),
            Invocation::Dump(DumpRequest::Config { options, given, .. })
                if options.run.as_deref() == Some("first") && given == ["--run"]
        ));
        assert!(matches!(
            research(&["research", "runs"]).unwrap(),
            Invocation::Product(ResearchCommand::Runs)
        ));
        assert!(research(&["research", "--run", "first", "runs"]).is_err());
        assert!(research(&["research", "stats", "--list", "--run", "first"]).is_err());
    }
}
