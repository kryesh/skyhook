use skyhook_display::tool::policy::{Capability, HostCapability, HostCapabilityDeclaration};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SecurityCapability {
    Research,
    Verdict,
    Test,
    /// Begin the work the scheduler assigns: the modes it launches.
    Scheduled,
    /// Schedule the run and write its reports out: the root's alone.
    Coordinate,
    Live,
}

impl SecurityCapability {
    pub(crate) const ALL: [Self; 6] = [
        Self::Research,
        Self::Verdict,
        Self::Test,
        Self::Scheduled,
        Self::Coordinate,
        Self::Live,
    ];

    pub(crate) fn host(self) -> HostCapability {
        match self {
            Self::Research => "security.research",
            Self::Verdict => "security.verdict",
            Self::Test => "security.test",
            Self::Scheduled => "security.scheduled",
            Self::Coordinate => "security.coordinate",
            Self::Live => "security.live",
        }
        .parse()
        .expect("built-in security capability names are valid")
    }

    pub(crate) fn capability(self) -> Capability {
        Capability::Host(self.host())
    }

    /// How the sidebar names the capability.
    pub(crate) fn title(self) -> &'static str {
        match self {
            Self::Research => "Record research",
            Self::Verdict => "Decide verdicts",
            Self::Test => "Record tests",
            Self::Scheduled => "Begin scheduled work",
            Self::Coordinate => "Coordinate the run",
            Self::Live => "Work against a running target",
        }
    }
}

pub(crate) fn declarations() -> impl Iterator<Item = HostCapabilityDeclaration> {
    SecurityCapability::ALL
        .into_iter()
        .map(|capability| HostCapabilityDeclaration {
            name: capability.host(),
            title: capability.title().into(),
        })
}
