//! The routes connections follow.

use serde::Serialize;

use skyhook_config::target::{Endpoint, Source, SshOptions, TargetDefinition, TargetName, Walk};
use skyhook_display::tool::policy::{Capability, PermissionUse, ResourceId};

/// How a connection reaches its destination: a snapshot of the registry, which may
/// since have changed.
#[derive(Clone, Debug, PartialEq)]
pub struct Route {
    pub origin: Start,
    /// The `via` targets the connection's SSH process jumps through, outermost first.
    pub jumps: Vec<SshJump>,
    pub destination: TargetDefinition,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Start {
    /// The session's root; for a machine its host links, the host.
    Root,
    /// The worker of the target this route reaches.
    Target(Box<Route>),
}

#[derive(Clone)]
pub(crate) enum Reach {
    Root(std::sync::Arc<dyn crate::remote::RootConnector>),
    Route(Box<Route>),
}

impl From<Route> for Reach {
    fn from(route: Route) -> Self {
        Self::Route(Box::new(route))
    }
}

impl Reach {
    /// What it reaches, by each target it depends on: none to the root.
    pub(crate) fn identity(&self) -> Revisions {
        match self {
            Self::Root(_) => Vec::new(),
            Self::Route(route) => route.identity(),
        }
    }

    /// What connecting needs approved: nothing to the root, which is the session's own.
    pub(crate) fn permissions(&self) -> Vec<PermissionUse> {
        match self {
            Self::Root(_) => Vec::new(),
            Self::Route(route) => route.permissions(),
        }
    }

    /// What an approval of the connection is shown: a route's targets.
    pub(crate) fn authorization_arguments(&self) -> Option<RouteArguments> {
        match self {
            Self::Root(_) => None,
            Self::Route(route) => Some(route.authorization_arguments()),
        }
    }
}

/// A `via` target: an SSH hop within the connection its destination's origin starts.
#[derive(Clone, Debug, PartialEq)]
pub struct SshJump {
    pub name: TargetName,
    pub source: Source,
    pub revision: u64,
    pub host: String,
    pub ssh: SshOptions,
}

impl Route {
    pub(crate) fn walked(walk: Walk<'_>) -> Self {
        let origin = match walk.origin {
            Some(origin) => Start::Target(Box::new(Self::walked(*origin))),
            None => Start::Root,
        };
        let jumps = walk.jumps.into_iter().map(|(jump, remote, ssh)| SshJump {
            name: jump.name.clone(),
            source: jump.source,
            revision: jump.revision,
            host: remote.host.clone(),
            ssh: ssh.clone(),
        });
        Self {
            origin,
            jumps: jumps.collect(),
            destination: walk.destination.clone(),
        }
    }

    /// The route to the target whose worker starts this connection.
    pub(crate) fn origin(&self) -> Option<&Route> {
        match &self.origin {
            Start::Target(origin) => Some(origin),
            Start::Root => None,
        }
    }

    /// Each target on the route with its revision, outermost first.
    pub fn identity(&self) -> Revisions {
        let mut identity = self.origin().map_or_else(Vec::new, Route::identity);
        identity.extend((self.jumps.iter()).map(|jump| (jump.name.clone(), jump.revision)));
        identity.push((self.destination.name.clone(), self.destination.revision));
        identity
    }

    /// Connecting needs target approval.
    pub fn permissions(&self) -> Vec<PermissionUse> {
        let resource = ResourceId::route(self.destination.name.clone(), self.identity());
        vec![PermissionUse::exact(Capability::Targets, resource)]
    }

    pub fn authorization_arguments(&self) -> RouteArguments {
        let destination = &self.destination;
        RouteArguments {
            destination: destination.name.clone(),
            origin: destination.origin().cloned(),
            route: self.hops(),
        }
    }

    /// Each target on the route as its definition reaches it, outermost first.
    fn hops(&self) -> Vec<RouteHop> {
        let mut hops = self.origin().map_or_else(Vec::new, Route::hops);
        hops.extend(self.jumps.iter().map(|jump| RouteHop::Remote {
            name: jump.name.clone(),
            host: jump.host.clone(),
            user: jump.ssh.user.clone().map(String::from),
        }));
        let destination = &self.destination;
        let name = destination.name.clone();
        hops.push(match &destination.endpoint {
            Endpoint::Remote(remote) => RouteHop::Remote {
                name,
                host: remote.host.clone(),
                user: remote.connection.user(),
            },
            Endpoint::Daemon(_) => RouteHop::Daemon {
                name,
                r#type: Linked::Daemon,
            },
        });
        hops
    }
}

/// What an approval of a connection along a route is shown of it.
#[derive(Clone, Debug, Serialize)]
pub struct RouteArguments {
    pub destination: TargetName,
    pub origin: Option<TargetName>,
    /// Every target the connection passes through, outermost first.
    pub route: Vec<RouteHop>,
}

/// A target on a route as its definition reaches it: an approval shows where each
/// one leads, so a redefined origin or jump is seen for what it now is.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum RouteHop {
    Remote {
        name: TargetName,
        host: String,
        /// Who it logs in as; none is the user OpenSSH picks where its connection starts.
        #[serde(skip_serializing_if = "Option::is_none")]
        user: Option<String>,
    },
    Daemon {
        name: TargetName,
        r#type: Linked,
    },
}

/// What reaches a machine its session's host links.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Linked {
    Daemon,
}

/// The revision of each target something depends on, outermost first.
pub type Revisions = Vec<(TargetName, u64)>;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::target::TargetError;
    use skyhook_config::target::{InvalidTarget, Origin, RouteError, TargetEdge, TargetField};
    use skyhook_tools::error::AdmissionError;

    fn name(name: &str) -> TargetName {
        name.parse().unwrap()
    }

    #[test]
    fn admission_errors_never_carry_submitted_values_or_aliases() {
        let private = || "private-submitted-target".to_owned();
        let named = || name(&private());
        for error in [
            InvalidTarget::InvalidHost(private()).into(),
            InvalidTarget::ReservedSshOption(private()).into(),
            InvalidTarget::InvalidHostKeyChecking(private()).into(),
            InvalidTarget::InvalidHostKeyUpdates(private()).into(),
            InvalidTarget::DedicatedSshOption(private(), TargetField::SshKey).into(),
            InvalidTarget::ProxyCommandWithVia(named()).into(),
            InvalidTarget::ViaIsOrigin(named()).into(),
            RouteError::OriginMismatch {
                target: named(),
                jump: named(),
                origin: Origin::Target(named()).into(),
                jump_origin: Origin::Target(named()).into(),
            }
            .into(),
            TargetError::Unknown(named()),
            TargetError::Unavailable(named(), crate::target::Unavailable::System),
            RouteError::UnknownReference {
                target: named(),
                edge: TargetEdge::Via,
                reference: named(),
            }
            .into(),
            RouteError::Cycle(named()).into(),
            RouteError::SecretsInOneConnection {
                first: named(),
                second: named(),
            }
            .into(),
            InvalidTarget::WinrmVia(named()).into(),
            RouteError::NotJumpable {
                target: named(),
                jump: named(),
                kind: skyhook_config::target::TargetType::Daemon,
            }
            .into(),
        ] {
            let diagnostic = AdmissionError::from(error).diagnostic();
            let saved = serde_json::to_string(&diagnostic).unwrap();
            assert!(!saved.contains(&private()), "{saved}");
        }
    }
}
