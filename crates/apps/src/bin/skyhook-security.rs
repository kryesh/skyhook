//! The security product in the terminal: its command line, look and `runs` command.
use std::io;
use std::num::NonZeroU16;
use std::path::{Path, PathBuf};

use skyhook::product::Product;
use skyhook_apps::args::{self, Invocation, Invoked, ProductArgs, named};
use skyhook_apps::config::{Absent, ConfigFile};
use skyhook_apps::pages::{self, Shown};
use skyhook_apps::tether::{self, Mode};
use skyhook_apps::tui::{self, Color, Look, Palette, SyntaxPalette, Theme};
use skyhook_apps::{auth, batch, dump, exit_on, stats};
use skyhook_display::identity::SessionId;
use skyhook_security::{RunRequest, Security, Severity};

#[cfg(not(windows))]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

const ABOUT: &str = "Evidence-led security research over a flaw-first ledger";
const STATE: &str = "security-state.json";

/// Red emphasis in place of Skyhook's blue; code keeps the shared syntax palette.
/// Emphasis contrasts 3.5:1 on the selected row and 4.7:1 on the user surface;
/// errors move to orange so they never read as emphasis.
const LOOK: Look = Look {
    theme: Theme {
        ui: Palette {
            emphasis: Color::Rgb(255, 96, 106),
            strong: Color::Rgb(255, 130, 160),
            error: Color::Rgb(255, 128, 0),
            ..Palette::DEFAULT
        },
        syntax: SyntaxPalette::DEFAULT,
    },
    placeholder: "Set the scope above and describe the target to start the security analysis, or /sessions to open one.",
};

fn main() {
    let profile = Security.profile();
    let Invoked { invocation, attach } = args::parse::<Args, Command, _>(&Security, ABOUT);
    let name = profile.name();
    let workspace = match &invocation {
        Invocation::Product(Command::Runs { workspace, .. }) => Some(workspace.as_path()),
        invocation => invocation.workspace(),
    };
    let workspace = workspace.unwrap_or(Path::new("."));
    let (config, attach) = (invocation.config(), attach.as_deref());
    let mode = Mode::of(config, workspace, attach, &profile.capabilities);
    let mode = exit_on(name, mode);
    // SAFETY: no threads or runtime have been started.
    let runtime = unsafe { skyhook_apps::start(&profile, &mode) };
    runtime.block_on(async {
        match invocation {
            Invocation::Product(Command::Runs { workspace, session }) => {
                // A run's one view is its Research page.
                let shown =
                    session.map_or(Shown::Survey, |session| Shown::Inspect { session, view: 0 });
                let output = &mut io::stdout();
                let print =
                    pages::print(&Security, Args::default(), workspace, shown, &mode, output);
                exit_on(name, print.await)
            }
            Invocation::Auth(command) => exit_on(
                &format!("{name} auth"),
                auth::run(&Security, command, &mode).await,
            ),
            Invocation::Dump(request) => exit_on(
                &format!("{name} dump"),
                dump::run(&Security, request, &mode, &mut io::stdout()).await,
            ),
            Invocation::Register(config) => exit_on(
                &format!("{name} register"),
                tether::register(&profile, &mode, config.as_deref()).await,
            ),
            Invocation::Stats(request) => exit_on(
                &format!("{name} stats"),
                stats::run(&Security, request, &mode, &mut io::stdout().lock()).await,
            ),
            Invocation::Batch(job) => {
                let (announce, warn) = (&mut io::stdout(), &mut io::stderr());
                exit_on(
                    name,
                    batch::run(&Security, job, &mode, announce, warn).await,
                )
            }
            // The Research tab and the scope form come with `Security`'s sessions: its
            // factory's form and its extension's views, as any host gets them.
            Invocation::Interactive(session) => {
                exit_on(name, tui::run(&Security, session, STATE, LOOK, &mode).await)
            }
        }
    });
}

#[derive(Default, clap::Args)]
struct Args {
    /// Shortlist threshold for a new run: the lowest severity a review judges in full.
    #[arg(long, group = "new", value_parser = named::<Severity>())]
    shortlist: Option<Severity>,
    /// How many agents the orchestrator's scheduler runs at once.
    #[arg(long, group = "new")]
    workers: Option<NonZeroU16>,
    /// Explicit security.yaml; independent of --config.
    #[arg(long)]
    security_config: Option<PathBuf>,
}

impl ProductArgs<RunRequest> for Args {
    const SETTINGS: Option<ConfigFile> = Some(ConfigFile {
        name: "security.yaml",
        absent: Absent::Defaults,
    });

    fn settings(&self) -> Option<&Path> {
        self.security_config.as_deref()
    }

    fn launch(self) -> RunRequest {
        RunRequest {
            shortlist: self.shortlist,
            workers: self.workers,
        }
    }
}

#[derive(clap::Subcommand)]
enum Command {
    /// List the workspace's security sessions, each one run, or show one as its Research
    /// page with every section open in full.
    Runs {
        #[arg(short, long, default_value = ".")]
        workspace: PathBuf,
        session: Option<SessionId>,
    },
}
