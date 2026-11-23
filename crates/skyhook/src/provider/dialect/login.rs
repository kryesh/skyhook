//! Credentials the host's `auth` commands manage for a provider entry, in place of an `api_key`.

use std::fmt;

use super::{AdmissionError, BuildError, ConfigHome, Dialect, codex};
use skyhook_display::identity::HostName;
use skyhook_display::provider::login::LoginReason;
use skyhook_display::provider::{
    ProviderError, ProviderErrorKind::Authentication, model::ProviderName,
};

/// The credentials Skyhook manages for an entry whose dialect signs in.
pub type Login = codex::Account;

/// Why a configured provider has no login to manage.
#[derive(Debug, thiserror::Error)]
pub enum LoginError {
    #[error("no provider `{0}` is configured")]
    Unknown(ProviderName),
    #[error("provider `{provider}` uses the {dialect} dialect, which authenticates with api_key")]
    Unmanaged {
        provider: ProviderName,
        dialect: Dialect,
    },
    #[error("invalid configuration: {0}")]
    Admission(#[from] AdmissionError),
    #[error(transparent)]
    Provider(#[from] ProviderError),
}

/// Why a check found no credentials the service accepts.
#[derive(Debug, thiserror::Error)]
pub enum CheckError {
    /// None to present, or the service rejected them.
    #[error(transparent)]
    Required(LoginRequired),
    #[error(transparent)]
    Failed(#[from] BuildError),
}

impl From<ProviderError> for CheckError {
    fn from(error: ProviderError) -> Self {
        Self::Failed(error.into())
    }
}

/// How a human signs in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoginFlow {
    /// A browser on this machine returns the authorization to a loopback callback.
    Browser,
    /// A one-time code entered in a browser anywhere; this process polls for the result.
    Device,
}

/// Where a login flow tells the human what to do.
pub trait LoginPresenter: Send + Sync {
    /// Authorize at `url`; the flow then waits for the browser's callback.
    fn authorize(&self, url: &str);
    /// Enter `code` at `url`; the flow then polls until the service accepts it.
    fn device_code(&self, url: &str, code: &str);
}

/// The host's `auth login` invocation that signs a provider in. Naming the
/// defining file with `-c` selects the same entry wherever the command runs;
/// options precede the provider, after `--` when its name looks like one. A login a
/// host's store keeps is made as that host says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoginCommand {
    /// The host command that manages the login.
    pub program: HostName,
    pub provider: ProviderName,
    /// Where the entry is defined, and its login kept.
    pub home: ConfigHome,
}

impl LoginCommand {
    fn remedy(&self) -> String {
        match &self.home {
            ConfigHome::Store(store) => store.remedy(&self.provider),
            ConfigHome::Unfiled | ConfigHome::File(_) => format!("run `{self}`"),
        }
    }
}

impl fmt::Display for LoginCommand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} auth login ", shell_word(self.program.as_str()))?;
        if let ConfigHome::File(config) = &self.home {
            write!(f, "-c {} ", shell_word(&config.to_string_lossy()))?;
        }
        let provider = self.provider.as_str();
        if provider.starts_with('-') {
            f.write_str("-- ")?;
        }
        f.write_str(&shell_word(provider))
    }
}

/// `text` as one shell word, single-quoted only when a shell would split or
/// expand it.
fn shell_word(text: &str) -> std::borrow::Cow<'_, str> {
    let plain = |c: char| c.is_ascii_alphanumeric() || "/._-+:@%,=".contains(c);
    if !text.is_empty() && text.chars().all(plain) {
        return text.into();
    }
    format!("'{}'", text.replace('\'', r"'\''")).into()
}

/// Stored credentials that cannot be used until the user logs in again.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("`{}` {reason}; {}", command.provider, command.remedy())]
pub struct LoginRequired {
    pub command: LoginCommand,
    pub reason: LoginReason,
}

impl From<LoginRequired> for ProviderError {
    fn from(required: LoginRequired) -> Self {
        Authentication.error(required.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The remedy pastes into a shell as one command of the host, and clap
    /// reads its provider as the provider, whatever the path and name hold.
    #[test]
    fn login_command_pastes_as_one_command_for_any_path_or_name() {
        let command = |provider: &str, config: &str| {
            LoginCommand {
                program: "skyhook".parse().unwrap(),
                provider: provider.parse().unwrap(),
                home: ConfigHome::File(config.into()),
            }
            .to_string()
        };
        assert_eq!(
            command("work", "/home/me/.config/skyhook/config.yaml"),
            "skyhook auth login -c /home/me/.config/skyhook/config.yaml work"
        );
        assert_eq!(
            command("-work", "/home/me/My Projects/it's/config.yaml"),
            r"skyhook auth login -c '/home/me/My Projects/it'\''s/config.yaml' -- -work"
        );
    }
}
