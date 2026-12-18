//! Where a target's connection starts, and the rules of a route through the targets that
//! define it.
use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use skyhook_base::{decode::one_of, machine::MachineId};

use super::{
    ConnectionKind, Remote, SshOptions, TargetDefinition, TargetEdge, TargetName, TargetRef,
    TargetType,
};

/// Where a target's connection starts.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Origin {
    /// The session's root.
    #[default]
    Root,
    /// The worker of the target it names.
    Target(TargetName),
    /// A machine the session identified when it took the definition. The journal
    /// keeps the name as written; a route shows the machine's current name.
    Machine { name: TargetName, id: MachineId },
}

impl Origin {
    pub fn machine(&self) -> Option<MachineId> {
        match self {
            Self::Machine { id, .. } => Some(*id),
            Self::Root | Self::Target(_) => None,
        }
    }

    pub fn target(&self) -> Option<&TargetName> {
        match self {
            Self::Target(name) | Self::Machine { name, .. } => Some(name),
            Self::Root => None,
        }
    }
}

impl std::fmt::Display for Origin {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Root => write!(formatter, "`{}`", TargetRef::Root),
            Self::Target(name) | Self::Machine { name, .. } => write!(formatter, "`{name}`"),
        }
    }
}

/// A route that holds, borrowed from the targets that define it.
pub struct Walk<'a> {
    /// The route to the target the destination's origin names.
    pub origin: Option<Box<Walk<'a>>>,
    /// The `via` targets the connection's SSH process jumps through, outermost first.
    pub jumps: Vec<(&'a TargetDefinition, &'a Remote, &'a SshOptions)>,
    pub destination: &'a TargetDefinition,
}

#[derive(Clone, Debug, Error)]
pub enum RouteError {
    #[error(
        "target `{target}` starts SSH from {origin}, but its jump `{jump}` starts from {jump_origin}; give them the same origin"
    )]
    OriginMismatch {
        target: TargetName,
        jump: TargetName,
        origin: Box<Origin>,
        jump_origin: Box<Origin>,
    },
    #[error("target `{target}`: {}; `{jump}` is `{}`", jumps(), kind.as_str())]
    NotJumpable {
        target: TargetName,
        jump: TargetName,
        kind: TargetType,
    },
    #[error("target `{target}` references unknown {edge} target `{reference}`")]
    UnknownReference {
        target: TargetName,
        edge: TargetEdge,
        reference: TargetName,
    },
    #[error("target route contains a cycle at `{0}`")]
    Cycle(TargetName),
    #[error(
        "target `{second}` needs the secrets of both `{first}` and itself in one SSH connection, which types only one; reach `{second}` from `{first}`, or a target after it, with `origin` instead of `via`"
    )]
    SecretsInOneConnection {
        first: TargetName,
        second: TargetName,
    },
}

impl RouteError {
    /// The target whose setting the error refuses: a route crosses other targets, and
    /// what it refuses of one is that target's to answer for.
    pub fn target(&self) -> &TargetName {
        match self {
            Self::OriginMismatch { target, .. }
            | Self::NotJumpable { target, .. }
            | Self::UnknownReference { target, .. }
            | Self::SecretsInOneConnection { second: target, .. }
            | Self::Cycle(target) => target,
        }
    }

    /// The field of that target the error refuses; none refuses the target as a whole.
    pub fn field(&self) -> Option<&'static str> {
        match self {
            Self::NotJumpable { .. } => Some("via"),
            Self::OriginMismatch { .. } => Some("origin"),
            Self::UnknownReference { edge, .. } => Some(edge.as_str()),
            Self::Cycle(_) | Self::SecretsInOneConnection { .. } => None,
        }
    }
}

/// What a `via` must name: a target of a transport that can be jumped through.
pub fn jumps() -> String {
    let kinds = ConnectionKind::ALL.into_iter().filter(|kind| kind.jumps());
    let kinds = one_of(kinds.map(ConnectionKind::as_str));
    format!("`via` must name a target of type {kinds}")
}

/// Follow named targets and bound machine origins. A target and a machine of
/// the same name are not interchangeable, nor are two machines.
pub fn route<'a>(
    targets: &'a BTreeMap<TargetName, TargetDefinition>,
    destination: &'a TargetDefinition,
) -> Result<Walk<'a>, RouteError> {
    walk(
        targets,
        destination,
        &mut BTreeSet::from([&destination.name]),
    )
}

/// The route to `destination`, a target of `targets`, through no target already
/// `visited`. Jumps belong to the connection their destination's origin starts, so a
/// jump's key paths and agent are never reinterpreted on another machine: each is an SSH
/// target of that origin. That connection's one terminal shows every prompt, so at most
/// one of its targets has a secret: two could be told apart only by reading their
/// prompts.
fn walk<'a>(
    targets: &'a BTreeMap<TargetName, TargetDefinition>,
    destination: &'a TargetDefinition,
    visited: &mut BTreeSet<&'a TargetName>,
) -> Result<Walk<'a>, RouteError> {
    let name = &destination.name;
    let Some(remote) = destination.remote() else {
        return Ok(Walk {
            origin: None,
            jumps: Vec::new(),
            destination,
        });
    };
    let (origin, connection) = (&remote.origin, &remote.connection);
    let mut reference = |from: &TargetName, edge, reference: &'a TargetName| {
        if !visited.insert(reference) {
            return Err(RouteError::Cycle(reference.clone()));
        }
        targets
            .get(reference)
            .filter(|target| edge == TargetEdge::Via || target.machine() == origin.machine())
            .ok_or_else(|| RouteError::UnknownReference {
                target: from.clone(),
                edge,
                reference: reference.clone(),
            })
    };
    let mut jumps = Vec::new();
    let (mut from, mut target) = (name, destination);
    while let Some(via) = target.via() {
        let jump = reference(from, TargetEdge::Via, via)?;
        let Some((remote, ssh)) = jump.jump() else {
            return Err(RouteError::NotJumpable {
                target: from.clone(),
                jump: via.clone(),
                kind: jump.kind(),
            });
        };
        if remote.origin != *origin {
            return Err(RouteError::OriginMismatch {
                target: from.clone(),
                jump: via.clone(),
                origin: origin.clone().into(),
                jump_origin: remote.origin.clone().into(),
            });
        }
        jumps.push((jump, remote, ssh));
        (from, target) = (via, jump);
    }
    jumps.reverse();
    let ssh = (jumps.iter()).map(|(jump, _, ssh)| (&jump.name, *ssh));
    let connection = ssh.chain(connection.ssh().map(|ssh| (name, ssh)));
    let mut secrets = connection.filter_map(|(name, ssh)| ssh.auth.password().map(|_| name));
    if let (Some(first), Some(second)) = (secrets.next(), secrets.next()) {
        return Err(RouteError::SecretsInOneConnection {
            first: first.clone(),
            second: second.clone(),
        });
    }
    let origin = match origin.target() {
        Some(at) => {
            let target = reference(name, TargetEdge::Origin, at)?;
            Some(Box::new(walk(targets, target, visited)?))
        }
        None => None,
    };
    Ok(Walk {
        origin,
        jumps,
        destination,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::target::{Source, TargetConfig};
    use serde_json::{Value, json};
    use std::assert_matches;

    fn ssh(via: Option<&str>, origin: Option<&str>, password: Option<&str>) -> Value {
        let ssh = password.map_or_else(|| json!({}), |password| json!({"password": password}));
        json!({"host": "h", "transport": {"ssh": ssh}, "via": via, "origin": origin})
    }

    fn routed(targets: Value, name: &str) -> Result<(), RouteError> {
        let written: BTreeMap<String, TargetConfig> = serde_json::from_value(targets).unwrap();
        let checked = written.into_iter().map(|(name, config)| {
            let target = config.check(name, Source::Session).unwrap();
            (target.name.clone(), target)
        });
        let targets: BTreeMap<_, _> = checked.collect();
        route(&targets, &targets[&named(name)]).map(drop)
    }

    fn named(name: &str) -> TargetName {
        name.parse().unwrap()
    }

    #[test]
    fn a_reference_to_no_target_names_its_edge() {
        let via = json!({"invalid": ssh(Some("missing"), None, None)});
        let origin = json!({"invalid": ssh(None, Some("missing"), None)});
        for (targets, edge) in [(via, TargetEdge::Via), (origin, TargetEdge::Origin)] {
            assert_matches!(routed(targets, "invalid"), Err(RouteError::UnknownReference {
                target,
                edge: actual,
                reference,
            }) if target == named("invalid") && actual == edge && reference == named("missing"));
        }
    }

    /// The jumps of a route are SSH targets of one connection, which its destination's
    /// origin starts and which types at most one secret: an origin between two targets
    /// splits it in two, and a WinRM target is reached from an origin.
    #[test]
    fn jumps_are_ssh_targets_of_one_connection_from_one_origin() {
        let winrm = json!({"host": "w", "transport": {"winrm":
            {"user": "u", "password": "pw", "auth": "negotiate", "tls": "system"}}});
        let behind = json!({"win": winrm, "behind": ssh(Some("win"), None, None)});
        assert_matches!(
            routed(behind, "behind"),
            Err(RouteError::NotJumpable { jump, .. }) if jump == named("win")
        );
        let from = json!({"win": winrm, "behind": ssh(None, Some("win"), None)});
        routed(from, "behind").unwrap();
        let shim = ssh(None, None, None);
        let jump = ssh(None, Some("shim"), None);
        let started =
            json!({"shim": shim, "jump": jump, "destination": ssh(Some("jump"), None, None)});
        assert_matches!(
            routed(started, "destination"),
            Err(RouteError::OriginMismatch { jump_origin, .. })
                if *jump_origin == Origin::Target(named("shim"))
        );
        let remote = ssh(Some("root-jump"), Some("shim"), None);
        let from_root = json!({"shim": shim, "root-jump": ssh(None, None, None), "remote": remote});
        assert_matches!(
            routed(from_root, "remote"),
            Err(RouteError::OriginMismatch { jump_origin, .. }) if *jump_origin == Origin::Root
        );
        let gateway = ssh(None, None, Some("pw"));
        let two = json!({"gateway": gateway, "build": ssh(Some("gateway"), None, Some("pw"))});
        assert_matches!(routed(two, "build"), Err(RouteError::SecretsInOneConnection { first, second })
            if first == named("gateway") && second == named("build"));
        let split = json!({"gateway": gateway, "build": ssh(None, Some("gateway"), Some("pw"))});
        routed(split, "build").unwrap();
    }
}
