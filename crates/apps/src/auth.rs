//! The `auth` commands: sign a managed provider in and inspect its credentials, kept
//! beside the configuration file that defines it, or by the server when tethered.

use std::time::Duration;

use crate::args::AuthCommand;
use crate::tether::{self, Mode, TetherError, Tethering};
use skyhook::display::Sessions;
use skyhook::product::Product;
use skyhook::provider::dialect::{
    ConfigHome, LoginCommand, LoginFlow, LoginPresenter, LoginRequired, Loopback,
};
use skyhook_base::decode::Layer;
use skyhook_display::product::Profile;
use skyhook_display::provider::login::{AccountUsage, LoginReason};
use skyhook_display::provider::model::ProviderName;
use skyhook_display::{Account, Accounted, Attempt, Checked, Kept, ProviderLogin, Refusal, Settle};

/// Why an `auth` command failed.
#[derive(Debug, thiserror::Error)]
pub enum AuthError {
    #[error(transparent)]
    Config(#[from] crate::config::LayerResolutionError),
    #[error(transparent)]
    Login(#[from] skyhook::provider::dialect::LoginError),
    #[error(transparent)]
    Provider(#[from] skyhook_display::provider::ProviderError),
    #[error(transparent)]
    LoginRequired(LoginRequired),
    #[error(transparent)]
    Tether(#[from] TetherError),
    #[error(transparent)]
    Refused(#[from] Refusal),
    /// The sign-in or check on the server failed, for this reason.
    #[error("{0}")]
    Failed(String),
}

/// Print `text` with its terminal controls escaped: provider names, paths and
/// what the service reports all reach the terminal.
fn say(text: impl std::fmt::Display) {
    println!("{}", skyhook_base::label::escape_controls(text));
}

pub async fn run<P: Product>(
    product: &P,
    command: AuthCommand,
    mode: &Mode,
) -> Result<(), AuthError> {
    let profile = product.profile();
    match mode {
        Mode::Local => local(command, &profile).await,
        Mode::Tethered(tethering) => tethered(command, &profile, tethering).await,
        Mode::Attached(_) => Err(TetherError::SignsIn(format!("{} auth", profile.name())).into()),
    }
}

async fn local(command: AuthCommand, profile: &Profile) -> Result<(), AuthError> {
    let (AuthCommand::Login { target, .. } | AuthCommand::Status { target, .. }) = &command;
    let (provider, source) = (&target.provider, &target.source);
    // No product runs here, so none's capability declarations bear on what the file grants.
    let config = crate::config::host(None)
        .resolve(&source.workspace, source.config.as_deref())
        .await?
        .config;
    let login = config.login(provider, &profile.host)?;
    match &command {
        AuthCommand::Login { headless, .. } => {
            login.login(flow(*headless), &Terminal { profile }).await?;
            signed_in(provider, profile);
        }
        AuthCommand::Status { check, .. } => {
            let kept = login.status().await?;
            let checked =
                check.then(|| async { Ok(skyhook::display::checked(login.check().await)) });
            let required = |reason| login.required(reason);
            show(provider, profile, kept, checked, required).await?;
        }
    }
    Ok(())
}

/// The flow `auth login` signs in with: the device flow under `--headless`.
fn flow(headless: bool) -> LoginFlow {
    match headless {
        true => LoginFlow::Device,
        false => LoginFlow::Browser,
    }
}

/// The command on the server it is tethered to, over its display connection, of its
/// account's own entry: a login signs in there, the browser flow's return caught here and
/// handed over, and the server keeps the login, whose tokens never reach the command line.
async fn tethered(
    command: AuthCommand,
    profile: &Profile,
    tethering: &Tethering,
) -> Result<(), AuthError> {
    let (AuthCommand::Login { target, .. } | AuthCommand::Status { target, .. }) = &command;
    let provider = target.provider.clone();
    let workspace = &target.source.workspace;
    tether::through(
        tether::Served::Tethered(tethering),
        profile,
        workspace,
        async |sessions| match &command {
            AuthCommand::Login { headless, .. } => {
                log_in(sessions, provider, profile, flow(*headless)).await
            }
            AuthCommand::Status { check, .. } => status(sessions, provider, profile, *check).await,
        },
    )
    .await
}

/// Sign `provider` in on the server with `flow`, showing where to enter which code or
/// opening the browser and handing its return over, and wait for the outcome.
async fn log_in(
    sessions: &Sessions,
    provider: ProviderName,
    profile: &Profile,
    flow: LoginFlow,
) -> Result<(), AuthError> {
    let terminal = Terminal { profile };
    let settled = |attempt| {
        let settle = Settle::Settled(attempt);
        sessions.call(Account::Login {
            provider: provider.clone(),
            layer: Layer::User,
            settle,
        })
    };
    let settled = match flow {
        LoginFlow::Device => {
            let code = sessions.call(Account::LogIn {
                provider: provider.clone(),
                layer: Layer::User,
            });
            let Accounted::Device(code) = code.await? else {
                return Err(Refusal::Unasked.into());
            };
            terminal.device_code(&code.url, &code.code);
            settled(code.attempt).await?
        }
        LoginFlow::Browser => {
            let loopback = Loopback::bind().await?;
            let authorizing = sessions.call(Account::Authorize {
                provider: provider.clone(),
            });
            let Accounted::Authorizing(authorizing) = authorizing.await? else {
                return Err(Refusal::Unasked.into());
            };
            terminal.authorize(&authorizing.url);
            // A sign-in the server ends first, by its time limit or another sign-in, ends
            // the wait for the browser.
            tokio::select! {
                returned = loopback.returned(&authorizing.state) => {
                    let returned = Account::Returned { provider: provider.clone(), returned: returned? };
                    sessions.call(returned).await?
                }
                settled = settled(authorizing.attempt) => settled?,
            }
        }
    };
    let Accounted::Login(settled) = settled else {
        return Err(Refusal::Unasked.into());
    };
    match settled {
        ProviderLogin {
            attempt: Some(Attempt::Failed(reason)),
            ..
        } => Err(AuthError::Failed(reason)),
        ProviderLogin {
            attempt: Some(Attempt::Replaced),
            ..
        } => Err(AuthError::Failed(format!(
            "another sign-in of `{provider}` began on the server and replaced this one"
        ))),
        ProviderLogin {
            attempt: Some(Attempt::Cancelled),
            ..
        } => Err(AuthError::Failed(format!(
            "the sign-in of `{provider}` was cancelled on the server"
        ))),
        ProviderLogin {
            kept: Kept::LoggedIn { .. },
            ..
        } => {
            signed_in(&provider, profile);
            Ok(())
        }
        // Kept, and signed out again before it was read.
        ProviderLogin {
            kept: Kept::Required(reason),
            ..
        } => Err(AuthError::LoginRequired(required(
            &provider, profile, reason,
        ))),
    }
}

/// What the server keeps of `provider`'s login, and its sign-in; presented to the
/// service where `check` says.
async fn status(
    sessions: &Sessions,
    provider: ProviderName,
    profile: &Profile,
    check: bool,
) -> Result<(), AuthError> {
    let state = sessions.call(Account::Login {
        provider: provider.clone(),
        layer: Layer::User,
        settle: Settle::Now,
    });
    let Accounted::Login(state) = state.await? else {
        return Err(Refusal::Unasked.into());
    };
    let checked = check.then_some(async {
        let checked = sessions.call(Account::Check {
            provider: provider.clone(),
            layer: Layer::User,
        });
        match checked.await? {
            Accounted::Checked(checked) => Ok(checked),
            _ => Err(Refusal::Unasked.into()),
        }
    });
    let required = |reason| required(&provider, profile, reason);
    show(&provider, profile, state.kept, checked, required).await?;
    match state.attempt {
        Some(Attempt::Pending(code)) => say(format_args!(
            "`{provider}`: a sign-in is under way on the server: enter {} at {}.",
            code.code, code.url
        )),
        Some(Attempt::Browser) => say(format_args!(
            "`{provider}`: a sign-in is under way on the server, in a browser, for the command \
             line that began it."
        )),
        Some(Attempt::Failed(reason)) => say(format_args!(
            "`{provider}`: the last sign-in on the server failed: {reason}"
        )),
        Some(Attempt::Replaced | Attempt::Cancelled) | None => {}
    }
    Ok(())
}

/// Show `provider`'s login as its keeper keeps it, `kept`, and present it to the service
/// as `checked` does, where asked. A login required, which `required` tells how to sign
/// in again, is shown, or is the command's failure where the login is checked.
async fn show(
    provider: &ProviderName,
    profile: &Profile,
    kept: Kept,
    checked: Option<impl Future<Output = Result<Checked, AuthError>>>,
    required: impl Fn(LoginReason) -> LoginRequired,
) -> Result<(), AuthError> {
    let expires_at = match kept {
        Kept::LoggedIn { expires_at } => expires_at,
        Kept::Required(reason) => {
            let required = required(reason);
            if checked.is_some() {
                return Err(AuthError::LoginRequired(required));
            }
            say(format_args!("{required}."));
            return Ok(());
        }
    };
    present(provider, profile, expires_at);
    let Some(checked) = checked else {
        return Ok(());
    };
    match checked.await? {
        Checked::Accepted(usage) => say(format_args!("`{provider}`: {}.", accepted(&usage))),
        Checked::Required(reason) => return Err(AuthError::LoginRequired(required(reason))),
        Checked::Failed(reason) => return Err(AuthError::Failed(reason)),
    }
    Ok(())
}

fn signed_in(provider: &ProviderName, profile: &Profile) {
    say(format_args!(
        "Signed in `{provider}` for {}.",
        profile.display_name
    ));
}

fn present(provider: &ProviderName, profile: &Profile, expires_at: u64) {
    say(format_args!(
        "`{provider}`: {} credentials present (access token expires at Unix time {expires_at}; refreshed automatically when needed).",
        profile.display_name
    ));
}

fn required(provider: &ProviderName, profile: &Profile, reason: LoginReason) -> LoginRequired {
    let command = LoginCommand {
        program: profile.host.clone(),
        provider: provider.clone(),
        home: ConfigHome::Unfiled,
    };
    LoginRequired { command, reason }
}

/// Login instructions on stderr, which leaves stdout to the command's result.
struct Terminal<'a> {
    profile: &'a Profile,
}

impl LoginPresenter for Terminal<'_> {
    fn authorize(&self, url: &str) {
        eprintln!(
            "Open this URL to sign in for {}:\n{url}",
            self.profile.display_name
        );
        // Best effort: the URL is printed for manual opening.
        tokio::spawn(launch_browser(url.to_owned()));
    }

    fn device_code(&self, url: &str, code: &str) {
        eprintln!(
            "Open {url} and enter this one-time code: {code}\nOnly continue if you initiated this {} login. The code expires in 15 minutes.",
            self.profile.display_name
        );
    }
}

const BROWSER_TIMEOUT: Duration = Duration::from_secs(3);

async fn launch_browser(url: String) {
    let program = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    // No shell interpolation, no inherited output, no un-reaped background process.
    let mut command = tokio::process::Command::new(program);
    command
        .arg(url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    let _ = tokio::time::timeout(BROWSER_TIMEOUT, command.status()).await;
}

/// What a check found: the service accepted the credentials, with the plan
/// and window use it reported.
fn accepted(usage: &AccountUsage) -> String {
    let mut text = String::from("the service accepted the credentials");
    if let Some(plan) = &usage.plan {
        text += &format!("; plan {plan}");
    }
    for window in &usage.windows {
        let limit = match window.length.map(|length| length.as_secs()) {
            Some(seconds) if seconds % 86_400 == 0 => format!("the {}d limit", seconds / 86_400),
            Some(seconds) if seconds % 3_600 == 0 => format!("the {}h limit", seconds / 3_600),
            Some(seconds) => format!("the {}m limit", seconds / 60),
            None => "a limit".to_owned(),
        };
        text += &format!("; {}% of {limit} used", window.used_percent);
    }
    text
}
