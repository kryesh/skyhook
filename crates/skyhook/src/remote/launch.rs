//! Shim deployment at a route's destination: start an installed shim, or probe the
//! platform, install its shim and start that, each a command the destination's shell
//! runs over the route's channel.
use skyhook_base::host::Os;
use skyhook_base::path::TargetPath;
use skyhook_worker::origin::{
    ProcessEnvironment,
    ssh::{self, ConnectionSecret, SshRoute},
    transport::Transport,
    winrm::{self, Client, WinrmRoute},
};
use skyhook_worker::protocol::PREAMBLE;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

use super::bootstrap::{self, INSTALLED};
use crate::remote::{
    artifact::EmbeddedShimCatalog,
    client::PooledConnection,
    error::{DeploymentError, Unnamed},
};
use skyhook_worker::origin::Leg;

/// The most output a bootstrap command may return.
const PROBE_BYTES: u64 = 1024 * 1024;

/// One connection attempt to a destination, which may run several commands there.
pub(crate) struct Launcher {
    /// The destination's authorization root, as its definition spells it.
    pub root: TargetPath,
    /// The destination's declared OS, whose shell runs the deployment.
    pub os: Os,
    pub channel: Channel,
}

/// How a connection attempt runs its commands at the destination.
pub(crate) enum Channel {
    /// SSH started on this machine, with its agent environment, reading the route's
    /// secret once for the whole attempt, each process supervised by a task of `work`.
    Ssh {
        route: SshRoute,
        environment: ProcessEnvironment,
        secret: ConnectionSecret,
        work: skyhook_base::Work,
    },
    /// WinRM from this machine, over one client the attempt authenticated once.
    Winrm { route: WinrmRoute, client: Client },
    /// SSH or WinRM started on a remote origin, whose shim chooses agents and reads
    /// the secret for each command it starts; what fails there names `target`.
    Origin {
        leg: Leg,
        origin: std::sync::Arc<PooledConnection>,
        target: skyhook_config::target::TargetRef,
    },
}

/// What a start command did: started a shim, whose stream follows, or printed.
enum Started {
    Serving(Transport),
    Printed(String),
}

impl Launcher {
    /// Start the destination's shim in one command when an intact one is installed;
    /// otherwise install the one its platform needs, then start that.
    pub(crate) async fn connect(
        &self,
        catalog: &EmbeddedShimCatalog,
    ) -> Result<Transport, Unnamed> {
        let (os, root) = (self.os, self.root.as_str());
        let start = bootstrap::start(os, &catalog.installed(os), root);
        let printed = match started(self.open(&start).await?).await? {
            Started::Serving(transport) => return Ok(transport),
            Started::Printed(printed) => printed,
        };
        let platform = bootstrap::platform(os, &printed)?;
        let shim = catalog.find(platform)?;
        let name = shim.installed_name();
        let mut random = [0; 8];
        getrandom::fill(&mut random).map_err(DeploymentError::Random)?;
        let upload = name.upload(random);
        let install = bootstrap::install(os, &name, &upload);
        let installing = self.open(&install).await?;
        upload_shim(installing, &shim.bytes).await?;
        match started(self.open(&bootstrap::serve(os, &name, root)).await?).await? {
            Started::Serving(transport) => Ok(transport),
            Started::Printed(_) => Err(DeploymentError::Install.into()),
        }
    }

    async fn open(&self, command: &str) -> Result<Transport, Unnamed> {
        let command = command.to_owned();
        match &self.channel {
            Channel::Ssh {
                route,
                environment,
                secret,
                work,
            } => Ok(ssh::open(route, &command, environment, secret, work).await?),
            Channel::Winrm { route, client } => Ok(winrm::open(route, client, &command).await?),
            Channel::Origin {
                leg,
                origin,
                target,
            } => Ok(origin.open(leg.clone(), command, target.clone()).await?),
        }
    }
}

/// Only the installer's final line follows the login shell's output. A command
/// that ends early closes its input: report its exit, not the write it broke.
async fn upload_shim(transport: Transport, bytes: &[u8]) -> Result<(), Unnamed> {
    let Transport {
        mut input,
        output,
        owner: _owner,
    } = transport;
    let write = async move {
        input.write_all(bytes).await?;
        input.shutdown().await
    };
    let mut printed = Vec::new();
    let mut output = output.take(PROBE_BYTES);
    let (_, read) = tokio::join!(write, output.read_to_end(&mut printed));
    read?;
    let printed = String::from_utf8_lossy(&printed);
    match printed.trim_end().lines().next_back().map(str::trim) {
        Some(INSTALLED) => Ok(()),
        _ => Err(DeploymentError::Install.into()),
    }
}

/// What a start command's `transport` carries: a shim's stream from the preamble it
/// writes first, or all the command printed.
async fn started(transport: Transport) -> Result<Started, Unnamed> {
    let Transport {
        input,
        mut output,
        owner,
    } = transport;
    let mut printed = Vec::new();
    loop {
        // Only a partial preamble can still match across reads.
        let start = printed.len().saturating_sub(PREAMBLE.len() - 1);
        if output.read_buf(&mut printed).await? == 0 {
            return Ok(Started::Printed(String::from_utf8_lossy(&printed).into()));
        }
        let found = printed[start..]
            .windows(PREAMBLE.len())
            .position(|bytes| bytes == PREAMBLE);
        if let Some(at) = found {
            let at = start + at;
            let output = Box::new(std::io::Cursor::new(printed.split_off(at)).chain(output));
            return Ok(Started::Serving(Transport {
                input,
                output,
                owner,
            }));
        }
        if printed.len() as u64 > PROBE_BYTES {
            return Err(DeploymentError::Probe.into());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::bounded;

    fn printing(output: &'static [u8]) -> Transport {
        Transport {
            input: Box::new(tokio::io::sink()),
            output: Box::new(output),
            owner: Box::new(()),
        }
    }

    /// A start that reaches a shim hands on its stream from the preamble, without
    /// what a login script printed before it; one that ends first printed its probe.
    #[tokio::test]
    async fn a_start_serves_from_the_preamble_or_returns_what_it_printed() {
        let banner = b"Last login: today\n";
        let handshake = b"SKYHOOK\0handshake";
        for at in 0..=PREAMBLE.len() {
            let (prefix, rest) = handshake.split_at(at);
            let mut serving = printing(banner);
            serving.output = Box::new(serving.output.chain(prefix).chain(rest));
            let Started::Serving(mut transport) = bounded(started(serving)).await.unwrap() else {
                panic!("expected the shim's stream");
            };
            let mut stream = Vec::new();
            transport.output.read_to_end(&mut stream).await.unwrap();
            assert_eq!(stream, handshake);
        }
        let probed = printing(b"skyhook-probe\nLinux\nx86_64\n");
        let Started::Printed(printed) = bounded(started(probed)).await.unwrap() else {
            panic!("expected the probe");
        };
        assert_eq!(printed, "skyhook-probe\nLinux\nx86_64\n");
    }

    /// A command that ends without reading what it is sent breaks the write, and its
    /// output ends with how it exited: that is the failure reported. One that exited
    /// cleanly still has to confirm the install after any login banner.
    #[tokio::test]
    async fn a_command_that_ends_early_fails_with_how_it_exited() {
        use skyhook_worker::origin::{
            error::{SshError, TransportError},
            transport::ReportingReader,
        };
        let unread = || {
            let (input, closed) = tokio::io::duplex(1);
            drop(closed);
            Box::new(input)
        };
        let (exit, exited) = tokio::sync::oneshot::channel();
        let exit_status = SshError::Exited {
            status: skyhook_base::process::ExitStatus::Exited(1),
            stderr: "No space left on device".into(),
        };
        exit.send(Err(TransportError::from(exit_status))).unwrap();
        let transport = Transport {
            input: unread(),
            output: Box::new(ReportingReader::new(tokio::io::empty(), exited)),
            owner: Box::new(()),
        };
        let failed = bounded(upload_shim(transport, b"shim")).await.unwrap_err();
        std::assert_matches!(
            failed,
            Unnamed::Raised(crate::remote::error::Unreached::Transport(
                TransportError::Ssh(SshError::Exited { .. })
            ))
        );
        for (output, installed) in [
            ("skyhook-installed\n", true),
            ("Last login: today\r\nskyhook-installed\r\n", true),
            ("usage", false),
            ("not skyhook-installed\n", false),
            ("skyhook-installed\nfailed\n", false),
        ] {
            let uploaded = upload_shim(printing(output.as_bytes()), b"shim");
            assert_eq!(bounded(uploaded).await.is_ok(), installed, "{output:?}");
        }
    }
}
