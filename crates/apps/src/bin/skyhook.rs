//! The plain coding-agent harness in the terminal.
use skyhook::product::{Product, Skyhook};
use skyhook_apps::args::{self, Invocation, NoArgs, NoCommand};
use skyhook_apps::tether::{self, Mode};
use skyhook_apps::{auth, batch, dump, exit_on, stats, tui};
use std::io;

#[cfg(not(windows))]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

const ABOUT: &str = "Programmable coding-agent harness";
const STATE: &str = "state.json";

fn main() {
    let profile = Skyhook.profile();
    let invocation = args::parse::<NoArgs, NoCommand, _>(&Skyhook, ABOUT);
    let name = profile.name();
    let mode = exit_on(name, Mode::of(invocation.config()));
    // SAFETY: no threads or runtime have been started.
    let runtime = unsafe { skyhook_apps::start(&profile, &mode) };
    runtime.block_on(async {
        match invocation {
            Invocation::Product(command) => match command {},
            Invocation::Auth(command) => exit_on(
                &format!("{name} auth"),
                auth::run(&Skyhook, command, &mode).await,
            ),
            Invocation::Dump(request) => exit_on(
                &format!("{name} dump"),
                dump::run(&Skyhook, request, &mode, &mut io::stdout()).await,
            ),
            Invocation::Register(config) => exit_on(
                &format!("{name} register"),
                tether::register(&profile, &mode, config.as_deref()).await,
            ),
            Invocation::Stats(request) => exit_on(
                &format!("{name} stats"),
                stats::run(&Skyhook, request, &mode, &mut io::stdout().lock()).await,
            ),
            Invocation::Batch(job) => {
                let (announce, warn) = (&mut io::stdout(), &mut io::stderr());
                exit_on(
                    name,
                    batch::run(&Skyhook, job, STATE, &mode, announce, warn).await,
                )
            }
            Invocation::Interactive(session) => exit_on(
                name,
                tui::run(&Skyhook, session, STATE, tui::Look::SKYHOOK, &mode).await,
            ),
        }
    });
}
