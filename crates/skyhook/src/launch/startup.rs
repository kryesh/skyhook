//! What a front end does before a session opens: select the model and mode.
use super::{Approvals, ConfiguredHost, Launch, LaunchError};
use crate::config::{ConfiguredModel, RuntimeConfig};
use crate::session::SessionStore;
use skyhook_display::Attendance;
use skyhook_display::config::mode::ModeName;
use skyhook_display::identity::SessionId;
use skyhook_display::product::RootMode;
use skyhook_display::provider::model::ModelRef;
use skyhook_display::tool::policy::{ModeCapabilities, UnknownCapability};

/// A product configured for its host's launches, as its host started it: each opening
/// prepares a launch of its own from it, and names the model and mode its session starts
/// on.
#[derive(Clone)]
pub struct Startup {
    pub host: ConfiguredHost,
    /// The front end's remembered model and mode, which a launch is offered as its new
    /// session's where its configuration has them.
    pub remembered: (Option<ModelRef>, Option<ModeName>),
    pub approvals: Approvals,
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
        self.admitted(attendance, blocked.clone(), false)
    }

    /// The launch of the kept session `id`, which `attendance` says whether anyone
    /// attends, blocking what its journal says it was created blocking. A session this
    /// product cannot open is refused here, before anything is prepared for it.
    pub(crate) async fn reopen(
        self,
        attendance: Attendance,
        id: SessionId,
    ) -> Result<Launch, LaunchError> {
        let product = &self.host.product;
        let (host, schema) = (&product.profile.host, product.schema);
        let blocked = SessionStore::blocked(&product.sessions, id, host, schema);
        let blocked = blocked.await?;
        self.admitted(attendance, blocked, true)
    }

    /// The launch of a kept session where it `resumes` one, or else of a new one,
    /// blocking `blocked`: the configuration as the product left it, without them,
    /// admitted, its sessions approved as the host says and kept where the host was
    /// configured to keep them. One whose root would lack what its product cannot run
    /// without, whatever withdrew it, is refused. This is the one place a launch is
    /// prepared.
    fn admitted(
        self,
        attendance: Attendance,
        blocked: ModeCapabilities,
        resumes: bool,
    ) -> Result<Launch, LaunchError> {
        let Self {
            mut host,
            remembered: (model, mode),
            approvals,
        } = self;
        host.config.block(&blocked);
        let config = &host.config.into_runtime()?;
        let model = select_model(config, model.as_ref());
        let context = (attendance, host.product.profile.root_mode);
        let mode = select_mode(config, mode.as_ref(), context);
        let mcp = config.config().mcp.keys().cloned().collect();
        let launch = Launch {
            product: host.product,
            model,
            mode,
            approvals,
            starts: config.config().default_approvals,
            mcp,
            attendance,
            blocked,
            resumes,
        };
        let root = launch.new_root(&config.config().modes[&launch.mode]);
        let profile = &launch.product.profile;
        profile.runs_holding(|capability| root.contains(capability))?;
        Ok(launch)
    }
}

/// The remembered model where the configuration has it, else its default.
fn select_model(config: &RuntimeConfig, saved: Option<&ModelRef>) -> ConfiguredModel {
    saved
        .and_then(|name| config.select_model(name).ok())
        .unwrap_or_else(|| config.default_model())
}

/// The root's mode: at a terminal, the `remembered` one while the root may run in it;
/// else the configured default.
fn select_mode(
    config: &RuntimeConfig,
    remembered: Option<&ModeName>,
    (attendance, root): (Attendance, RootMode),
) -> ModeName {
    let remembered = match attendance {
        Attendance::Attended => remembered,
        Attendance::Batch => None,
    };
    (remembered.and_then(|mode| config.select_mode(mode, root).ok()))
        .unwrap_or_else(|| config.default_mode())
        .clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selection_prefers_remembered_then_default() {
        let second = "      second:\n        model: second-fixture\n        max_context: 128000\n        max_output: 4096\n";
        let yaml = format!("{}{second}", super::super::tests::CONFIG);
        let config = crate::config::Config::from_yaml(&yaml).unwrap();
        let config = config.into_runtime().unwrap();
        let name = |name: &str| name.parse::<ModelRef>().unwrap();
        for (saved, expected) in [
            (Some("test/second"), "test/second"),
            (Some("test/removed"), "test/first"),
            (None, "test/first"),
        ] {
            let saved = saved.map(name);
            let model = select_model(&config, saved.as_ref());
            assert_eq!(model.name(), name(expected));
        }
    }

    /// The remembered mode applies only at a terminal whose root can switch.
    #[test]
    fn the_remembered_mode_applies_only_to_an_attended_switchable_root() {
        let mut config = super::super::tests::test_config();
        let live: ModeName = "live".parse().unwrap();
        config
            .modes
            .insert(live.clone(), config.modes["general"].clone());
        let config = config.into_runtime().unwrap();
        let default = config.default_mode().clone();
        let select =
            |attendance, root_mode| select_mode(&config, Some(&live), (attendance, root_mode));
        use {Attendance::*, RootMode::*};
        assert_eq!(select(Attended, Switchable), live);
        assert_eq!(select(Attended, Fixed), default);
        assert_eq!(select(Batch, Switchable), default);
    }
}
