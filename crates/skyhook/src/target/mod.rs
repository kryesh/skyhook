//! The session's target registry and routing.

mod config;
mod definition;
mod error;
pub mod files;
mod registry;
mod router;

pub use config::{Reader, Routes, TargetEntry, TargetsConfig};
pub use definition::{Linked, Route, RouteArguments, RouteHop, SshJump, Start};
pub use error::{TargetError, Unavailable};
pub use skyhook_config::target::{Source, TargetDefinition};

pub(crate) use config::{ConfiguredPasswords, ConfiguredTargets, PasswordUnconfigured};
pub(crate) use definition::Reach;
#[cfg(test)]
pub(crate) use registry::Entries;
pub(crate) use registry::{Configuration, TargetRegistry, pins};
pub use registry::{Unusable, judged, routable};
pub(crate) use router::{Machine, RootMachine, TargetRouter};

#[cfg(test)]
pub(crate) mod tests {
    use super::{Source, TargetDefinition};
    use skyhook_config::target::{Connection, Endpoint, Remote, SshOptions, TargetConfig};

    /// Where the fixtures' targets come from: the host's configuration, as its user's.
    pub(crate) const CONFIGURED: Source = Source::Host(skyhook_base::decode::Layer::User);

    /// The configured SSH target `name`, its workspace `workspace`, jumping through `via`.
    pub(crate) fn definition(
        name: &str,
        workspace: impl Into<skyhook_base::path::TargetPath>,
        via: Option<&str>,
    ) -> TargetDefinition {
        let config = TargetConfig {
            host: format!("{name}.example.com"),
            os: None,
            transport: Connection::Ssh(SshOptions::default()),
            workspace: workspace.into(),
            via: via.map(str::to_owned),
            origin: None,
        };
        config.check(name.to_owned(), CONFIGURED).unwrap()
    }

    /// The configured WinRM target `name`, reached from `origin`.
    pub(crate) fn winrm(name: &str, origin: Option<&str>) -> TargetDefinition {
        let config = serde_json::json!({
            "host": format!("{name}.example.com"), "origin": origin,
            "transport": {"winrm":
                {"user": "alice", "password": "pw", "auth": "negotiate", "tls": "system"}},
        });
        let config: TargetConfig = serde_json::from_value(config).unwrap();
        config.check(name.to_owned(), CONFIGURED).unwrap()
    }

    /// The machine `machine` its host links, as the target `name`.
    pub(crate) fn daemon(name: &str, machine: i64) -> TargetDefinition {
        TargetDefinition {
            name: name.parse().unwrap(),
            os: skyhook_base::host::Os::Linux,
            workspace: ".".into(),
            endpoint: Endpoint::Daemon(skyhook_base::machine::MachineId(machine)),
            source: CONFIGURED,
            revision: 1,
        }
    }

    /// What reaches `target`, a remote target.
    pub(crate) fn remote_mut(target: &mut TargetDefinition) -> &mut Remote {
        match &mut target.endpoint {
            Endpoint::Remote(remote) => remote,
            Endpoint::Daemon(_) => panic!("{} is not a remote target", target.name),
        }
    }

    /// The settings of `target`, an SSH target.
    pub(crate) fn ssh_mut(target: &mut TargetDefinition) -> &mut SshOptions {
        match &mut remote_mut(target).connection {
            Connection::Ssh(ssh) => ssh,
            Connection::Winrm(_) => panic!("an SSH target was expected"),
        }
    }
}
