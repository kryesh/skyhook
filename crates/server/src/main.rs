//! The Skyhook server.

use std::{io::Read as _, process::ExitCode};

use skyhook::product::{Products, Skyhook};
use skyhook_chat::Chat;
use skyhook_link::stop::{Asked, StopRequests};
use skyhook_security::Security;
use skyhook_server::{
    Settings, WebClient,
    account::{Password, PasswordHash},
};
use tracing_subscriber::{filter::Targets, fmt, layer::SubscriberExt, util::SubscriberInitExt};

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

/// The web client as `target/web` stages it: embedded in a release build, read from there
/// as the server starts in a debug one.
#[derive(rust_embed::RustEmbed)]
#[folder = "$SKYHOOK_WEB"]
#[allow_missing = true]
#[exclude = ".*"]
#[exclude = "**/.*"]
struct Web;

const USAGE: &str = "\
Usage: skyhook-server [--json]
       skyhook-server --hash-password

The central Skyhook server. It is configured by SKYHOOK_* environment variables.

Options:
      --json           Write log lines as JSON
      --hash-password  Print the Argon2id hash of the password on standard input, for SKYHOOK_ADMIN_PASSWORD
  -h, --help           Print help
  -V, --version        Print version";

fn main() -> ExitCode {
    let arguments: Vec<_> = std::env::args().skip(1).collect();
    let json = match arguments.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        [] => false,
        ["--json"] => true,
        ["-h" | "--help"] => {
            println!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        ["-V" | "--version"] => {
            println!("skyhook-server {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        ["--hash-password"] => {
            return match hash_password() {
                Ok(hash) => {
                    println!("{hash}");
                    ExitCode::SUCCESS
                }
                Err(error) => {
                    eprintln!("skyhook-server: {error}");
                    ExitCode::FAILURE
                }
            };
        }
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    log(json);
    match serve() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            tracing::error!(%error, "the server failed");
            ExitCode::FAILURE
        }
    }
}

/// The hash of the password standard input holds: all of it but one final line ending,
/// which `echo` and a file's last line add.
fn hash_password() -> Result<String, Box<dyn std::error::Error>> {
    let mut text = Vec::new();
    std::io::stdin().read_to_end(&mut text)?;
    let endings: [&[u8]; 2] = [b"\r\n", b"\n"];
    let ending = endings.into_iter().find(|ending| text.ends_with(ending));
    text.truncate(text.len() - ending.map_or(0, <[u8]>::len));
    let text = String::from_utf8(text).map_err(|_| "a password must be text")?;
    Ok(PasswordHash::of(&Password::try_from(text)?)?.text())
}

/// Write this crate's events, and no library's, to standard output, a line each.
fn log(json: bool) {
    let events = Targets::new().with_target(env!("CARGO_CRATE_NAME"), tracing::Level::INFO);
    let log = tracing_subscriber::registry().with(events);
    match json {
        true => log
            .with(
                fmt::layer()
                    .json()
                    .flatten_event(true)
                    .with_span_list(false),
            )
            .init(),
        false => log.with(fmt::layer()).init(),
    }
}

fn serve() -> Result<(), Box<dyn std::error::Error>> {
    let read = |variable: &str| std::env::var_os(variable);
    let settings = Settings::from_environment(read)?;
    // The one place the server names the products it hosts.
    let products = Products::default()
        .with(Skyhook)?
        .with(Security)?
        .with(Chat)?;
    let web =
        WebClient::from_embedded_assets(Web::iter(), |name| Web::get(name).map(|file| file.data));
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        // In place before anything is served: the first process of a container is
        // sent no signal it has not asked to handle.
        let mut requests = StopRequests::watch(Asked::SERVICE)?;
        let stop = async move {
            let signal = requests.next().await;
            tracing::info!(signal, "stopping");
            requests.then_exit("skyhook-server: asked again to stop; exiting at once".to_owned());
        };
        Ok(skyhook_server::run(settings, read, products, web, stop).await?)
    })
}
