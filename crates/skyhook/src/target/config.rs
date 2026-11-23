//! The configured targets.
use std::{
    collections::BTreeMap,
    sync::{Arc, PoisonError, RwLock},
};

use serde::Serialize;
use skyhook_base::decode::{Context, Decode, Expected, Layer, Node};
use skyhook_config::target::{
    Connection, Endpoint, Password, RouteError, SshAuth, TargetConfig, TargetEdge, TargetName,
    TargetRef,
};
use skyhook_worker::secret::Credential;

use super::{Source, TargetDefinition};
use crate::config::Refused;
use crate::target::TargetError;

/// Named targets. A later configuration layer replaces a same-named target whole.
#[derive(Clone, Debug, Default, Serialize, Decode)]
#[serde(transparent)]
pub struct TargetsConfig {
    pub entries: BTreeMap<String, TargetEntry>,
}

/// Which routes of the configured targets a check refuses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Routes {
    /// Every one: the configuration defines every target there is.
    Complete,
    /// Every one but a route through a target it does not define, which a later layer
    /// may.
    Layer,
    /// None: each session leaves out a target whose route does not hold among what its
    /// host gives it.
    Sessions,
}

impl TargetsConfig {
    /// Every refusal of the configured targets, by the path of the setting refused: each
    /// target's own settings, then its route through the others as `routes` says. What a
    /// route refuses of another target is refused once, at that target. A target no
    /// session takes, as one of the system's routed through a redefinition, is not
    /// judged: no layer is refused for a target of another's.
    pub(crate) fn refusals(&self, routes: Routes) -> Vec<Refused> {
        let (mut refusals, mut definitions) = (Vec::new(), BTreeMap::new());
        for (name, entry) in &self.entries {
            match entry.definition(name.clone()) {
                Ok(definition) => drop(definitions.insert(definition.name.clone(), definition)),
                Err(error) => refusals.push(refusal(name, &error, &definitions)),
            }
        }
        if routes == Routes::Sessions {
            return refusals;
        }
        for (name, error) in super::registry::refused(&definitions) {
            if routes == Routes::Complete || !unknown(&error) {
                refusals.push(refusal(name.as_str(), &error, &definitions));
            }
        }
        refusals
    }

    pub(crate) fn definitions(&self) -> Result<Vec<TargetDefinition>, TargetError> {
        (self.entries.iter())
            .map(|(name, entry)| entry.definition(name.clone()))
            .collect()
    }
}

/// A target a host configures, what a session can add itself, and the layer that
/// defines it.
#[derive(Clone, Debug, Serialize)]
pub struct TargetEntry {
    #[serde(flatten)]
    pub target: TargetConfig,
    #[serde(skip)]
    pub layer: Layer,
}

impl From<TargetConfig> for TargetEntry {
    fn from(target: TargetConfig) -> Self {
        Self {
            target,
            layer: Layer::default(),
        }
    }
}

impl Decode for TargetEntry {
    fn decode(node: &Node, cx: &mut Context) -> Option<Self> {
        let target = TargetConfig::decode(node, cx)?;
        let layer = node.at.layer;
        Some(Self {
            layer,
            ..target.into()
        })
    }
}

impl TargetEntry {
    pub fn definition(&self, name: String) -> Result<TargetDefinition, TargetError> {
        Ok(self.target.check(name, Source::Host(self.layer))?)
    }
}

/// The configuration's targets, split once: each as a session holds it, beside the
/// password the configuration gives it.
#[derive(Clone)]
pub(crate) struct ConfiguredTargets(Vec<(TargetDefinition, Option<Credential>)>);

impl ConfiguredTargets {
    pub(crate) fn of(configured: Vec<TargetDefinition>) -> Self {
        Self(configured.into_iter().map(split).collect())
    }

    /// These targets with `later`, a later layer's, each replacing a same-named one whole.
    pub(super) fn overlaid(&self, later: Vec<TargetDefinition>) -> Self {
        let later = later.into_iter().map(split);
        let targets: BTreeMap<_, _> = (self.0.iter().cloned())
            .chain(later)
            .map(|split| (split.0.name.clone(), split))
            .collect();
        Self(targets.into_values().collect())
    }

    pub(crate) fn without<T>(&self, left_out: &BTreeMap<TargetName, T>) -> Self {
        let kept = (self.0.iter()).filter(|(target, _)| !left_out.contains_key(&target.name));
        Self(kept.cloned().collect())
    }

    pub(crate) fn definitions(&self) -> Vec<TargetDefinition> {
        (self.0.iter().map(|(target, _)| target.clone())).collect()
    }

    fn read(&self) -> BTreeMap<TargetName, Credential> {
        let read = |(target, password): &(TargetDefinition, Option<Credential>)| {
            Some((target.name.clone(), password.clone()?))
        };
        self.0.iter().filter_map(read).collect()
    }
}

/// `target` as a session holds it, beside the password its configuration gives it.
fn split(mut target: TargetDefinition) -> (TargetDefinition, Option<Credential>) {
    let Endpoint::Remote(remote) = &mut target.endpoint else {
        return (target, None);
    };
    let password = remote.connection.password().and_then(Password::given);
    let password = password.cloned();
    remote.connection = configured(remote.connection.clone());
    (target, password)
}

/// `connection` as a session holds a configured target's: its password is the
/// configuration's, named and not copied.
fn configured(connection: Connection) -> Connection {
    let configured = Password::Configured;
    match connection {
        Connection::Ssh(mut ssh) => {
            ssh.auth = match ssh.auth {
                SshAuth::Agent => SshAuth::Agent,
                SshAuth::Key { path, password } => SshAuth::Key {
                    path,
                    password: password.map(|_| configured),
                },
                SshAuth::Password { .. } => SshAuth::Password {
                    password: configured,
                },
            };
            Connection::Ssh(ssh)
        }
        Connection::Winrm(mut winrm) => {
            winrm.auth = winrm.auth.with_password(configured);
            Connection::Winrm(winrm)
        }
    }
}

/// The passwords a session reads from its configuration, by target: those of its latest
/// reading of what configures its targets, which a root its host connects adds to.
#[derive(Clone, Default)]
pub(crate) struct ConfiguredPasswords(Arc<RwLock<BTreeMap<TargetName, Credential>>>);

/// A configured password the configuration no longer gives its target as the
/// session holds it.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("the configuration no longer gives a target on the route its password")]
pub(crate) struct PasswordUnconfigured;

impl ConfiguredPasswords {
    /// Hold the passwords `configured` gives in place of any read before. The session
    /// holds each configured target as `configured` defines it, so each is its own.
    pub(crate) fn read(&self, configured: &ConfiguredTargets) {
        *self.0.write().unwrap_or_else(PoisonError::into_inner) = configured.read();
    }

    /// The credential `target`'s `password` is.
    pub(crate) fn credential(
        &self,
        target: &TargetName,
        password: &Password,
    ) -> Result<Credential, PasswordUnconfigured> {
        match password {
            Password::Given(credential) => Ok(credential.clone()),
            Password::Configured => {
                let read = self.0.read().unwrap_or_else(PoisonError::into_inner);
                read.get(target).cloned().ok_or(PasswordUnconfigured)
            }
        }
    }
}

/// Whether `error` refuses a route through a target no definition defines.
fn unknown(error: &TargetError) -> bool {
    matches!(
        error,
        TargetError::Route(RouteError::UnknownReference { .. })
    )
}

/// `error` of the target `name`, at the setting it refuses; an unknown reference lists
/// the names the reference could take instead.
fn refusal(
    name: &str,
    error: &TargetError,
    definitions: &BTreeMap<TargetName, TargetDefinition>,
) -> Refused {
    let path = skyhook_config::target::at(name.into(), error.field());
    match error {
        TargetError::Route(RouteError::UnknownReference {
            edge, reference, ..
        }) => {
            let root = (*edge == TargetEdge::Origin).then_some(TargetRef::Root);
            let others = (definitions.keys()).filter(|other| other.as_str() != name);
            let valid = root
                .into_iter()
                .chain(others.cloned().map(TargetRef::Named));
            let message = format!("{error}, {}", Expected(valid.collect()));
            Refused::new(path, message).about(skyhook_config::target::at(reference.to_string(), []))
        }
        error => Refused::new(path, error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refusals(text: &str) -> Vec<String> {
        let targets = skyhook_config::yaml::parse::<TargetsConfig>(text).unwrap();
        let refusals = targets.refusals(Routes::Complete).into_iter();
        refusals
            .map(|refused| format!("{}: {}", refused.path, refused.message))
            .collect()
    }

    #[test]
    fn root_is_implicit() {
        for text in [
            "root:\n  host: root\n  transport: {ssh: {}}",
            "a:\n  host: a\n  transport: {ssh: {}}\n  via: root",
        ] {
            assert_eq!(refusals(text).len(), 1, "{text}");
        }
        assert!(refusals("a:\n  host: a\n  transport: {ssh: {}}\n  origin: root").is_empty());
    }

    /// A refusal names the target's setting it refuses, and a reference refused lists
    /// what it could name instead.
    #[test]
    fn refusals_name_the_setting_and_references_name_configured_targets() {
        let two = "a:\n  host: a\n  transport: {ssh: {}}\nb:\n  host: b\n  transport: {ssh: {}}\n";
        assert_eq!(
            refusals(&format!("{two}  via: c")),
            ["targets.b.via: target `b` references unknown via target `c`, expected one of `a`"]
        );
        assert_eq!(
            refusals(&format!("{two}  origin: c")),
            [
                "targets.b.origin: target `b` references unknown origin target `c`, expected one \
              of `root`, `a`"
            ]
        );
        for valid in ["via: a", "origin: a", "origin: root"] {
            assert!(refusals(&format!("{two}  {valid}")).is_empty(), "{valid}");
        }
        // A route through another target's bad setting is that target's refusal alone.
        let gateway = "app:\n  host: app\n  transport: {ssh: {}}\n  origin: gateway\ngateway:\n  host: g\n  transport: {ssh: {}}\n";
        assert_eq!(
            refusals(&format!("{gateway}  via: missing")),
            [
                "targets.gateway.via: target `gateway` references unknown via target `missing`, \
              expected one of `app`"
            ]
        );
        let missing =
            skyhook_config::yaml::parse::<TargetsConfig>("w:\n  os: windows").unwrap_err();
        assert_eq!(
            missing.to_string(),
            "2:3: `w`: missing required fields `host`, `transport`"
        );
    }
}
