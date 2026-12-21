use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};

use crate::target::{Route, Source, TargetDefinition, TargetError, Unavailable};
use skyhook_base::{decode::Layer, machine::MachineId};
use skyhook_config::target::Revisions;
use skyhook_config::target::{
    Endpoint, Origin, RouteError, TargetEdge, TargetName, check_settings,
};
use skyhook_display::tool::policy::ResourceId;

pub(crate) type Entries = BTreeMap<TargetName, TargetDefinition>;

pub(super) type Excluded = BTreeMap<TargetName, Unavailable>;

/// Routes left out when reading the configuration aren't journaled. Return
/// their reasons alongside the targets the session can actually take.
pub(crate) struct Configuration {
    pub(super) entries: Entries,
    pub(super) excluded: Excluded,
    pub(super) root: Option<MachineId>,
}

/// The session's targets as its journal defines them: those it started with and those
/// it added since, each at its revision. A rerouted target is no part of
/// the session, nor, once the session has read its configuration, is a configured one
/// the configuration now defines otherwise or not at all.
#[derive(Clone, Default)]
pub(crate) struct TargetRegistry {
    defined: Entries,
    /// What the configuration gives the session as it reads it, never journaled: a
    /// session reopened under another configuration takes what this gives it now.
    configured: Option<Entries>,
    root: Option<MachineId>,
    /// The usable targets, with machine origins resolved to their current routes.
    entries: Entries,
    excluded: Excluded,
    changed: bool,
}

/// A configured entry keeps its origin while its spelling stays the same. In
/// particular, a target's name does not become a machine's when the target goes.
/// A session addition is a fresh definition, even when replacing one of its own.
fn bind(
    target: &mut TargetDefinition,
    journal: &Entries,
    machine: impl FnOnce(&TargetName) -> Option<MachineId>,
) {
    let Endpoint::Remote(remote) = &mut target.endpoint else {
        return;
    };
    let Origin::Target(name) = &remote.origin else {
        return;
    };
    if target.source != Source::Session
        && let Some(old) = journal.get(&target.name)
        && old.source == target.source
        && let Some(previous) = old.remote()
        && previous.origin.target() == Some(name)
    {
        remote.origin.clone_from(&previous.origin);
    } else if *name != target.name
        && journal
            .get(name)
            .is_none_or(|held| held.source != Source::Session)
        && let Some(id) = machine(name)
    {
        remote.origin = Origin::Machine {
            name: name.clone(),
            id,
        };
    }
}

fn bind_all(targets: &mut Entries, journal: &Entries) {
    let machines: BTreeMap<_, _> = targets
        .values()
        .filter_map(|target| Some((target.name.clone(), target.machine()?)))
        .collect();
    for target in targets.values_mut() {
        bind(target, journal, |name| machines.get(name).copied());
    }
}

/// Only the route takes the machine's current name. While judging the configuration
/// the root participates as a daemon with its own provenance; the session itself
/// reaches it directly, even if another target has since taken its name.
fn resolved(mut entries: Entries, root: Option<MachineId>) -> Entries {
    let machines: HashMap<_, _> = entries
        .values()
        .filter_map(|target| Some((target.machine()?, target.name.clone())))
        .collect();
    for target in entries.values_mut() {
        if let Endpoint::Remote(remote) = &mut target.endpoint
            && let Origin::Machine { name, id } = &mut remote.origin
        {
            if let Some(current) = machines.get(id) {
                name.clone_from(current);
            } else if Some(*id) == root {
                remote.origin = Origin::Root;
            }
        }
    }
    entries
}

impl TargetRegistry {
    /// Resolve new names before testing where passwords can be read. Judge the
    /// resulting routes beside the session's own definitions, without replacing
    /// the names that will be journaled with the machines' current ones.
    pub(super) fn prepare(
        &self,
        configured: &mut Entries,
        root: Option<MachineId>,
        readable: impl Fn(&TargetName, Option<MachineId>) -> bool,
    ) -> Excluded {
        bind_all(configured, &self.defined);
        configured.retain(|name, target| {
            let start = match target.origin() {
                Some(_) => target.origin_machine(),
                None => root,
            };
            readable(name, start)
        });
        let left = if self.defined.is_empty() {
            unusable(configured)
        } else {
            let mut entries = configured.clone();
            for (name, target) in &self.defined {
                if target.source == Source::Session {
                    entries.insert(name.clone(), target.clone());
                }
            }
            unusable(&resolved(entries, root))
        };
        exclusions(configured, left)
    }

    /// Resolve the same definitions for a proposed addition and for the committed journal.
    fn effective(&self, addition: Option<&TargetDefinition>) -> Entries {
        let current = |target: &&TargetDefinition| {
            target.source == Source::Session
                || self.configured.as_ref().is_none_or(|configured| {
                    configured
                        .get(&target.name)
                        .is_some_and(|now| same(target, now))
                })
        };
        let entries = self
            .defined
            .values()
            .filter(current)
            .chain(addition)
            .map(|target| (target.name.clone(), target.clone()))
            .collect();
        resolved(entries, self.root)
    }

    fn refresh(&mut self) {
        self.entries = self.effective(None);
        // Rejudge every route present in the journal and still current,
        // retaining configuration exclusions only until the name is replaced.
        self.excluded
            .retain(|name, _| !self.entries.contains_key(name));
        let left = unusable(&self.entries);
        self.excluded.extend(exclusions(&mut self.entries, left));
    }

    pub(crate) fn configure(&mut self, configured: Configuration) {
        self.root = configured.root;
        self.configured = Some(configured.entries);
        // The journal may still be waiting for the configuration's new
        // revisions. Report the routes judged with them, not that partial view.
        self.entries = usable(self.effective(None));
        self.excluded = configured.excluded;
        self.changed = true;
    }

    /// What the journal must add for the session to hold what its configuration gives
    /// it: each configured target it holds otherwise or not at all, at its next
    /// revision, unless the session defines that name itself.
    pub(crate) fn reconfigured(&self) -> Vec<TargetDefinition> {
        let configured = self.configured.iter().flat_map(BTreeMap::values);
        (configured.filter_map(|now| {
            if self.root.is_some_and(|root| now.machine() == Some(root)) {
                return None;
            }
            let held = self.defined.get(&now.name);
            if held.is_some_and(|held| held.source == Source::Session || same(held, now)) {
                return None;
            }
            let revision = held.map_or(1, |held| held.revision.saturating_add(1));
            Some(TargetDefinition {
                revision,
                ..now.clone()
            })
        }))
        .collect()
    }

    /// The targets of a session whose journal holds `definitions` as their latest.
    pub(crate) fn opened(definitions: impl IntoIterator<Item = TargetDefinition>) -> Self {
        let defined = (definitions.into_iter())
            .map(|definition| (definition.name.clone(), definition))
            .collect();
        Self::from_entries(defined)
    }

    fn from_entries(defined: Entries) -> Self {
        let mut registry = Self {
            defined,
            ..Self::default()
        };
        registry.refresh();
        registry
    }

    /// Apply exactly the definitions the transaction journaled, before any
    /// caller or observer can see a route through only part of the batch.
    pub(crate) fn apply(&mut self, defined: Vec<TargetDefinition>) {
        if defined.is_empty() {
            return;
        }
        for target in defined {
            self.defined.insert(target.name.clone(), target);
        }
        self.refresh();
        self.changed = true;
    }

    /// The usable named targets with their current routes.
    pub(crate) fn iter(&self) -> impl Iterator<Item = &TargetDefinition> {
        self.entries.values()
    }

    /// Only a committed replacement or reading of the configuration updates
    /// the warnings viewers see, not opening the journal or trying an addition.
    pub(crate) fn take_warnings(&mut self) -> Option<Vec<String>> {
        std::mem::take(&mut self.changed).then(|| {
            self.excluded
                .iter()
                .map(|(name, reason)| format!("Target `{name}` unavailable: {reason}"))
                .collect()
        })
    }

    fn lookup(&self, name: &TargetName) -> Result<&TargetDefinition, TargetError> {
        self.entries
            .get(name)
            .ok_or_else(|| match self.excluded.get(name) {
                Some(reason) => TargetError::Unavailable(name.clone(), *reason),
                None => TargetError::Unknown(name.clone()),
            })
    }

    pub(crate) fn get(&self, name: &TargetName) -> Result<TargetDefinition, TargetError> {
        self.lookup(name).cloned()
    }

    pub(crate) fn route(&self, name: &TargetName) -> Result<Route, TargetError> {
        let destination = self.lookup(name)?;
        Ok(Route::walked(skyhook_config::target::route(
            &self.entries,
            destination,
        )?))
    }

    /// `definition` as the session would add it, at its next revision, if it is valid
    /// and every target the session now holds stays valid beside it.
    pub(crate) fn upsert(
        &self,
        definition: TargetDefinition,
    ) -> Result<TargetDefinition, TargetError> {
        let mut definition = definition;
        definition.source = Source::Session;
        definition.revision =
            (self.defined.get(&definition.name)).map_or(1, |old| old.revision.saturating_add(1));
        let current = self.configured.as_ref().unwrap_or(&self.defined);
        bind(&mut definition, &self.defined, |name| {
            current.get(name).and_then(TargetDefinition::machine)
        });
        let next = self.effective(Some(&definition));
        for (name, reason) in unusable(&next) {
            // A replacement can displace machine and system routes, but must not
            // break other routes. Old faults do not block unrelated additions.
            if name != definition.name && !self.entries.contains_key(&name) {
                continue;
            }
            // A session definition cannot itself be rerouted. Naming a target
            // left out of the session names an unknown one.
            if name == definition.name
                && let Unusable::Through(edge, reference) = reason
            {
                return Err(RouteError::UnknownReference {
                    target: name,
                    edge,
                    reference,
                }
                .into());
            }
            if let Some(error) = reason.refusal() {
                return Err(error);
            }
        }
        Ok(definition)
    }

    /// The revision of every target `resource` depends on, as those targets now
    /// stand: a named target and those it is routed through. None for a route
    /// that names another revision, or a target the session does not have.
    pub(crate) fn revisions(&self, resource: &ResourceId) -> Option<Revisions> {
        let route = |name: &TargetName| {
            let mut revisions: Revisions = self
                .backwards(name)
                .map(|target| (target.name.clone(), target.revision))
                .collect();
            revisions.reverse();
            (!revisions.is_empty()).then_some(revisions)
        };
        match resource {
            ResourceId::Workspace { target, .. }
            | ResourceId::Path { target, .. }
            | ResourceId::Network { target, .. } => target.name().map_or(Some(Vec::new()), route),
            ResourceId::Route { destination, hops } => {
                (hops.last()?.0 == *destination && self.stands(hops)).then(|| hops.clone())
            }
            ResourceId::Session { .. } | ResourceId::Mcp { .. } => Some(Vec::new()),
        }
    }

    /// Only validated routes are in `entries`: every jump shares its destination's
    /// origin. Follow jumps first, then that origin once, without building a route.
    fn backwards(&self, name: &TargetName) -> impl Iterator<Item = &TargetDefinition> {
        std::iter::successors(self.entries.get(name), move |target| {
            self.entries.get(target.via().or_else(|| target.origin())?)
        })
    }

    /// The whole route must still match: gaining or losing a hop changes the
    /// machine it reaches. The root's empty route always stands.
    pub(crate) fn stands(&self, route: &[(TargetName, u64)]) -> bool {
        route.last().is_none_or(|(destination, _)| {
            self.backwards(destination)
                .map(|target| (&target.name, target.revision))
                .eq(route.iter().rev().map(|(name, revision)| (name, *revision)))
        })
    }
}

pub(crate) fn pins(targets: &[TargetDefinition]) -> Revisions {
    (targets.iter())
        .map(|target| (target.name.clone(), target.revision))
        .collect()
}

/// Keep only a safe reason for an unusable dependency, not its definition,
/// the name of an origin or any credential details.
fn exclusions(entries: &mut Entries, left: BTreeMap<TargetName, Unusable>) -> Excluded {
    left.into_iter()
        .filter_map(|(name, reason)| {
            entries.remove(&name);
            let reason = match reason {
                Unusable::Rerouted => Unavailable::System,
                Unusable::Through(edge, _)
                | Unusable::Unroutable(RouteError::UnknownReference { .. }, edge, _) => {
                    Unavailable::Dependency(edge)
                }
                Unusable::Unroutable(_, edge, _) => Unavailable::Incompatible(edge),
                Unusable::Refused(_) => return None,
            };
            Some((name, reason))
        })
        .collect()
}

fn usable(mut entries: Entries) -> Entries {
    for name in unusable(&entries).keys() {
        entries.remove(name);
    }
    entries
}

/// Whether `held` defines what `now` does, at whatever revision.
fn same(held: &TargetDefinition, now: &TargetDefinition) -> bool {
    let TargetDefinition {
        name,
        os,
        workspace,
        endpoint,
        source,
        revision: _,
    } = held;
    *name == now.name
        && *os == now.os
        && *workspace == now.workspace
        && *endpoint == now.endpoint
        && *source == now.source
}

/// Why a target a session is given is no part of it.
#[derive(Clone, Debug)]
pub enum Unusable {
    Refused(TargetError),
    /// Its route is refused at the link its origin or its jump names.
    Unroutable(RouteError, TargetEdge, TargetName),
    /// One of the system's, it is routed through a target of another's.
    Rerouted,
    /// The target its origin or its jump names is no part of the session.
    Through(TargetEdge, TargetName),
}

/// Each of `configured`, laid over `machines`, each replacing a machine of its name, that a
/// session given them leaves out, with why: the one route rule, for a session and for
/// whoever judges targets beside the machines a host links.
pub fn judged(
    configured: Vec<TargetDefinition>,
    machines: Vec<TargetDefinition>,
) -> BTreeMap<TargetName, Unusable> {
    unusable(&laid(configured, machines))
}

/// The targets a session given `configured` and `machines` holds and may use: each laid as
/// [`judged`] lays them, but those it leaves out.
pub fn routable(
    configured: Vec<TargetDefinition>,
    machines: Vec<TargetDefinition>,
) -> Vec<TargetDefinition> {
    usable(laid(configured, machines)).into_values().collect()
}

/// `configured` laid over `machines`, each replacing a machine of its name, by name.
fn laid(
    configured: impl IntoIterator<Item = TargetDefinition>,
    machines: Vec<TargetDefinition>,
) -> Entries {
    let mut entries = (machines.into_iter().chain(configured))
        .map(|definition| (definition.name.clone(), definition))
        .collect();
    bind_all(&mut entries, &Entries::new());
    entries
}

impl Unusable {
    /// Only a fault of the target itself is grounds to refuse it where it is defined.
    fn refusal(self) -> Option<TargetError> {
        match self {
            Self::Refused(error) => Some(error),
            Self::Unroutable(route, ..) => Some(route.into()),
            Self::Rerouted | Self::Through(..) => None,
        }
    }
}

/// Judge provenance before route validity: what the system defines goes only where
/// the system sends it, even around a cycle. Traverse the reverse links once per
/// cause, not every path through a jump and its shared origin.
fn unusable(defined: &Entries) -> BTreeMap<TargetName, Unusable> {
    let mut through = BTreeMap::<_, Vec<_>>::new();
    let mut outside = Vec::new();
    let system = |target: &TargetDefinition| target.source == Source::Host(Layer::System);
    for target in defined.values() {
        if !system(target) {
            outside.push(&target.name);
        }
        for (edge, next) in target.links() {
            through.entry(next).or_default().push((edge, target));
        }
    }
    let mut left = BTreeMap::new();
    while let Some(next) = outside.pop() {
        for &(_, target) in through.get(next).into_iter().flatten() {
            if system(target) && !left.contains_key(&target.name) {
                left.insert(target.name.clone(), Unusable::Rerouted);
                outside.push(&target.name);
            }
        }
    }
    let mut spread = |left: &mut BTreeMap<TargetName, Unusable>| {
        let mut queue: VecDeque<_> = left.keys().cloned().collect();
        while let Some(next) = queue.pop_front() {
            for (edge, target) in through.remove(&next).into_iter().flatten() {
                if !left.contains_key(&target.name) {
                    left.insert(target.name.clone(), Unusable::Through(edge, next.clone()));
                    queue.push_back(target.name.clone());
                }
            }
        }
    };
    spread(&mut left);
    for (name, target) in defined {
        if left.contains_key(name) {
            continue;
        }
        let reason = match validate_entry(defined, target) {
            Ok(()) => continue,
            Err(TargetError::Route(route)) if route.target() != name => continue,
            Err(TargetError::Route(route)) => match link(defined, target, &route) {
                // A shadow can displace a machine. Its dependants lose their
                // origin, not their own validity, just like other missing routes.
                Some((TargetEdge::Origin, link)) if target.origin_machine().is_some() => {
                    Unusable::Through(TargetEdge::Origin, link)
                }
                Some((edge, link)) => Unusable::Unroutable(route, edge, link),
                None => Unusable::Refused(route.into()),
            },
            Err(error) => Unusable::Refused(error),
        };
        left.insert(name.clone(), reason);
    }
    spread(&mut left);
    left
}

/// The link of `target`, a target of `defined`, at which its route is refused for `error`:
/// what the error names, or, for a cycle, the origin or jump the cycle passes through.
fn link(
    defined: &Entries,
    target: &TargetDefinition,
    error: &RouteError,
) -> Option<(TargetEdge, TargetName)> {
    match error {
        RouteError::UnknownReference {
            edge, reference, ..
        } => Some((*edge, reference.clone())),
        RouteError::NotJumpable { jump, .. } | RouteError::OriginMismatch { jump, .. } => {
            Some((TargetEdge::Via, jump.clone()))
        }
        // The second secret is the target's own, the first one of its jumps'.
        RouteError::SecretsInOneConnection { .. } => Some((TargetEdge::Via, target.via()?.clone())),
        RouteError::Cycle(_) => target
            .links()
            .find(|(_, link)| reaches(defined, link, &target.name, &mut BTreeSet::new()))
            .map(|(edge, link)| (edge, link.clone())),
    }
}

fn reaches<'a>(
    defined: &'a Entries,
    from: &'a TargetName,
    to: &TargetName,
    seen: &mut BTreeSet<&'a TargetName>,
) -> bool {
    if from == to {
        return true;
    }
    seen.insert(from)
        && defined.get(from).is_some_and(|target| {
            target
                .links()
                .any(|(_, next)| reaches(defined, next, to, seen))
        })
}

/// Each target a session over `defined` takes that is refused, with why: what a route
/// refuses of another target it crosses is that target's refusal, not this one's. What
/// the session does not take is never judged.
pub(super) fn refused(defined: &Entries) -> impl Iterator<Item = (TargetName, TargetError)> {
    unusable(defined)
        .into_iter()
        .filter_map(|(name, reason)| Some((name, reason.refusal()?)))
}

fn validate_entry(entries: &Entries, target: &TargetDefinition) -> Result<(), TargetError> {
    if let Some(remote) = target.remote() {
        let (via, origin) = (remote.via.as_ref(), remote.origin.target());
        check_settings(&target.name, &remote.host, via, origin, &remote.connection)?;
    }
    skyhook_config::target::route(entries, target)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::target::{Start, tests::CONFIGURED};
    use skyhook_base::failure::Subject;
    use skyhook_config::target::{
        InvalidTarget, Origin, Password, RouteError, SshAuth, TargetConfig, TargetEdge,
    };
    use skyhook_tools::error::AdmissionError;
    use skyhook_worker::secret::Credential;
    use std::assert_matches;

    impl TargetRegistry {
        pub(crate) fn list(&self) -> Vec<TargetDefinition> {
            self.iter().cloned().collect()
        }

        /// The targets `definitions` make, if each the session takes is valid.
        pub(crate) fn from_definitions(
            definitions: impl IntoIterator<Item = TargetDefinition>,
        ) -> Result<Self, TargetError> {
            let registry = Self::from_entries(laid(definitions, Vec::new()));
            if let Some((_, error)) = refused(&registry.defined).next() {
                return Err(error);
            }
            Ok(registry)
        }
    }

    fn target(name: &str, via: Option<&str>) -> TargetDefinition {
        crate::target::tests::definition(name, ".", via)
    }

    fn name(name: &str) -> TargetName {
        name.parse().unwrap()
    }

    fn names(route: &Route) -> Vec<String> {
        (route.identity().into_iter())
            .map(|(name, _)| name.into())
            .collect()
    }

    /// A target the session added through a configured jump is left out once the
    /// configuration redefines that jump as one no route passes through: it is not
    /// listed or routed, the session's later additions are judged without it, a target
    /// added through it names an unknown one, and adding its name again replaces it.
    #[test]
    fn a_target_routed_through_a_jump_since_made_unjumpable_is_left_out() {
        let mut registry = reopen(TargetRegistry::default(), vec![target("jump", None)], None);
        let db = registry.upsert(target("db", Some("jump"))).unwrap();
        registry.apply(vec![db]);
        let winrm = crate::target::tests::winrm("jump", None);
        let mut registry = reopen(registry, vec![winrm], None);
        let listed = Vec::from_iter(registry.list().into_iter().map(|target| target.name));
        assert_eq!(listed, [name("jump")]);
        assert_matches!(
            registry.route(&name("db")),
            Err(TargetError::Unavailable(..))
        );
        registry.upsert(target("other", None)).unwrap();
        let through = |via| registry.upsert(target("x", Some(via))).map(drop);
        assert_matches!(
            through("db"),
            Err(TargetError::Route(RouteError::UnknownReference { .. }))
        );
        assert_matches!(
            through("jump"),
            Err(TargetError::Route(RouteError::NotJumpable { target, .. })) if target == name("x")
        );
        let db = registry.upsert(target("db", None)).unwrap();
        registry.apply(vec![db]);
        assert!(registry.route(&name("db")).is_ok());
    }

    #[test]
    fn routes_are_outermost_first_and_cycles_are_rejected() {
        let registry = TargetRegistry::from_definitions([
            target("edge", None),
            target("bastion", Some("edge")),
            target("build", Some("bastion")),
        ])
        .unwrap();
        let route = registry.route(&name("build")).unwrap();
        assert_eq!(names(&route), ["edge", "bastion", "build"]);
        let mut changed = target("edge", Some("build"));
        changed.source = Source::Session;
        let result = registry.upsert(changed);
        assert_matches!(result, Err(TargetError::Route(RouteError::Cycle(_))));
    }

    fn secret(mut target: TargetDefinition, password: &str) -> TargetDefinition {
        let password = Password::Given(Credential::Literal(password.into()));
        crate::target::tests::ssh_mut(&mut target).auth = SshAuth::Password { password };
        target
    }

    /// Once the session adds a target that one of the system's layer is routed through,
    /// the system's is no part of the session, nor is one routed through it: none is
    /// listed and lookups explain why, though a name the session adds again takes its next revision.
    /// So it stays whatever the session redefines that target as, whether or not the
    /// route through it would then hold, and the session's later additions are judged
    /// without it. One of the system's routed through nothing else stays.
    #[test]
    fn a_system_target_routed_through_one_the_session_adds_leaves_it() {
        let system = |mut target: TargetDefinition| {
            target.source = Source::Host(skyhook_base::decode::Layer::System);
            target
        };
        let behind = |mut target: TargetDefinition, origin: &str| {
            crate::target::tests::remote_mut(&mut target).origin = Origin::Target(name(origin));
            target
        };
        let mut registry = TargetRegistry::from_definitions([
            system(target("bastion", None)),
            system(target("kept", None)),
            system(behind(target("prod", None), "bastion")),
            system(secret(target("web", Some("bastion")), "system")),
            behind(target("mine", None), "prod"),
        ])
        .unwrap();
        let redefinitions = [
            target("bastion", None),
            crate::target::tests::winrm("bastion", None),
            behind(target("bastion", None), "kept"),
            secret(target("bastion", None), "mine"),
        ];
        for (revision, redefined) in (2..).zip(redefinitions) {
            let added = registry.upsert(redefined).unwrap();
            assert_eq!(added.revision, revision);
            registry.apply(vec![added]);
            let listed = Vec::from_iter(registry.list().into_iter().map(|target| target.name));
            assert_eq!(listed, [name("bastion"), name("kept")], "{revision}");
            for left_out in ["prod", "web", "mine"] {
                let route = registry.route(&name(left_out));
                let expected = if left_out == "mine" {
                    Unavailable::Dependency(TargetEdge::Origin)
                } else {
                    Unavailable::System
                };
                assert_matches!(route, Err(TargetError::Unavailable(at, reason)) if at == name(left_out) && reason == expected, "{revision}");
            }
            registry.upsert(target("other", None)).unwrap();
        }
        let through = registry.upsert(behind(target("other", None), "prod"));
        assert_matches!(
            through,
            Err(TargetError::Route(RouteError::UnknownReference { .. }))
        );
        assert_eq!(registry.upsert(target("prod", None)).unwrap().revision, 2);
        // Only the system's is rerouted: another's routed through it, on a cycle or not,
        // passes through a target left out, and a cycle of no rerouted target is refused.
        type Spec<'a> = (&'a str, bool, Option<&'a str>, Option<&'a str>);
        let judging = |specs: &[Spec]| {
            let defined = specs.iter().map(|&(at, system, origin, via)| {
                let mut target = target(at, via);
                if let Some(origin) = origin {
                    target = behind(target, origin);
                }
                if system {
                    target.source = Source::Host(skyhook_base::decode::Layer::System);
                }
                target
            });
            let shown = |(at, unusable): (TargetName, Unusable)| {
                let shown = match unusable {
                    Unusable::Rerouted => "rerouted".to_owned(),
                    Unusable::Through(edge, next) => format!("{edge} {next} unusable"),
                    Unusable::Unroutable(RouteError::Cycle(_), edge, next) => {
                        format!("cycle at {edge} {next}")
                    }
                    unusable => format!("{unusable:?}"),
                };
                format!("{at}: {shown}")
            };
            Vec::from_iter(judged(defined.collect(), Vec::new()).into_iter().map(shown))
        };
        for (specs, expected) in [
            (
                &[("a", false, Some("s"), None), ("s", true, Some("a"), None)][..],
                &["a: origin s unusable", "s: rerouted"][..],
            ),
            (
                &[("a", false, None, Some("s")), ("s", true, Some("a"), None)],
                &["a: via s unusable", "s: rerouted"],
            ),
            (
                &[("a", false, Some("s"), None), ("s", true, None, Some("a"))],
                &["a: origin s unusable", "s: rerouted"],
            ),
            (
                &[("a", false, None, Some("s")), ("s", true, None, Some("a"))],
                &["a: via s unusable", "s: rerouted"],
            ),
            (
                &[
                    ("a", false, Some("s"), None),
                    ("b", false, Some("a"), None),
                    ("s", true, Some("b"), None),
                ],
                &[
                    "a: origin s unusable",
                    "b: origin a unusable",
                    "s: rerouted",
                ],
            ),
            (
                &[
                    ("a", false, Some("s1"), None),
                    ("s1", true, Some("s2"), None),
                    ("s2", true, Some("a"), None),
                ],
                &["a: origin s1 unusable", "s1: rerouted", "s2: rerouted"],
            ),
            (
                &[
                    ("a", false, Some("s"), None),
                    ("b", false, None, None),
                    ("s", true, Some("b"), None),
                ],
                &["a: origin s unusable", "s: rerouted"],
            ),
            (&[("a", false, Some("a"), None)], &["a: cycle at origin a"]),
            (&[("s", true, Some("s"), None)], &["s: cycle at origin s"]),
            (
                &[("a", false, Some("s"), None), ("s", true, Some("s"), None)],
                &["a: origin s unusable", "s: cycle at origin s"],
            ),
        ] {
            assert_eq!(judging(specs), expected, "{specs:?}");
        }
    }

    #[test]
    fn a_route_nests_the_route_to_its_origin() {
        let shim = target("shim", None);
        let mut jump = target("jump", None);
        crate::target::tests::remote_mut(&mut jump).origin = Origin::Target(name("shim"));
        let mut destination = target("destination", Some("jump"));
        crate::target::tests::remote_mut(&mut destination).origin = Origin::Target(name("shim"));
        // Origins nest: deep's connection starts on destination, itself reached from shim.
        let mut deep = target("deep", None);
        crate::target::tests::remote_mut(&mut deep).origin = Origin::Target(name("destination"));
        let registry = TargetRegistry::from_definitions([shim, jump, destination, deep]).unwrap();
        let route = registry.route(&name("deep")).unwrap();
        assert_eq!(names(&route), ["shim", "jump", "destination", "deep"]);
        let deep = skyhook_config::target::TargetRef::Named(name("deep"));
        let workspace = ResourceId::workspace(&deep, &"/work".into());
        let revisions = registry.revisions(&workspace).unwrap();
        assert_eq!(revisions, route.identity());
        assert!(registry.stands(&revisions));
        assert!(!registry.stands(&revisions[1..]));
        // Each connection's route nests the route to the origin that starts it, and
        // keeps the jumps of the SSH process that origin starts.
        let shape = |route: &Route| {
            let jumps: Vec<_> = route
                .jumps
                .iter()
                .map(|jump| jump.name.to_string())
                .collect();
            (route.destination.name.to_string(), jumps)
        };
        let destination = route.origin().unwrap();
        let shim = destination.origin().unwrap();
        assert_eq!(shape(&route), ("deep".into(), vec![]));
        assert_eq!(
            shape(destination),
            ("destination".into(), vec!["jump".into()])
        );
        assert_eq!(
            (shape(shim), &shim.origin),
            (("shim".into(), vec![]), &Start::Root)
        );
        let from_config = |config: serde_json::Value| {
            let config: TargetConfig = serde_json::from_value(config).unwrap();
            config
                .check("h".into(), CONFIGURED)
                .map_err(TargetError::from)
        };
        let via_origin = from_config(
            serde_json::json!({"host": "h", "transport": {"ssh": {}}, "via": "shim", "origin": "shim"}),
        );
        assert_matches!(
            via_origin,
            Err(TargetError::Invalid(InvalidTarget::ViaIsOrigin(_)))
        );
        // `origin: root` spells the default; root is never a jump.
        let from_root = from_config(
            serde_json::json!({"host": "h", "transport": {"ssh": {}}, "origin": "root"}),
        );
        assert_eq!(from_root.unwrap().origin(), None);
        let via_root =
            from_config(serde_json::json!({"host": "h", "transport": {"ssh": {}}, "via": "root"}));
        assert_matches!(
            via_root,
            Err(TargetError::Invalid(InvalidTarget::RootCannotBeJump))
        );
        // A bad link is the link's fault, not the valid name's.
        for edge in [TargetEdge::Origin, TargetEdge::Via] {
            let bad = from_config(
                serde_json::json!({"host": "h", "transport": {"ssh": {}}, edge.to_string(): "bad target"}),
            );
            let error = bad.unwrap_err();
            assert_matches!(
                error,
                TargetError::Invalid(InvalidTarget::InvalidReference { edge: found })
                    if found == edge
            );
            let diagnostic = AdmissionError::from(error).diagnostic();
            assert_eq!(
                diagnostic.context.subject,
                Subject::argument([edge.to_string()])
            );
        }
    }

    fn from_home(at: &str) -> TargetDefinition {
        let mut target = target(at, None);
        crate::target::tests::remote_mut(&mut target).origin = Origin::Target(name("home"));
        target
    }

    fn reopen(
        previous: TargetRegistry,
        configured: Vec<TargetDefinition>,
        root: Option<MachineId>,
    ) -> TargetRegistry {
        let mut registry = TargetRegistry::opened(previous.defined.into_values());
        let (targets, excluded) =
            crate::target::ConfiguredTargets::of(configured).readable(&registry, root);
        registry.configure(Configuration {
            entries: targets.targets,
            excluded,
            root,
        });
        let changed = registry.reconfigured();
        registry.apply(changed);
        registry
    }

    /// A disappearing target is not an instruction to start its dependants from
    /// the root. Nor does taking the root's name redirect an existing origin.
    #[test]
    fn a_root_machine_and_a_target_of_its_name_are_distinct_origins() {
        use crate::target::tests::daemon;
        let root = Some(MachineId(7));
        let mut registry = reopen(
            TargetRegistry::default(),
            vec![daemon("home", 7), target("home", None), from_home("old")],
            root,
        );
        let held = registry.upsert(from_home("held")).unwrap();
        registry.apply(vec![held]);
        for at in ["old", "held"] {
            assert_eq!(names(&registry.route(&name(at)).unwrap()), ["home", at]);
        }
        let mut registry = reopen(
            registry,
            vec![daemon("home", 7), from_home("old"), from_home("fresh")],
            root,
        );
        for at in ["old", "held"] {
            assert_matches!(registry.route(&name(at)), Err(TargetError::Unavailable(..)));
        }
        assert!(registry.upsert(target("jumped", Some("home"))).is_err());
        let added = registry.upsert(from_home("added")).unwrap();
        registry.apply(vec![added]);
        let shadow = registry.upsert(target("home", None)).unwrap();
        registry.apply(vec![shadow]);
        let through = registry.upsert(from_home("through")).unwrap();
        registry.apply(vec![through]);
        let registry = reopen(
            registry,
            vec![daemon("renamed", 7), daemon("home", 8), from_home("fresh")],
            root,
        );
        for at in ["added", "fresh"] {
            assert_eq!(names(&registry.route(&name(at)).unwrap()), [at]);
        }
        let through = registry.route(&name("through")).unwrap();
        assert_eq!(
            through.origin().unwrap().destination.source,
            Source::Session
        );
        assert!(registry.route(&name("renamed")).is_err());

        // Even an unusable session target keeps the name.
        let broken = TargetDefinition {
            source: Source::Session,
            ..target("home", Some("gone"))
        };
        let registry = reopen(
            TargetRegistry::opened([broken]),
            vec![daemon("home", 7)],
            root,
        );
        assert_matches!(registry.upsert(from_home("new")),
            Err(TargetError::Route(RouteError::UnknownReference { reference, .. }))
                if reference == name("home"));
    }

    #[test]
    fn machine_origins_follow_the_id_across_rename_and_name_reuse() {
        use crate::target::tests::daemon;
        let mut registry = reopen(
            TargetRegistry::default(),
            vec![daemon("home", 7), from_home("configured")],
            None,
        );
        let held = registry.upsert(from_home("held")).unwrap();
        registry.apply(vec![held]);
        let before = registry.route(&name("held")).unwrap().identity();
        let mut registry = reopen(
            registry,
            vec![
                daemon("home", 8),
                daemon("lab", 7),
                from_home("configured"),
                from_home("new"),
            ],
            None,
        );
        assert!(!registry.stands(&before));
        for (at, machine, id) in [
            ("held", "lab", 7),
            ("configured", "lab", 7),
            ("new", "home", 8),
        ] {
            let route = registry.route(&name(at)).unwrap();
            assert_eq!(names(&route), [machine, at]);
            assert_eq!(
                route.origin().unwrap().destination.machine(),
                Some(MachineId(id))
            );
        }
        // Replacing the renamed machine with a session target displaces the routes
        // through it. Neither that target nor the new `home` inherits them.
        let lab = registry.upsert(target("lab", None)).unwrap();
        registry.apply(vec![lab]);
        for at in ["configured", "held"] {
            assert_matches!(registry.route(&name(at)), Err(TargetError::Unavailable(..)));
        }
        let registry = reopen(
            registry,
            vec![daemon("home", 8), from_home("configured")],
            None,
        );
        for at in ["configured", "held"] {
            assert_matches!(registry.route(&name(at)), Err(TargetError::Unavailable(..)));
        }
    }

    /// A WinRM target connects straight from its origin, any target, and does not jump;
    /// its password's form is checked as SSH's. Nothing jumps through a machine.
    #[test]
    fn winrm_targets_connect_from_an_origin() {
        use crate::target::tests::winrm;
        let registry =
            TargetRegistry::from_definitions([target("gateway", None), winrm("win", None)])
                .unwrap();
        let mut reached = winrm("inner", Some("win"));
        registry.upsert(reached.clone()).unwrap();
        crate::target::tests::remote_mut(&mut reached).via = Some(name("gateway"));
        assert_matches!(
            registry.upsert(reached),
            Err(TargetError::Invalid(InvalidTarget::WinrmVia(target))) if target == name("inner")
        );

        let config = |config: serde_json::Value| {
            let config: TargetConfig = serde_json::from_value(config).unwrap();
            config
                .check("h".into(), CONFIGURED)
                .map_err(TargetError::from)
        };
        let settings =
            serde_json::json!({"user": "u", "password": " ", "auth": "basic", "tls": "off"});
        let blank = config(serde_json::json!({"host": "h", "transport": {"winrm": settings}}));
        let error = blank.unwrap_err();
        let diagnostic = AdmissionError::from(error).diagnostic();
        assert_eq!(
            diagnostic.context.subject,
            Subject::argument(["transport", "winrm", "password"])
        );
        let windows = winrm("w", None);
        assert_eq!(windows.os, skyhook_base::host::Os::Windows);
        // A machine its host links is jumped through by no target.
        let machine = crate::target::tests::daemon("lab", 7);
        let jumped = TargetRegistry::from_definitions([machine, target("behind", Some("lab"))]);
        let daemon = skyhook_config::target::TargetType::Daemon;
        assert_matches!(
            jumped.err(),
            Some(TargetError::Route(RouteError::NotJumpable { kind, .. })) if kind == daemon
        );
    }

    /// The system's targets above an account's are rerouted however many levels they
    /// stand, each level a target and its jump started from the level below: the routes
    /// through them double with each level, so only a walk that reaches each target once
    /// returns.
    #[test]
    fn nested_shared_origins_are_rerouted_reaching_each_target_once() {
        let system = |at: String, origin: String, via: Option<String>| {
            let mut target = target(&at, via.as_deref());
            crate::target::tests::remote_mut(&mut target).origin = Origin::Target(name(&origin));
            target.source = Source::Host(Layer::System);
            (target.name.clone(), target)
        };
        let mut defined = Entries::from([(name("n0"), target("n0", None))]);
        for level in 1..=64 {
            let below = format!("n{}", level - 1);
            let jump = system(format!("j{level}"), below.clone(), None);
            let jumped = Some(jump.0.to_string());
            defined.extend([jump, system(format!("n{level}"), below, jumped)]);
        }
        let above = defined.keys().filter(|target| **target != name("n0"));
        let left = unusable(&defined);
        assert!(left.keys().eq(above));
        assert!(
            left.values()
                .all(|reason| matches!(reason, Unusable::Rerouted))
        );
    }
}
