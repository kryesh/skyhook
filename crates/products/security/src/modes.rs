//! Embedded research modes. Named security.yaml modes replace these whole.

use indexmap::IndexMap;
use skyhook::config::mode::Instructions;
use skyhook_display::config::mode::Mode;
use skyhook_display::config::mode::ModeName;
use skyhook_display::tool::policy::{Capability, CapabilitySet, Requires};

use crate::capabilities::SecurityCapability;

/// The only root mode: every session's root orchestrates.
pub(crate) fn root() -> ModeName {
    name("orchestrate")
}

/// The sweep mode that can run and observe the target too.
pub(crate) fn probe() -> ModeName {
    name("probe")
}

pub(crate) fn name(value: &str) -> ModeName {
    value.parse().expect("embedded mode name is nonblank")
}

/// What every research mode holds. Execution, network access and live work are granted only
/// to the modes whose work needs them, and to the parents that launch those modes. Delegation is
/// bounded by each launch's depth, not by mode. A mode without a hint is never offered to
/// a child: only the root orchestrates.
const BASE: [Capability; 4] = [
    Capability::Read,
    Capability::Mcp,
    Capability::Agents,
    Capability::Targets,
];

/// The mode `name`, instructed by its template, with what it cannot work without.
fn mode(
    name: &str,
    extra: &[Capability],
    security: &[SecurityCapability],
    hint: Option<&str>,
    requires: Requires,
) -> (ModeName, (Mode<Instructions>, Requires)) {
    let mode = Mode {
        capabilities: BASE
            .iter()
            .chain(extra)
            .cloned()
            .chain(security.iter().map(|capability| capability.capability()))
            .collect::<CapabilitySet>()
            .try_into()
            .expect("no embedded mode lists interaction"),
        instructions: Some(Instructions::Template(
            format!("security/{name}.md")
                .parse()
                .expect("embedded mode name is nonblank"),
        )),
        hint: hint.map(|hint| hint.parse().expect("embedded mode hint is nonblank")),
        description: None,
    };
    (self::name(name), (mode, requires))
}

/// What a research mode cannot work without: reading and recording research, `extra` and
/// `security`.
fn needs(extra: &[Capability], security: &[SecurityCapability]) -> Requires {
    let security = [SecurityCapability::Research].iter().chain(security);
    let named = (security.map(|capability| capability.capability())).chain(extra.iter().cloned());
    Requires::all([Capability::Read].into_iter().chain(named))
}

/// The embedded modes, each replaced whole by a `configured` mode of its name.
pub(crate) fn configured(
    configured: &IndexMap<ModeName, Mode<Instructions>>,
) -> IndexMap<ModeName, Mode<Instructions>> {
    let mut modes = modes();
    modes.extend(configured.clone());
    modes
}

/// What each mode of the product cannot work without, embedded or configured in its place:
/// the root's is what no session may block, and a child that a session's modes leave short
/// of its own is not offered.
pub(crate) fn marks() -> IndexMap<ModeName, Requires> {
    let modes = embedded().into_iter();
    modes
        .map(|(name, (_, requires))| (name, requires))
        .collect()
}

/// Leave out of `modes` each that its capabilities, as the session's blocks left them, leave
/// short of what it cannot work without: what is left is what the session offers. Each left
/// out is told of.
pub(crate) fn drop_unworkable(modes: &mut IndexMap<ModeName, Mode<Instructions>>) -> Vec<String> {
    let marks = marks();
    let mut warnings = Vec::new();
    modes.retain(|name, mode| {
        let held = mode.capabilities.set();
        let Some(requires) = marks.get(name) else {
            return true;
        };
        let unmet = requires.unmet(|capability| held.contains(capability));
        if !unmet.is_empty() {
            warnings.push(format!("`{name}` is not offered: it requires {unmet}"));
        }
        unmet.is_empty()
    });
    warnings
}

/// The embedded modes.
pub(crate) fn modes() -> IndexMap<ModeName, Mode<Instructions>> {
    let modes = embedded().into_iter();
    modes.map(|(name, (mode, _))| (name, mode)).collect()
}

/// Each embedded mode, with what it cannot work without.
fn embedded() -> IndexMap<ModeName, (Mode<Instructions>, Requires)> {
    use Capability::{Agents, Exec, Network, Write};
    use SecurityCapability::{Coordinate, Live, Research, Scheduled, Test, Verdict};
    let live = Live.capability();
    let reads = || needs(&[], &[]);
    let scheduled = || needs(&[], &[Scheduled]);

    [
        mode("orchestrate", &[Write, Exec, Network], &SecurityCapability::ALL, None,
            needs(&[Agents, Write], &[Scheduled, Coordinate, Verdict, Test]),
        ),
        mode("target", &[Exec, Network], &[Research],
            Some("Select the research target, record its deployment premises, and map the target into components"),
            reads(),
        ),
        mode("inventory", &[Exec, Network], &[Research, Scheduled, Live],
            Some("Record one component's entries as paths through every stage that handles them, with the states they read and write, reconciled with what is recorded"),
            scheduled(),
        ),
        mode("entries", &[Exec, Network], &[Research, Live],
            Some("Record the entries and states of the group of one component's files or interfaces its parent chose, with their accesses"),
            reads(),
        ),
        mode("sweep", &[], &[Research, Scheduled],
            Some("Sweep paths once, splitting a long path into stretches: their flaws, premises, the states flaws leave wrong, and candidates"),
            scheduled(),
        ),
        mode("check", &[], &[Research, Scheduled],
            Some("Check states across calls: every writer against every reader, in every order the caller may drive them, recording the flaws that leave a state wrong"),
            scheduled(),
        ),
        mode("sweep-part", &[], &[Research],
            Some("Sweep one stretch of a long path: its flaws, the premises they rely on, and its candidates"),
            reads(),
        ),
        mode("probe", &[Write, Exec, Network], &[Research, Scheduled, Live],
            Some("Sweep paths once as `sweep` does, running and observing the target where there is no code to read"),
            scheduled().any([Exec, live.clone()]).any([Exec, Network]),
        ),
        mode("settle", &[Exec, Network], &[Research, Scheduled, Live],
            Some("Settle premises, or review the loose ends of undecided ones"),
            scheduled(),
        ),
        mode("chain", &[Exec, Network], &[Research, Scheduled, Live],
            Some("Chain flaws into candidates"),
            scheduled(),
        ),
        mode("validate", &[Exec, Network], &[Research, Scheduled, Verdict, Live],
            Some("Independently score and review one candidate: examine what it rests on, then record a verdict"),
            needs(&[], &[Scheduled, Verdict]),
        ),
        mode("trace", &[Exec, Network], &[Research],
            Some("Trace one candidate through its code from the attacker's entry to its effect, recording where the input stops"),
            reads(),
        ),
        mode("environment", &[Write, Exec, Network], &[Research, Live],
            Some("Prepare and record a reproducible environment for live work"),
            needs(&[], &[Live]).any([Exec, Network]),
        ),
        mode("poc", &[Write, Exec, Network], &[Research, Scheduled, Test, Live],
            Some("Test a candidate in an authorized environment: demonstrate a validated one, or observe the code premises an unproven one waits on"),
            needs(&[], &[Scheduled, Test, Live]).any([Exec, Network]),
        ),
        mode("report", &[Write, Exec, Network], &[Research, Scheduled, Verdict],
            Some("Write up one root flaw for the software's owner: what it lets an attacker do, what is affected, its cause, how to reproduce it, its fix and what was not shown"),
            needs(&[Write], &[Scheduled, Verdict]),
        ),
    ]
    .into_iter()
    .collect()
}

#[cfg(test)]
pub(crate) mod tests {
    use skyhook_display::config::mode::Edition;

    use super::*;

    /// The embedded modes as an agent entering each renders it: the root its own, a child
    /// each other.
    pub(crate) fn editions() -> IndexMap<ModeName, Edition> {
        let prompts = crate::prompts::prompts();
        let workspace = skyhook_base::path::TargetPath::from("/workspace");
        let modes = modes();
        let edition = |(name, mode): (&ModeName, &Mode<Instructions>)| {
            let agent = skyhook::prompts::Agent {
                depth: usize::from(*name != root()),
                available_depth: 1,
                capabilities: mode.capabilities.set(),
                mode: Some(name),
                modes: &modes,
                workspace: &workspace,
                target: &skyhook_config::target::TargetRef::Root,
                definition: None,
                facts: None,
                rooting: skyhook_display::product::Rooting::Workspace,
            };
            let edition = prompts.edition(mode, &agent).unwrap();
            (name.clone(), edition)
        };
        modes.iter().map(edition).collect()
    }
}
