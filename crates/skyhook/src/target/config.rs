//! The configured targets.
use std::{
    collections::BTreeMap,
    sync::{Arc, PoisonError, RwLock},
};

use serde::Serialize;
use skyhook_base::decode::{Context, Decode, Expected, Layer, Node, Reach, Shape};
use skyhook_config::target::{
    Endpoint, Password, RouteError, TargetConfig, TargetEdge, TargetName, TargetRef,
};
use skyhook_worker::secret::{Credential, CredentialKind};

use super::{Source, Start, TargetDefinition, registry};
use crate::config::Refused;
use crate::target::TargetError;
use skyhook_base::machine::MachineId;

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

    /// Each target as a session holds it, beside what may read its password.
    pub(crate) fn definitions(&self) -> Result<Vec<(TargetDefinition, Reader)>, TargetError> {
        (self.entries.iter())
            .map(|(name, entry)| Ok((entry.definition(name.clone())?, entry.reader)))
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
    #[serde(skip)]
    pub reader: Reader,
}

/// What may read a configured target's password: whatever starts the target's
/// connection, or, where it is written as where it is read from in an entry bound to a
/// machine its writer owns, that machine alone.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Reader {
    #[default]
    Origin,
    Machine(MachineId),
}

impl From<TargetConfig> for TargetEntry {
    fn from(target: TargetConfig) -> Self {
        Self {
            target,
            layer: Layer::default(),
            reader: Reader::default(),
        }
    }
}

impl Decode for TargetEntry {
    fn decode(node: &Node, cx: &mut Context) -> Option<Self> {
        let target = TargetConfig::decode(node, cx)?;
        let reader = cx.bound().map_or(Reader::Origin, Reader::Machine);
        Some(Self {
            layer: node.at.layer,
            reader,
            ..target.into()
        })
    }

    fn describe(reach: Reach) -> Shape {
        TargetConfig::describe(reach)
    }
}

impl TargetEntry {
    pub fn definition(&self, name: String) -> Result<TargetDefinition, TargetError> {
        Ok(self.target.check(name, Source::Host(self.layer))?)
    }
}

/// The configuration's targets, split once: each as a session holds it, beside the
/// password the configuration gives it.
#[derive(Default)]
pub(crate) struct ConfiguredTargets {
    pub(crate) targets: registry::Entries,
    held: BTreeMap<TargetName, Held>,
}

/// A password the configuration gives, and what may read it.
struct Held {
    credential: Credential,
    reader: Reader,
}

impl Held {
    /// Whether a connection started on the machine `start`, where it starts on one, is
    /// handed the password: one written as its value anywhere, and one written as where
    /// it is read from wherever its reader is.
    fn readable(&self, start: Option<MachineId>) -> bool {
        match self.reader {
            Reader::Origin => true,
            Reader::Machine(machine) => {
                self.credential.kind() == CredentialKind::Literal || start == Some(machine)
            }
        }
    }
}

impl ConfiguredTargets {
    pub(crate) fn of(configured: Vec<TargetDefinition>) -> Self {
        Self::default().overlaid(
            configured
                .into_iter()
                .map(|target| (target, Reader::Origin)),
        )
    }

    /// A later layer replaces a same-named target whole, including its password.
    pub(super) fn overlaid(
        mut self,
        later: impl IntoIterator<Item = (TargetDefinition, Reader)>,
    ) -> Self {
        for (mut target, reader) in later {
            let name = &target.name;
            self.held.remove(name);
            if let Endpoint::Remote(remote) = &mut target.endpoint
                && let Some(credential) = remote.connection.take_password()
            {
                self.held.insert(name.clone(), Held { credential, reader });
            }
            self.targets.insert(name.clone(), target);
        }
        self
    }

    /// Judge routes without targets whose passwords their origins may not read.
    pub(super) fn readable(
        mut self,
        registry: &registry::TargetRegistry,
        root: Option<MachineId>,
    ) -> (Self, registry::Excluded) {
        let excluded = registry.prepare(&mut self.targets, root, |name, start| {
            self.held.get(name).is_none_or(|held| held.readable(start))
        });
        self.held.retain(|name, _| self.targets.contains_key(name));
        (self, excluded)
    }
}

/// The passwords a session reads from its configuration, by target: those of its latest
/// reading of what configures its targets, which a root its host connects adds to.
#[derive(Clone, Default)]
pub(crate) struct ConfiguredPasswords(Arc<RwLock<Read>>);

/// The passwords of a reading, and the machine the session's root is, where it is one.
#[derive(Default)]
struct Read {
    held: BTreeMap<TargetName, Held>,
    root: Option<MachineId>,
}

/// A configured password the configuration no longer gives its target as the
/// session holds it.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("the configuration no longer gives a target on the route its password")]
pub(crate) struct PasswordUnconfigured;

impl ConfiguredPasswords {
    /// Hold the passwords `configured` gives in place of any read before, for a session
    /// whose root is the machine `root` where it is one. The session holds each
    /// configured target as `configured` defines it, so each is its own.
    pub(crate) fn read(
        &self,
        configured: ConfiguredTargets,
        root: Option<MachineId>,
    ) -> registry::Entries {
        let ConfiguredTargets { targets, held } = configured;
        *self.0.write().unwrap_or_else(PoisonError::into_inner) = Read { held, root };
        targets
    }

    /// The credential `target`'s `password` is, for a connection that `start` starts:
    /// every configured password is handed here alone, and one its reader may not be
    /// handed from there is none.
    pub(crate) fn credential(
        &self,
        target: &TargetName,
        password: &Password,
        start: &Start,
    ) -> Result<Credential, PasswordUnconfigured> {
        match password {
            Password::Given(credential) => Ok(credential.clone()),
            Password::Configured => {
                let read = self.0.read().unwrap_or_else(PoisonError::into_inner);
                let start = match start {
                    Start::Root => read.root,
                    Start::Target(origin) => origin.destination.machine(),
                };
                let held = read.held.get(target).filter(|held| held.readable(start));
                held.map(|held| held.credential.clone())
                    .ok_or(PasswordUnconfigured)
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

    /// A configured password written as where it is read from, which one machine alone
    /// may read, is handed only to a connection that machine starts, from the target it
    /// is or from the session's root where the root is that machine; never from another
    /// machine, from a target, as a session's own of the machine's name, or from a root
    /// that is no machine. A password written as its value, and one any origin may read,
    /// are handed wherever the route starts.
    #[test]
    fn a_password_bound_to_a_machine_is_handed_only_to_a_connection_it_starts() {
        use crate::target::tests::{daemon, definition};
        let (own, other) = (MachineId(1), MachineId(2));
        let lab = |password: serde_json::Value| {
            let config = serde_json::json!({
                "host": "h", "origin": "mine",
                "transport": {"winrm":
                    {"user": "u", "password": password, "auth": "negotiate", "tls": "system"}},
            });
            let config: TargetConfig = serde_json::from_value(config).unwrap();
            config
                .check("lab".into(), Source::Host(Layer::User))
                .unwrap()
        };
        let from = |origin: TargetDefinition| {
            Start::Target(Box::new(super::super::Route {
                origin: Start::Root,
                jumps: Vec::new(),
                destination: origin,
            }))
        };
        let starts = [
            (from(daemon("mine", 1)), None, true),
            (from(daemon("mine", 2)), None, false),
            (from(definition("mine", "/", None)), None, false),
            (Start::Root, Some(own), true),
            (Start::Root, Some(other), false),
            (Start::Root, None, false),
        ];
        let configured = Password::Configured;
        let handed = |password: serde_json::Value, reader, start: &Start, root| {
            let targets = ConfiguredTargets::default().overlaid([(lab(password), reader)]);
            let passwords = ConfiguredPasswords::default();
            passwords.read(targets, root);
            passwords
                .credential(&"lab".parse().unwrap(), &configured, start)
                .is_ok()
        };
        let sourced = || serde_json::json!({"env": "PW"});
        for (start, root, from_own) in &starts {
            let bound = handed(sourced(), Reader::Machine(own), start, *root);
            assert_eq!(bound, *from_own, "{start:?} {root:?}");
            assert!(handed("pw".into(), Reader::Machine(own), start, *root));
            assert!(handed(sourced(), Reader::Origin, start, *root));
        }
    }
}
