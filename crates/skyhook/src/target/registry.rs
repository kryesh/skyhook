use std::collections::{BTreeMap, BTreeSet};

use crate::target::TargetError;
use crate::target::{Route, Source, TargetDefinition};
use skyhook_base::decode::Layer;
use skyhook_config::target::Revisions;
use skyhook_config::target::{
    Endpoint, Origin, RouteError, TargetEdge, TargetName, check_settings,
};
use skyhook_display::session::SessionEvent;
use skyhook_display::tool::policy::ResourceId;

type Entries = BTreeMap<TargetName, TargetDefinition>;

/// The session's targets as its journal defines them: those it started with and those
/// it added since, each at its revision. A target [rerouted](rerouted) is no part of
/// the session, nor, once the session has read its configuration, is a configured one
/// the configuration now defines otherwise or not at all.
#[derive(Clone, Default)]
pub(crate) struct TargetRegistry {
    defined: Entries,
    /// What the configuration gives the session as it reads it, never journaled: a
    /// session reopened under another configuration takes what this gives it now.
    configured: Option<Entries>,
    /// Those that are part of the session: those [`taken`] makes of `defined` that are
    /// [usable], which alone sets it.
    entries: Entries,
    /// The name of the machine the session is rooted on, which it read with its
    /// configuration: as an origin it names the session's root.
    root: Option<TargetName>,
}

impl TargetRegistry {
    fn of(defined: Entries, configured: Option<Entries>, root: Option<TargetName>) -> Self {
        Self {
            entries: usable(taken(&defined, configured.as_ref(), root.as_ref())),
            defined,
            configured,
            root,
        }
    }

    pub(crate) fn configure(
        &mut self,
        configured: Vec<TargetDefinition>,
        root: Option<TargetName>,
    ) {
        let configured = (configured.into_iter())
            .map(|definition| (definition.name.clone(), definition))
            .collect();
        *self = Self::of(std::mem::take(&mut self.defined), Some(configured), root);
    }

    /// What the journal must add for the session to hold what its configuration gives
    /// it: each configured target it holds otherwise or not at all, at its next
    /// revision, unless the session defines that name itself.
    pub(crate) fn reconfigured(&self) -> Vec<TargetDefinition> {
        let configured = self.configured.iter().flat_map(BTreeMap::values);
        (configured.filter_map(|now| {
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
        Self::of(defined, None, None)
    }

    /// The targets `definitions` make, if each the session takes is valid.
    #[cfg(test)]
    pub(crate) fn from_definitions(
        definitions: impl IntoIterator<Item = TargetDefinition>,
    ) -> Result<Self, TargetError> {
        let registry = Self::opened(definitions);
        let taken = taken(&registry.defined, None, None);
        (taken.keys()).try_for_each(|name| validate_entry(&taken, name))?;
        Ok(registry)
    }

    pub(crate) fn apply(&mut self, event: &SessionEvent, defined: &[TargetDefinition]) {
        if event.pins().is_empty() {
            return;
        }
        let pinned = (event.pins().iter()).filter_map(|pin| pinned(defined, pin));
        let mut defined = std::mem::take(&mut self.defined);
        defined.extend(pinned.map(|target| (target.name.clone(), target.clone())));
        *self = Self::of(defined, self.configured.take(), self.root.take());
    }

    /// The named targets.
    pub(crate) fn list(&self) -> Vec<TargetDefinition> {
        self.entries.values().cloned().collect()
    }

    pub(crate) fn get(&self, name: &TargetName) -> Result<TargetDefinition, TargetError> {
        (self.entries.get(name).cloned()).ok_or_else(|| TargetError::Unknown(name.clone()))
    }

    pub(crate) fn route(&self, name: &TargetName) -> Result<Route, TargetError> {
        route(&self.entries, name)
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
        let mut defined = self.defined.clone();
        defined.insert(definition.name.clone(), definition.clone());
        // Left out, the definition is routed through a target left out, which its route
        // then finds unknown.
        let mut next = taken(&defined, self.configured.as_ref(), self.root.as_ref());
        if !next.contains_key(&definition.name) {
            let root = self.root.as_ref().filter(|root| !next.contains_key(*root));
            next.insert(definition.name.clone(), rooted(definition.clone(), root));
        }
        // One the session cannot use is no part of it here either: naming it names an
        // unknown target.
        next.retain(|name, _| *name == definition.name || self.entries.contains_key(name));
        (next.keys()).try_for_each(|name| validate_entry(&next, name))?;
        Ok(definition)
    }

    /// The revision of every target `resource` depends on, as those targets now
    /// stand: a named target and those it is routed through. None for a route
    /// that names another revision, or a target the session does not have.
    pub(crate) fn revisions(&self, resource: &ResourceId) -> Option<Revisions> {
        let route = |name: &TargetName| self.route(name).ok().map(|route| route.identity());
        match resource {
            ResourceId::Workspace { target, .. }
            | ResourceId::Path { target, .. }
            | ResourceId::Network { target, .. } => target.name().map_or(Some(Vec::new()), route),
            ResourceId::Route { destination, hops } => {
                route(destination).filter(|current: &Revisions| current == hops)
            }
            ResourceId::Session { .. } | ResourceId::Mcp { .. } => Some(Vec::new()),
        }
    }

    /// Whether `route`, a route's identity, is still the whole route to the target it
    /// ends at, each target on it at its revision: one that gained or lost a hop
    /// reaches another machine. The root's, empty, always stands.
    pub(crate) fn stands(&self, route: &[(TargetName, u64)]) -> bool {
        (route.last()).is_none_or(|(destination, _)| {
            (self.route(destination)).is_ok_and(|now| now.identity() == route)
        })
    }
}

pub(crate) fn pins(targets: &[TargetDefinition]) -> Revisions {
    (targets.iter())
        .map(|target| (target.name.clone(), target.revision))
        .collect()
}

pub(crate) fn pinned<'a>(
    defined: &'a [TargetDefinition],
    (name, revision): &(TargetName, u64),
) -> Option<&'a TargetDefinition> {
    (defined.iter()).find(|target| target.name == *name && target.revision == *revision)
}

/// The targets of `defined` that are part of a session whose configuration gives it
/// `configured`, where it was read: all but each configured target defined otherwise or
/// not at all there, those [rerouted], and those whose route passes through a target
/// left out; each [rooted] where none of them has the name of `root`, the machine the
/// session is rooted on.
fn taken(defined: &Entries, configured: Option<&Entries>, root: Option<&TargetName>) -> Entries {
    let current = |target: &TargetDefinition| match (target.source, configured) {
        (Source::Session, _) | (_, None) => true,
        (_, Some(configured)) => {
            (configured.get(&target.name)).is_some_and(|now| same(target, now))
        }
    };
    let held: Entries = (defined.iter())
        .filter(|(_, target)| current(target))
        .map(|(name, target)| (name.clone(), target.clone()))
        .collect();
    let rerouted = rerouted(&held);
    let mut taken: Entries = (held.iter())
        .filter(|(name, _)| !rerouted.contains(name))
        .map(|(name, target)| (name.clone(), target.clone()))
        .collect();
    loop {
        let passing: Vec<_> = (taken.values())
            .filter(|target| {
                (target.next()).any(|next| defined.contains_key(next) && !taken.contains_key(next))
            })
            .map(|target| target.name.clone())
            .collect();
        if passing.is_empty() {
            let root = root.filter(|root| !held.contains_key(*root));
            let rooted = |(name, target)| (name, rooted(target, root));
            return taken.into_iter().map(rooted).collect();
        }
        passing.iter().for_each(|name| drop(taken.remove(name)));
    }
}

/// Those of `entries` that are valid and have a route through the others: one that fails,
/// such as one routed through a jump since redefined as a target no route passes
/// through, is left out, and so is each routed through it.
fn usable(mut entries: Entries) -> Entries {
    loop {
        let unusable: Vec<_> = (entries.keys())
            .filter(|name| validate_entry(&entries, name).is_err())
            .cloned()
            .collect();
        if unusable.is_empty() {
            return entries;
        }
        unusable.iter().for_each(|name| drop(entries.remove(name)));
    }
}

/// `definition`, started from the session's root where its origin names `root`.
fn rooted(mut definition: TargetDefinition, root: Option<&TargetName>) -> TargetDefinition {
    if let (Endpoint::Remote(remote), Some(root)) = (&mut definition.endpoint, root)
        && remote.origin.target() == Some(root)
    {
        remote.origin = Origin::Root;
    }
    definition
}

/// Whether `held` defines what `now` does, at whatever revision.
fn same(held: &TargetDefinition, now: &TargetDefinition) -> bool {
    *held
        == TargetDefinition {
            revision: held.revision,
            ..now.clone()
        }
}

/// Each of the system's targets of `defined` that is no part of a session: each whose
/// route passes through a target defined anywhere else, a machine of the account's own
/// among them. What the system defines goes only where the system sends it, so who
/// defined what a route names decides, as the definitions name it and whether or not the
/// route holds. A target routed through one of these passes through a target left out.
pub(super) fn rerouted(defined: &Entries) -> BTreeSet<&TargetName> {
    let mut through = BTreeMap::<_, Vec<_>>::new();
    for target in defined.values() {
        for next in target.next() {
            through.entry(next).or_default().push(target);
        }
    }
    let system = |target: &&TargetDefinition| target.source == Source::Host(Layer::System);
    // Those not the system's and those routed through one, each reached once however
    // many routes lead to it: their number can double with each level of targets that
    // share an origin with their jump.
    let (mut outside, mut reached) = (BTreeSet::new(), Vec::new());
    reached.extend(defined.values().filter(|target| !system(target)));
    while let Some(target) = reached.pop() {
        if outside.insert(&target.name) {
            reached.extend(through.get(&target.name).into_iter().flatten());
        }
    }
    (defined.values().filter(system))
        .filter(|target| target.next().any(|next| outside.contains(next)))
        .map(|target| &target.name)
        .collect()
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
    let defined: Entries = (machines.into_iter().chain(configured))
        .map(|definition| (definition.name.clone(), definition))
        .collect();
    let rerouted = rerouted(&defined)
        .into_iter()
        .map(|name| (name.clone(), Unusable::Rerouted));
    let refused = refused(&defined).into_iter().map(|(name, error)| {
        let unusable = match error {
            TargetError::Route(route) => match link(&defined, &defined[&name], &route) {
                Some((edge, link)) => Unusable::Unroutable(route, edge, link),
                // Unreached: a route error kept for a target is at a link of its own.
                None => Unusable::Refused(TargetError::Route(route)),
            },
            error => Unusable::Refused(error),
        };
        (name, unusable)
    });
    let mut unusable: BTreeMap<_, _> = refused.chain(rerouted).collect();
    loop {
        let through: Vec<_> = (defined.values())
            .filter(|target| !unusable.contains_key(&target.name))
            .filter_map(|target| {
                let next = [
                    (TargetEdge::Origin, target.origin()),
                    (TargetEdge::Via, target.via()),
                ];
                let (edge, next) = (next.into_iter()).find_map(|(edge, next)| {
                    next.filter(|next| unusable.contains_key(*next))
                        .map(|next| (edge, next))
                })?;
                Some((target.name.clone(), Unusable::Through(edge, next.clone())))
            })
            .collect();
        if through.is_empty() {
            return unusable;
        }
        unusable.extend(through);
    }
}

/// The link of `target`, a target of `defined`, at which its route is refused for `error`:
/// what the error names, or, for a cycle, the origin or jump the cycle passes through.
fn link(
    defined: &Entries,
    target: &TargetDefinition,
    error: &RouteError,
) -> Option<(TargetEdge, TargetName)> {
    let next = [
        (TargetEdge::Origin, target.origin()),
        (TargetEdge::Via, target.via()),
    ];
    let mut next = next
        .into_iter()
        .filter_map(|(edge, link)| Some((edge, link?.clone())));
    match error {
        RouteError::UnknownReference {
            edge, reference, ..
        } => Some((*edge, reference.clone())),
        RouteError::NotJumpable { jump, .. } | RouteError::OriginMismatch { jump, .. } => {
            Some((TargetEdge::Via, jump.clone()))
        }
        // The second secret is the target's own, the first one of its jumps'.
        RouteError::SecretsInOneConnection { .. } => Some((TargetEdge::Via, target.via()?.clone())),
        RouteError::Cycle(_) => {
            next.find(|(_, link)| reaches(defined, link, &target.name, &mut BTreeSet::new()))
        }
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
    let next = defined
        .get(from)
        .into_iter()
        .flat_map(TargetDefinition::next);
    let next: Vec<_> = next.filter(|next| seen.insert(*next)).collect();
    next.into_iter()
        .any(|next| reaches(defined, next, to, seen))
}

/// Each target a session over `defined` takes that is refused, with why: what a route
/// refuses of another target it crosses is that target's refusal, not this one's. What
/// the session does not take is never judged.
pub(super) fn refused(defined: &Entries) -> Vec<(TargetName, TargetError)> {
    let entries = taken(defined, None, None);
    (entries.keys())
        .filter_map(|name| match validate_entry(&entries, name) {
            Err(TargetError::Route(route)) if route.target() != name => None,
            Err(error) => Some((name.clone(), error)),
            Ok(()) => None,
        })
        .collect()
}

/// The target `name` of `entries` is valid and has a route through the others. The
/// route is last: what precedes it holds whether or not every target the route names is
/// defined yet.
fn validate_entry(entries: &Entries, name: &TargetName) -> Result<(), TargetError> {
    let target = &entries[name];
    if let Some(remote) = target.remote() {
        let (via, origin) = (remote.via.as_ref(), remote.origin.target());
        check_settings(name, &remote.host, via, origin, &remote.connection)?;
    }
    route(entries, name).map(drop)
}

fn route(entries: &Entries, name: &TargetName) -> Result<Route, TargetError> {
    let (name, destination) =
        (entries.get_key_value(name)).ok_or_else(|| TargetError::Unknown(name.clone()))?;
    Ok(Route::walked(skyhook_config::target::route(
        entries,
        name,
        destination,
    )?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::target::{Start, tests::CONFIGURED};
    use skyhook_config::target::{
        InvalidTarget, Origin, Password, RouteError, SshAuth, TargetConfig, TargetEdge,
    };
    use skyhook_tools::error::AdmissionError;
    use skyhook_worker::{diagnostic::Subject, secret::Credential};
    use std::assert_matches;

    fn target(name: &str, via: Option<&str>) -> TargetDefinition {
        crate::target::tests::definition(name, ".", via)
    }

    /// Fold `targets` into `registry` as the record that pins them does.
    fn journaled(registry: &mut TargetRegistry, targets: &[TargetDefinition]) {
        let upserted = SessionEvent::TargetsUpserted {
            targets: pins(targets),
        };
        registry.apply(&upserted, targets);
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
        let configured = |registry: &mut TargetRegistry, targets: Vec<TargetDefinition>| {
            registry.configure(targets, None);
            let targets = registry.reconfigured();
            journaled(registry, &targets);
        };
        let mut registry = TargetRegistry::default();
        configured(&mut registry, vec![target("jump", None)]);
        let db = registry.upsert(target("db", Some("jump"))).unwrap();
        journaled(&mut registry, &[db]);
        let winrm = crate::target::tests::winrm("jump", None);
        configured(&mut registry, vec![winrm]);
        let listed = Vec::from_iter(registry.list().into_iter().map(|target| target.name));
        assert_eq!(listed, [name("jump")]);
        assert_matches!(registry.route(&name("db")), Err(TargetError::Unknown(_)));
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
        journaled(&mut registry, &[db]);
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
    /// listed or named, though a name the session adds again takes its next revision.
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
            journaled(&mut registry, &[added]);
            let listed = Vec::from_iter(registry.list().into_iter().map(|target| target.name));
            assert_eq!(listed, [name("bastion"), name("kept")], "{revision}");
            for left_out in ["prod", "web", "mine"] {
                let route = registry.route(&name(left_out));
                assert_matches!(route, Err(TargetError::Unknown(_)), "{revision}");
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

    /// The name of the machine the session is rooted on means its root as the origin of a
    /// target the session adds, as of one its configuration gives, while no target of the
    /// session's, added or configured, has the name.
    #[test]
    fn the_root_machines_name_as_an_origin_starts_from_the_root() {
        let mut behind = target("behind", None);
        crate::target::tests::remote_mut(&mut behind).origin = Origin::Target(name("home"));
        let origin = |registry: &TargetRegistry| {
            let behind = registry.get(&name("behind")).unwrap();
            behind.origin().cloned()
        };
        let upserted = |registry: &mut TargetRegistry, target| {
            let targets = [registry.upsert(target).unwrap()];
            journaled(registry, &targets);
        };
        let mut registry = TargetRegistry::default();
        registry.configure(Vec::new(), Some(name("home")));
        upserted(&mut registry, behind.clone());
        assert_eq!(origin(&registry), None);
        upserted(&mut registry, target("home", None));
        assert_eq!(origin(&registry), Some(name("home")));

        let configured = |registry: &mut TargetRegistry, targets: &[&TargetDefinition]| {
            let targets = targets.iter().map(|&target| target.clone()).collect();
            registry.configure(targets, Some(name("home")));
            let targets = registry.reconfigured();
            journaled(registry, &targets);
        };
        let mut registry = TargetRegistry::default();
        configured(&mut registry, &[&behind]);
        assert_eq!(origin(&registry), None);
        configured(&mut registry, &[&behind, &target("home", None)]);
        assert_eq!(origin(&registry), Some(name("home")));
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
        assert_eq!(windows.os, skyhook_worker::target::Os::Windows);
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
        assert!(rerouted(&defined).into_iter().eq(above));
    }
}
