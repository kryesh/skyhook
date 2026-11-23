//! What a call needs authorized: resources, the permissions over them, and the
//! grants an approval proposes.
use serde::{Deserialize, Serialize};

use skyhook_base::enums::{Kinds, NamedEnum};
use skyhook_config::target::TargetName;
use skyhook_config::target::TargetRef;

use super::{Capability, HostCapabilityDeclaration};

/// The wire format is `{namespace, segments}`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, Hash, Kinds)]
#[serde(into = "ResourceWire", try_from = "ResourceWire")]
#[kinds(name = ResourceKind, serde(rename_all = "snake_case"))]
pub enum ResourceId {
    Workspace {
        target: TargetRef,
        path: String,
    },
    Path {
        target: TargetRef,
        components: Vec<String>,
    },
    Network {
        target: TargetRef,
        origin: String,
    },
    Route {
        destination: TargetName,
        hops: Vec<(TargetName, u64)>,
    },
    Session {
        name: String,
    },
    Mcp {
        server: String,
        tool: String,
    },
}

#[derive(Serialize, Deserialize)]
struct ResourceWire {
    namespace: ResourceKind,
    segments: Vec<String>,
}

#[derive(Debug, thiserror::Error)]
#[error("the segments name no {0} resource")]
pub struct MalformedResource(ResourceKind);

impl ResourceId {
    #[must_use]
    pub fn workspace(target: &TargetRef, workspace: &skyhook_worker::op::TargetPath) -> Self {
        Self::Workspace {
            target: target.clone(),
            path: workspace.as_str().to_owned(),
        }
    }

    /// Callers obtain the normalized HTTP(S) origin from a validated URL parser,
    /// omitting path, query, user information and default ports.
    #[must_use]
    pub fn network(target: &TargetRef, normalized_origin: &str) -> Self {
        Self::Network {
            target: target.clone(),
            origin: normalized_origin.into(),
        }
    }

    #[must_use]
    pub fn session(name: impl Into<String>) -> Self {
        Self::Session { name: name.into() }
    }

    #[must_use]
    pub fn route(destination: TargetName, hops: Vec<(TargetName, u64)>) -> Self {
        Self::Route { destination, hops }
    }

    #[must_use]
    pub fn mcp(server: impl Into<String>, tool: impl Into<String>) -> Self {
        Self::Mcp {
            server: server.into(),
            tool: tool.into(),
        }
    }

    /// What a permission is used on, as a person reads it after its capability's title:
    /// a target other than the root is named.
    fn described(&self) -> String {
        let on = |target: &TargetRef| match target {
            TargetRef::Root => String::new(),
            TargetRef::Named(name) => format!(" on {name}"),
        };
        match self {
            Self::Workspace { target, path } => format!("in {path}{}", on(target)),
            Self::Path { target, components } => format!("{}{}", spelled(components), on(target)),
            Self::Network { target, origin } => format!("{origin}{}", on(target)),
            Self::Route { destination, hops } => {
                let via: Vec<_> = (hops.iter())
                    .map(|(hop, _)| hop.as_str())
                    .filter(|hop| *hop != destination.as_str())
                    .collect();
                match via.is_empty() {
                    true => format!("connect to {destination}"),
                    false => format!("connect to {destination} via {}", via.join(", ")),
                }
            }
            Self::Session { name } => format!("session {name}"),
            Self::Mcp { server, tool } => format!("{server}/{tool}"),
        }
    }

    fn contains(&self, other: &Self) -> bool {
        match (self, other) {
            (
                Self::Path { target, components },
                Self::Path {
                    target: other_target,
                    components: other_components,
                },
            ) => target == other_target && other_components.starts_with(components),
            (
                Self::Route { destination, hops },
                Self::Route {
                    destination: other_destination,
                    hops: other_hops,
                },
            ) => destination == other_destination && other_hops.starts_with(hops),
            _ => self == other,
        }
    }
}

impl From<ResourceId> for ResourceWire {
    fn from(resource: ResourceId) -> Self {
        let namespace = resource.kind();
        let segments = match resource {
            ResourceId::Workspace { target, path } => vec![target.into(), path],
            ResourceId::Path { target, components } => {
                std::iter::once(target.into()).chain(components).collect()
            }
            ResourceId::Network { target, origin } => vec![target.into(), origin],
            ResourceId::Route { destination, hops } => std::iter::once(destination.into())
                .chain(
                    hops.into_iter()
                        .flat_map(|(target, revision)| [target.into(), revision.to_string()]),
                )
                .collect(),
            ResourceId::Session { name } => vec![name],
            ResourceId::Mcp { server, tool } => vec![server, tool],
        };
        Self {
            namespace,
            segments,
        }
    }
}

impl TryFrom<ResourceWire> for ResourceId {
    type Error = MalformedResource;

    fn try_from(wire: ResourceWire) -> Result<Self, MalformedResource> {
        let segments = &mut wire.segments.into_iter();
        let target = |segment: Option<String>| TargetRef::try_from(segment?).ok();
        let resource = match wire.namespace {
            ResourceKind::Workspace => (target(segments.next()))
                .zip(segments.next())
                .map(|(target, path)| Self::Workspace { target, path }),
            ResourceKind::Path => target(segments.next()).map(|target| Self::Path {
                target,
                components: segments.collect(),
            }),
            ResourceKind::Network => (target(segments.next()))
                .zip(segments.next())
                .map(|(target, origin)| Self::Network { target, origin }),
            ResourceKind::Route => route(segments),
            ResourceKind::Session => segments.next().map(|name| Self::Session { name }),
            ResourceKind::Mcp => (segments.next())
                .zip(segments.next())
                .map(|(server, tool)| Self::Mcp { server, tool }),
        };
        let resource = resource.filter(|_| segments.next().is_none());
        resource.ok_or(MalformedResource(wire.namespace))
    }
}

/// A path's components joined as its target spelled them: with the separator its root
/// is, and none after a prefix or a root.
fn spelled(components: &[String]) -> String {
    let separator = (components.iter())
        .find(|component| matches!(component.as_str(), "/" | "\\"))
        .map_or("/", String::as_str);
    let mut path = String::new();
    for component in components {
        let joined = path.is_empty() || path.ends_with(separator) || component == separator;
        if !joined {
            path.push_str(separator);
        }
        path.push_str(component);
    }
    path
}

/// A route's destination, then each hop's target and revision.
fn route(segments: &mut impl Iterator<Item = String>) -> Option<ResourceId> {
    let destination = TargetName::try_from(segments.next()?).ok()?;
    let mut hops = Vec::new();
    while let Some(target) = segments.next() {
        let revision = segments.next()?.parse().ok()?;
        hops.push((TargetName::try_from(target).ok()?, revision));
    }
    Some(ResourceId::Route { destination, hops })
}

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq, Hash, NamedEnum)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalCoverage {
    Exact,
    Descendants,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq, Hash)]
pub struct ApprovalGrant {
    pub capability: Capability,
    pub resource: ResourceId,
    pub coverage: ApprovalCoverage,
}

impl ApprovalGrant {
    #[must_use]
    pub const fn exact(capability: Capability, resource: ResourceId) -> Self {
        Self {
            capability,
            resource,
            coverage: ApprovalCoverage::Exact,
        }
    }

    #[must_use]
    pub const fn descendants(capability: Capability, resource: ResourceId) -> Self {
        Self {
            capability,
            resource,
            coverage: ApprovalCoverage::Descendants,
        }
    }

    pub fn covers(&self, capability: &Capability, resource: &ResourceId) -> bool {
        self.capability == *capability
            && match self.coverage {
                ApprovalCoverage::Exact => self.resource == *resource,
                ApprovalCoverage::Descendants => self.resource.contains(resource),
            }
    }

    pub fn permits(&self, grant: &Self) -> bool {
        self.covers(&grant.capability, &grant.resource)
            && (self.coverage == ApprovalCoverage::Descendants
                || grant.coverage == ApprovalCoverage::Exact)
    }
}

/// A permission an invocation uses, and the coverage of the grant it proposes
/// for it. The proposal is derived from this permission's own capability and
/// resource, so it can never name a broader grant than the one shown.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PermissionUse {
    pub capability: Capability,
    pub resource: ResourceId,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proposed: Option<ApprovalCoverage>,
}

impl PermissionUse {
    /// A permission reviewed each time, proposing no grant.
    #[must_use]
    pub const fn new(capability: Capability, resource: ResourceId) -> Self {
        Self {
            capability,
            resource,
            proposed: None,
        }
    }

    /// A permission proposing a grant for exactly its resource.
    #[must_use]
    pub const fn exact(capability: Capability, resource: ResourceId) -> Self {
        Self {
            capability,
            resource,
            proposed: Some(ApprovalCoverage::Exact),
        }
    }

    /// A permission proposing a grant for its resource and its descendants.
    #[must_use]
    pub const fn descendants(capability: Capability, resource: ResourceId) -> Self {
        Self {
            capability,
            resource,
            proposed: Some(ApprovalCoverage::Descendants),
        }
    }

    /// What it permits, as a person reads it: its capability's title, a host
    /// capability's as `declared` titles it, then what it is used on.
    pub fn sentence(&self, declared: &[HostCapabilityDeclaration]) -> String {
        let title = self.capability.title(declared);
        format!("{title}: {}", self.resource.described())
    }

    /// Its sentence, then what the grant it proposes would cover.
    pub fn detail(&self, declared: &[HostCapabilityDeclaration]) -> String {
        let covers = match self.proposed {
            None => "",
            Some(ApprovalCoverage::Exact) => " (the proposed scope covers it)",
            Some(ApprovalCoverage::Descendants) => {
                " (the proposed scope covers it and everything below it)"
            }
        };
        format!("{}{covers}", self.sentence(declared))
    }

    pub fn proposed_grant(&self) -> Option<ApprovalGrant> {
        self.proposed.map(|coverage| ApprovalGrant {
            capability: self.capability.clone(),
            resource: self.resource.clone(),
            coverage,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    impl ResourceId {
        /// A test's own path, split as this host, the session's, splits it.
        pub fn path(target: &TargetRef, path: impl AsRef<std::path::Path>) -> Self {
            let components = (path.as_ref().components())
                .map(|component| component.as_os_str().to_str().unwrap().to_owned())
                .collect();
            Self::Path {
                target: target.clone(),
                components,
            }
        }
    }

    #[test]
    fn descendant_matching_preserves_vector_boundaries_and_route_identity() {
        let path = |path: &str| ResourceId::path(&skyhook_config::target::TargetRef::Root, path);
        let (parent, child) = (path("/a"), path("/a/b"));
        let exact = ApprovalGrant::exact(Capability::Read, parent.clone());
        let descendants = ApprovalGrant::descendants(Capability::Read, parent);
        assert!(!exact.covers(&Capability::Read, &child));
        assert!(descendants.covers(&Capability::Read, &child));
        assert!(!descendants.covers(&Capability::Write, &child));
        assert!(!descendants.covers(&Capability::Read, &path("/ab")));
        assert!(exact.permits(&exact));
        assert!(descendants.permits(&exact));
        assert!(!exact.permits(&descendants));
        let name = |name: &str| name.parse::<TargetName>().unwrap();
        let hops = vec![(name("jump"), 1), (name("build"), 2)];
        let route = ResourceId::route(name("build"), hops.clone());
        let grant = ApprovalGrant::descendants(Capability::Targets, route.clone());
        assert!(grant.covers(&Capability::Targets, &route));
        let longer = ResourceId::route(
            name("build"),
            vec![(name("jump"), 1), (name("build"), 2), (name("next"), 3)],
        );
        assert!(grant.covers(&Capability::Targets, &longer));
        assert!(
            !ApprovalGrant::descendants(Capability::Targets, longer)
                .covers(&Capability::Targets, &route)
        );
        assert!(!grant.covers(
            &Capability::Targets,
            &ResourceId::route(name("build"), vec![(name("jump"), 2), (name("build"), 2)])
        ));
    }

    /// Each resource a permission can be used on reads as a sentence after its
    /// capability's title, naming a target other than the root; a host capability
    /// reads by the title its product declares, and the detail adds what a proposed
    /// grant covers.
    #[test]
    fn a_permission_reads_as_what_it_permits_on_what() {
        let name = |name: &str| name.parse::<TargetName>().unwrap();
        let build = TargetRef::Named(name("build-1"));
        let path = |target: &TargetRef, parts: &[&str]| ResourceId::Path {
            target: target.clone(),
            components: parts.iter().map(|part| (*part).to_owned()).collect(),
        };
        let host: super::super::HostCapability = "security.run".parse().unwrap();
        let declared = [HostCapabilityDeclaration {
            name: host.clone(),
            title: "Run security research".into(),
        }];
        let via = vec![(name("gateway"), 3), (name("build-1"), 2)];
        let direct = vec![(name("build-1"), 2)];
        let exact = " (the proposed scope covers it)";
        let below = " (the proposed scope covers it and everything below it)";
        for (permission, sentence, covers) in [
            (
                PermissionUse::exact(Capability::Targets, ResourceId::route(name("build-1"), via)),
                "Use remote targets: connect to build-1 via gateway",
                exact,
            ),
            (
                PermissionUse::exact(
                    Capability::Targets,
                    ResourceId::route(name("build-1"), direct),
                ),
                "Use remote targets: connect to build-1",
                exact,
            ),
            (
                PermissionUse::new(
                    Capability::Exec,
                    ResourceId::workspace(&build, &"/work".into()),
                ),
                "Run commands: in /work on build-1",
                "",
            ),
            (
                PermissionUse::exact(
                    Capability::Write,
                    path(&TargetRef::Root, &["/", "work", "out.txt"]),
                ),
                "Write files: /work/out.txt",
                exact,
            ),
            (
                PermissionUse::exact(
                    Capability::Write,
                    path(&TargetRef::Root, &["/", "data", "logs\\", "today"]),
                ),
                "Write files: /data/logs\\/today",
                exact,
            ),
            (
                PermissionUse::descendants(
                    Capability::Read,
                    path(&build, &["C:", "\\", "Users", "dev"]),
                ),
                "Read files: C:\\Users\\dev on build-1",
                below,
            ),
            (
                PermissionUse::new(
                    Capability::Network,
                    ResourceId::network(&TargetRef::Root, "https://example.test"),
                ),
                "Fetch from the network: https://example.test",
                "",
            ),
            (
                PermissionUse::new(Capability::Mcp, ResourceId::mcp("search", "query")),
                "Use MCP tools: search/query",
                "",
            ),
            (
                PermissionUse::new(Capability::Host(host), ResourceId::session("security.run")),
                "Run security research: session security.run",
                "",
            ),
        ] {
            assert_eq!(permission.sentence(&declared), sentence);
            assert_eq!(permission.detail(&declared), format!("{sentence}{covers}"));
        }
    }

    #[test]
    fn network_resources_are_scoped_by_target_and_origin() {
        let resource = ResourceId::network(
            &skyhook_config::target::TargetRef::Root,
            "https://example.test",
        );
        let grant = ApprovalGrant::exact(Capability::Network, resource.clone());
        assert!(grant.covers(&Capability::Network, &resource));
        for other in [
            ResourceId::network(&"build".parse().unwrap(), "https://example.test"),
            ResourceId::network(
                &skyhook_config::target::TargetRef::Root,
                "http://example.test",
            ),
            ResourceId::network(
                &skyhook_config::target::TargetRef::Root,
                "https://example.test:8443",
            ),
            ResourceId::network(
                &skyhook_config::target::TargetRef::Root,
                "https://other.test",
            ),
        ] {
            assert!(!grant.covers(&Capability::Network, &other));
        }
        assert!(!grant.covers(&Capability::Read, &resource));
    }
}
