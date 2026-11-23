mod error;
mod file;
mod options;
mod route;
mod ssh;
mod winrm;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use skyhook_base::{
    decode::{Context, Decode, Layer, Node},
    enums::{Kinds, NamedEnum},
};
use skyhook_worker::{
    op::TargetPath,
    origin::ssh::{HostKeyChecking, HostKeyUpdates},
    secret::Credential,
    target::Os,
};

use super::{MachineId, TargetName, TargetNameError, TargetRef};

pub use error::{InvalidTarget, TargetEdge};
pub use file::{FileTargets, at};
pub use options::{SshOption, TargetField};
pub use route::{Origin, RouteError, Walk, jumps, route};
pub use ssh::{SshAuth, SshAuthKind, SshOptions};
pub use winrm::WinrmOptions;

#[serde_with::skip_serializing_none]
#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema, Decode)]
#[serde(deny_unknown_fields)]
pub struct TargetConfig {
    /// Hostname or IP address
    pub host: String,
    /// The destination's operating system; defaults to linux for ssh and windows for winrm
    pub os: Option<Os>,
    pub transport: Connection,
    /// Default directory on the destination; defaults to its login directory
    #[serde(default = "default_workspace")]
    pub workspace: TargetPath,
    /// Jump through this target (ProxyJump) within the SSH connection origin starts; the jump must share that origin
    pub via: Option<String>,
    /// Target whose Skyhook shim starts the SSH or WinRM connection, using its key paths and agents; defaults to root
    pub origin: Option<String>,
}

/// Where a target's definition comes from, most trusted first: a layer of its host's
/// configuration, the configuration file of the machine the session is rooted on, or the
/// session.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Source {
    Host(Layer),
    RootFile,
    Session,
}

impl NamedEnum for Source {
    const ALL: &'static [Self] = &[
        Self::Host(Layer::System),
        Self::Host(Layer::User),
        Self::RootFile,
        Self::Session,
    ];
    const NAMES: &'static [&'static str] = &["system", "user", "root_file", "session"];

    fn as_str(self) -> &'static str {
        match self {
            Self::Host(Layer::System) => "system",
            Self::Host(Layer::User) => "user",
            Self::RootFile => "root_file",
            Self::Session => "session",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        Self::ALL
            .iter()
            .copied()
            .find(|source| source.as_str() == value)
    }
}

impl Serialize for Source {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for Source {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        skyhook_base::enums::deserialize(deserializer)
    }
}

/// A target as a session holds it: checked by itself, from its source, at its revision.
/// Its route through the others is judged where every target is at hand.
#[derive(Clone, Debug, Serialize, PartialEq, Deserialize)]
pub struct TargetDefinition {
    pub name: TargetName,
    /// The operating system the target runs: for a remote target, the one it declares,
    /// which picks how its shim is deployed.
    pub os: Os,
    pub workspace: TargetPath,
    pub endpoint: Endpoint,
    pub source: Source,
    pub revision: u64,
}

#[derive(Clone, Debug, Serialize, PartialEq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Endpoint {
    /// A host, by SSH or WinRM, along its route.
    Remote(Box<Remote>),
    /// A machine the session's host links, which the host connects: a machine is never
    /// another's, so whatever it is later called, a session reaches the machine it read.
    Daemon(MachineId),
}

#[derive(Clone, Debug, Serialize, PartialEq, Deserialize)]
pub struct Remote {
    pub host: String,
    pub connection: Connection,
    /// A native jump (ProxyJump) within the SSH connection `origin` starts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub via: Option<TargetName>,
    #[serde(default)]
    pub origin: Origin,
}

/// What a target is, as its journal and its refusals name it: a remote target by its
/// transport, or a machine its session's host links.
#[derive(Clone, Copy, Debug, PartialEq, Eq, NamedEnum)]
#[serde(rename_all = "snake_case")]
pub enum TargetType {
    Ssh,
    Winrm,
    Daemon,
}

impl From<ConnectionKind> for TargetType {
    fn from(kind: ConnectionKind) -> Self {
        match kind {
            ConnectionKind::Ssh => Self::Ssh,
            ConnectionKind::Winrm => Self::Winrm,
        }
    }
}

impl TargetDefinition {
    pub fn kind(&self) -> TargetType {
        match &self.endpoint {
            Endpoint::Remote(remote) => remote.connection.kind().into(),
            Endpoint::Daemon(_) => TargetType::Daemon,
        }
    }

    pub fn remote(&self) -> Option<&Remote> {
        match &self.endpoint {
            Endpoint::Remote(remote) => Some(remote),
            Endpoint::Daemon(_) => None,
        }
    }

    pub fn via(&self) -> Option<&TargetName> {
        self.remote()?.via.as_ref()
    }

    /// The target whose worker starts its connection, where one does.
    pub fn origin(&self) -> Option<&TargetName> {
        self.remote()?.origin.target()
    }

    /// The targets its route names next: its origin, then its jump.
    pub fn next(&self) -> impl Iterator<Item = &TargetName> {
        self.origin().into_iter().chain(self.via())
    }
}

impl TargetConfig {
    /// The target `name` as this configuration from `source` defines it, if it holds by
    /// itself: its name and the targets it names are names, and its settings hold with
    /// them. Whether the targets it names exist, and the route through them, are for
    /// whoever has every target beside it.
    pub fn check(&self, name: String, source: Source) -> Result<TargetDefinition, InvalidTarget> {
        let link = |edge, link: &Option<String>| {
            (link.clone().map(TargetRef::try_from))
                .transpose()
                .map_err(|_| InvalidTarget::InvalidReference { edge })
        };
        // `origin: root` spells the default; a jump through root is no route.
        let origin = match link(TargetEdge::Origin, &self.origin)? {
            Some(TargetRef::Named(origin)) => Origin::Target(origin),
            None | Some(TargetRef::Root) => Origin::Root,
        };
        let via = match link(TargetEdge::Via, &self.via)? {
            Some(TargetRef::Root) => return Err(InvalidTarget::RootCannotBeJump),
            via => via.and_then(|via| via.name().cloned()),
        };
        let name = TargetName::try_from(name)?;
        let (host, connection) = (&self.host, &self.transport);
        check_settings(&name, host, via.as_ref(), origin.target(), connection)?;
        Ok(TargetDefinition {
            name,
            os: self.os.unwrap_or(connection.kind().default_os()),
            workspace: self.workspace.clone(),
            endpoint: Endpoint::Remote(Box::new(Remote {
                host: host.clone(),
                connection: connection.clone(),
                via,
                origin,
            })),
            source,
            revision: 1,
        })
    }
}
/// The settings of the target `name` hold together: its host is a host, it does not
/// jump through the target its connection starts on, the password it gives has a form
/// some machine could read, a WinRM target does not jump, and its SSH options leave to
/// their own fields what those set and to Skyhook what it manages. Whether the machine
/// that reads the password admits it is that machine's to say, as it reads it.
pub fn check_settings(
    name: &TargetName,
    host: &str,
    via: Option<&TargetName>,
    origin: Option<&TargetName>,
    connection: &Connection,
) -> Result<(), InvalidTarget> {
    validate_host(host)?;
    if via.is_some() && via == origin {
        return Err(InvalidTarget::ViaIsOrigin(name.clone()));
    }
    if let Some(password) = connection.password().and_then(Password::given) {
        let transport = connection.kind();
        (password.check())
            .map_err(|problem| InvalidTarget::InvalidPassword { transport, problem })?;
    }
    let ssh = match connection {
        Connection::Ssh(ssh) => ssh,
        Connection::Winrm(_) if via.is_some() => {
            return Err(InvalidTarget::WinrmVia(name.clone()));
        }
        Connection::Winrm(_) => return Ok(()),
    };
    // Option values are never retained in errors: they may be sensitive.
    for (key, value) in &ssh.options {
        match SshOption::parse(key) {
            SshOption::Dedicated(field) => {
                return Err(InvalidTarget::DedicatedSshOption(key.to_string(), field));
            }
            SshOption::Reserved => return Err(InvalidTarget::ReservedSshOption(key.to_string())),
            SshOption::ProxyCommand if via.is_some() => {
                return Err(InvalidTarget::ProxyCommandWithVia(name.clone()));
            }
            SshOption::StrictHostKeyChecking if HostKeyChecking::of(value.as_str()).is_none() => {
                return Err(InvalidTarget::InvalidHostKeyChecking(key.to_string()));
            }
            SshOption::UpdateHostKeys if HostKeyUpdates::of(value.as_str()).is_none() => {
                return Err(InvalidTarget::InvalidHostKeyUpdates(key.to_string()));
            }
            SshOption::ProxyCommand
            | SshOption::StrictHostKeyChecking
            | SshOption::UpdateHostKeys
            | SshOption::ConnectTimeout
            | SshOption::Free => {}
        }
    }
    Ok(())
}

/// A host is nonempty, without whitespace or control characters.
fn validate_host(host: &str) -> Result<(), InvalidTarget> {
    let invalid = |character: char| character.is_control() || character.is_whitespace();
    match host.is_empty() || host.chars().any(invalid) {
        true => Err(InvalidTarget::InvalidHost(host.to_owned())),
        false => Ok(()),
    }
}

/// How the target is reached: one transport and its settings
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize, JsonSchema, Kinds)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
#[schemars(rename = "Transport")]
#[kinds(
    name = ConnectionKind,
    derive(JsonSchema),
    schemars(rename = "TransportKind"),
    doc = "The transport of a named target; the session's root is not a named target"
)]
pub enum Connection {
    Ssh(SshOptions),
    Winrm(WinrmOptions),
}

impl Decode for Connection {
    fn decode(node: &Node, cx: &mut Context) -> Option<Self> {
        let names = ConnectionKind::ALL.map(ConnectionKind::as_str);
        skyhook_base::decode::variant(node, cx, &names, |key, value, cx| {
            match ConnectionKind::parse(key)? {
                ConnectionKind::Ssh => SshOptions::decode(value, cx).map(Self::Ssh),
                ConnectionKind::Winrm => WinrmOptions::decode(value, cx).map(Self::Winrm),
            }
        })
    }
}

impl ConnectionKind {
    /// Whether a target of this transport can be jumped through, as a `via`.
    pub const fn jumps(self) -> bool {
        matches!(self, Self::Ssh)
    }

    /// The operating system a target of this transport runs unless it declares one.
    pub const fn default_os(self) -> Os {
        match self {
            Self::Ssh => Os::Linux,
            Self::Winrm => Os::Windows,
        }
    }
}

impl Connection {
    pub fn ssh(&self) -> Option<&SshOptions> {
        match self {
            Self::Ssh(ssh) => Some(ssh),
            Self::Winrm(_) => None,
        }
    }

    /// The user this connection logs in as, when its settings name one.
    pub fn user(&self) -> Option<String> {
        match self {
            Self::Ssh(ssh) => ssh.user.clone().map(String::from),
            Self::Winrm(winrm) => Some(winrm.auth.user()),
        }
    }

    /// The password this connection reads.
    pub fn password(&self) -> Option<&Password> {
        match self {
            Self::Ssh(ssh) => ssh.auth.password(),
            Self::Winrm(winrm) => Some(winrm.auth.password()),
        }
    }
}

/// A target's password: the credential its definition gives or, for a target the
/// configuration defines, the one the configuration gives it. A session names that
/// one and never copies it, so its journal holds no credential the configuration
/// does.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Password {
    Configured,
    #[serde(untagged)]
    Given(Credential),
}

/// Every written password is a credential.
impl Decode for Password {
    fn decode(node: &Node, cx: &mut Context) -> Option<Self> {
        Credential::decode(node, cx).map(Self::Given)
    }
}

impl<'de> Deserialize<'de> for Password {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Credential::deserialize(deserializer).map(Self::Given)
    }
}

impl Password {
    /// The credential the definition itself gives.
    pub fn given(&self) -> Option<&Credential> {
        match self {
            Self::Given(credential) => Some(credential),
            Self::Configured => None,
        }
    }
}

fn default_workspace() -> TargetPath {
    ".".into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::assert_matches;

    #[test]
    fn ssh_options_leave_routing_and_managed_settings_to_their_fields() {
        let option = |key: &str, value: &str, via: Option<&str>| {
            let mut ssh = SshOptions::default();
            ssh.options
                .insert(key.parse().unwrap(), value.parse().unwrap());
            let config = TargetConfig {
                host: "x.example.com".into(),
                os: None,
                transport: Connection::Ssh(ssh),
                workspace: default_workspace(),
                via: via.map(str::to_owned),
                origin: None,
            };
            config.check("x".into(), Source::Session).map(drop)
        };
        assert_matches!(
            option("ProxyCommand", "nc %h %p", Some("jump")),
            Err(InvalidTarget::ProxyCommandWithVia(_))
        );
        assert_matches!(
            option("SendEnv", "*", None),
            Err(InvalidTarget::ReservedSshOption(_))
        );
        assert_matches!(
            option("proxyjump", "a", None),
            Err(InvalidTarget::DedicatedSshOption(_, TargetField::Via))
        );
        assert_matches!(
            option("stricthostkeychecking", "always", None),
            Err(InvalidTarget::InvalidHostKeyChecking(_))
        );
        assert_matches!(
            option("UpdateHostKeys", "accept-new", None),
            Err(InvalidTarget::InvalidHostKeyUpdates(_))
        );
        // Managed options with a field of their own name it.
        let error = option("User", "debian", None).unwrap_err().to_string();
        assert!(error.contains("`ssh.user"), "{error}");
    }
}
