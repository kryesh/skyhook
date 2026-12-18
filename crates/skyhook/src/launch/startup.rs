//! Admit a product configuration for a new or resumed session.
use super::{Approvals, ConfiguredHost, Launch, LaunchError};
use crate::config::mode::Instructions;
use crate::config::workspace::Workspace;
use crate::session::SessionStore;
use skyhook_display::Attendance;
use skyhook_display::config::mode::{Edition, Mode};
use skyhook_display::identity::SessionId;
use skyhook_display::tool::policy::{ModeCapabilities, UnknownCapability};

/// A product configured for its host's launches, as its host started it: each opening
/// prepares a launch of its own from it, and names the choice and mode its session
/// starts on.
#[derive(Clone)]
pub struct Startup {
    pub host: ConfiguredHost,
    pub approvals: Approvals,
    /// What its workspace's configuration file gives its sessions besides the modes laid
    /// in its configuration, or why it gives nothing.
    pub workspace: Workspace,
}

impl Startup {
    /// The launch of a new session, which `attendance` says whether anyone attends,
    /// blocking `blocked`, which names only what a mode of the product may list.
    pub fn new_session(
        self,
        attendance: Attendance,
        blocked: &ModeCapabilities,
    ) -> Result<Launch, LaunchError> {
        let profile = &self.host.product.profile;
        if let Some(unknown) =
            UnknownCapability::among(blocked.iter(), &profile.capabilities).next()
        {
            return Err(unknown.into());
        }
        self.admitted(attendance, blocked.clone())
    }

    /// The launch of the kept session `id`, which `attendance` says whether anyone
    /// attends, blocking what its journal says it was created blocking. A session this
    /// product cannot open is refused here, before anything is prepared for it. One whose
    /// machine could not be reached for its workspace's modes keeps the mode its root runs
    /// in as its journal records it, in place of any configured of that name.
    pub(crate) async fn reopen(
        mut self,
        attendance: Attendance,
        id: SessionId,
    ) -> Result<Launch, LaunchError> {
        let product = &self.host.product;
        let (host, schema) = (&product.profile.host, product.schema);
        let unreached = matches!(self.workspace, Workspace::Unreached(_));
        let reopening = SessionStore::reopening(&product.sessions, id, host, schema, unreached);
        let (blocked, ran) = reopening.await?;
        if let Some((
            name,
            Edition {
                capabilities,
                instructions,
                hint,
            },
        )) = ran
        {
            let instructions = instructions.map(Instructions::Text);
            let description = None;
            let mode = Mode {
                capabilities,
                instructions,
                hint,
                description,
            };
            self.host.config.modes.insert(name, mode);
        }
        self.admitted(attendance, blocked)
    }

    /// Admit the configuration as the product left it, without the blocked
    /// capabilities. Refuse a launch whose root would lack what its product
    /// cannot run without, whatever withdrew it.
    fn admitted(
        self,
        attendance: Attendance,
        blocked: ModeCapabilities,
    ) -> Result<Launch, LaunchError> {
        let Self {
            mut host,
            approvals,
            workspace,
        } = self;
        host.config.offer(&host.product.profile.capabilities);
        host.config.block(&blocked);
        let config = host.config.into_runtime()?;
        let mcp = config.config().mcp.keys().cloned().collect();
        let launch = Launch {
            product: host.product,
            choice: config.default_choice(),
            mode: config.default_mode().clone(),
            approvals,
            starts: config.config().default_approvals,
            mcp,
            attendance,
            blocked,
            workspace,
        };
        let root = launch.new_root(&config.config().modes[&launch.mode]);
        let profile = &launch.product.profile;
        profile.runs_holding(|capability| root.contains(capability))?;
        Ok(launch)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use skyhook_display::config::mode::ModeName;

    /// A session reopened while its root cannot be reached for its workspace's file keeps
    /// the mode its root runs in, as its journal records it, though its configuration no
    /// longer has it; reopened otherwise, it has its configuration's alone.
    #[tokio::test]
    async fn a_session_reopened_out_of_reach_keeps_the_mode_its_root_runs_in() {
        use super::super::tests::{CONFIG, hosting, startup, unprompted};
        let root = tempfile::tempdir().unwrap();
        let configured = |modes: &str| {
            let config = crate::config::Config::from_yaml(&format!("{CONFIG}{modes}"));
            config.unwrap().into_runtime().unwrap()
        };
        let look: ModeName = "look".parse().unwrap();
        let with =
            configured("modes:\n  look:\n    capabilities: [read]\n    instructions: Look\n");
        let launch = startup(root.path(), &with)
            .new_session(Attendance::Attended, &ModeCapabilities::empty());
        let launch = launch.unwrap();
        let choice = launch.choice.choice().clone();
        let launch = launch.selecting(&choice, Some(&look), None, Default::default());
        let id = SessionId::generate().unwrap();
        let opened = launch
            .unwrap()
            .open(&hosting(root.path()), unprompted(id))
            .await;
        opened.unwrap().session.shutdown().await.unwrap();
        let unreached = Workspace::Unreached("out of reach".into());
        for (workspace, kept) in [(unreached, true), (Workspace::default(), false)] {
            let startup = Startup {
                workspace,
                ..startup(root.path(), &configured(""))
            };
            let reopened = startup.reopen(Attendance::Attended, id).await.unwrap();
            let held = reopened.choice.config().config().modes.get(&look).cloned();
            let instructions = held.and_then(|mode| mode.instructions);
            assert_eq!(instructions.is_some(), kept);
        }
    }
}
