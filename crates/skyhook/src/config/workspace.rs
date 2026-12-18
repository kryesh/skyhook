//! A server-hosted workspace contributes its targets, MCP servers, modes and default
//! mode together. A file error refuses the configuration, not just the workspace layer.

use skyhook_base::decode::{Diagnostics, Layer, Map, Node, Value};
use skyhook_config::{
    file::{FileError, RootFile, Unread},
    target::FileTargets,
};
use skyhook_display::tool::policy::HostCapabilityDeclaration;

use crate::config::layer::Written;
use crate::mcp::McpServerConfig;

/// A workspace's configuration file as its host got it, through the root a session there
/// has: by default, none.
pub enum Got {
    /// Read there: the document it holds, none where there is no file, or why it could not
    /// be read.
    Read(Result<Option<Node>, Unread>),
    /// Its machine could not be reached for it, as said.
    Unreached(String),
}

impl Default for Got {
    fn default() -> Self {
        Self::Read(Ok(None))
    }
}

/// What a workspace's file gives a launch's sessions besides the modes laid in its
/// configuration, or why it gives nothing.
#[derive(Clone, Debug)]
pub enum Workspace {
    /// Its targets and MCP servers, which each session lays over its root's own: none where
    /// there is no file.
    Gives(RootFile),
    /// Its machine could not be reached for it, as said: a reopened session keeps the mode
    /// its root runs in, as it recorded it.
    Unreached(String),
}

impl Default for Workspace {
    fn default() -> Self {
        Self::Gives(RootFile::default())
    }
}

impl Workspace {
    /// What its sessions open warning of, where they warn of it.
    pub fn said(&self) -> Option<&str> {
        match self {
            Self::Gives(_) => None,
            Self::Unreached(said) => Some(said),
        }
    }

    /// What it gives its sessions' roots: nothing where it gives nothing.
    pub fn given(&self) -> RootFile {
        match self {
            Self::Gives(given) => given.clone(),
            Self::Unreached(_) => RootFile::default(),
        }
    }
}

/// What a root keeps of the configuration document `document`: its
/// targets and MCP servers, or every refusal of either, where the file writes it.
/// Only a host loading a workspace knows the hosted products' declarations;
/// a tethered terminal reads its own file before connecting to the host.
pub fn root_file(
    document: &Node,
    declared: Option<&[HostCapabilityDeclaration]>,
) -> Result<RootFile, Diagnostics> {
    match (
        FileTargets::of(document),
        McpServerConfig::file(document, declared),
    ) {
        (Ok(targets), Ok(mcp)) => Ok(RootFile { targets, mcp }),
        (targets, mcp) => {
            let refused = targets.err().into_iter().chain(mcp.err());
            Err(Diagnostics(refused.flat_map(|refused| refused.0).collect()))
        }
    }
}

/// The keys of a workspace's file that set its sessions' modes.
const MODED: [&str; 2] = ["modes", "default_mode"];

/// Lay the workspace's modes over the host configuration once and report every fault
/// alongside any in the file's targets and servers. An unreachable root, unlike a file
/// error, lets a session reopen with its recorded mode.
pub fn laid<T>(
    got: Got,
    declared: &[HostCapabilityDeclaration],
    lay: impl FnOnce(Option<Written>) -> Result<T, Diagnostics>,
) -> Result<(T, Workspace), FileError> {
    let document = match got {
        Got::Unreached(said) => return Ok((lay(None)?, Workspace::Unreached(said))),
        Got::Read(read) => read?,
    };
    let Some(document) = document else {
        return Ok((lay(None)?, Workspace::default()));
    };
    let Value::Map(entries) = &document.value else {
        return Ok((lay(None)?, Workspace::default()));
    };
    let mut moded = Map::default();
    for key in MODED {
        if let Some(entry) = entries.entry(key) {
            moded.insert(key.to_owned(), entry.clone());
        }
    }
    let written = (!moded.is_empty()).then(|| Written {
        entries: moded,
        at: document.at.clone(),
        layer: Layer::User,
    });
    match (root_file(&document, Some(declared)), lay(written)) {
        (Ok(file), Ok(configured)) => Ok((configured, Workspace::Gives(file))),
        (file, modes) => {
            let refused = file.err().into_iter().chain(modes.err());
            Err(Diagnostics(refused.flat_map(|refused| refused.0).collect()).into())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, layer::Merged};
    use crate::target::Routes;
    use skyhook_base::decode::{Reach, named_keys};
    use std::path::Path;

    /// The configuration of no layer but what the workspace's file lays, refused as a host
    /// refuses its layers: for an undeclared capability or a default mode naming none.
    fn lay(got: Got) -> Result<(Config, Workspace), FileError> {
        let declared = [HostCapabilityDeclaration {
            name: "host.review".parse().unwrap(),
            title: "Review".into(),
        }];
        laid(got, &declared, |modes| {
            let mut merged = Merged::default();
            if let Some(modes) = modes {
                merged.overlay(modes, &named_keys::<Config>());
            }
            merged.decode(Reach::Document, |config: &Config| {
                let mut refused = config.refusals(Some(&declared), Routes::Complete);
                refused.extend(config.undeclared_default());
                refused
            })
        })
    }

    fn given(written: &str) -> Result<(Config, Workspace), FileError> {
        let file = Path::new("/work/.skyhook/config.yaml");
        let read = skyhook_config::file::parse(file, written.as_bytes().to_vec()).map(Some);
        lay(Got::Read(read))
    }

    fn names(given: &Workspace) -> (Vec<String>, Vec<String>) {
        let Workspace::Gives(given) = given else {
            panic!("the file is used: {given:?}");
        };
        let targets = given.targets.names().map(ToString::to_string).collect();
        let mcp = given.mcp.iter().map(|(name, _)| name.to_owned()).collect();
        (targets, mcp)
    }

    const TARGETS: &str = "targets:\n  web:\n    host: web.internal\n    transport: {ssh: {}}\n";
    const MCP: &str = "mcp:\n  docs:\n    transport: stdio\n    start_command: [docs]\n";
    const MODES: &str = "default_mode: look\nmodes:\n  look: {capabilities: [read]}\n";

    /// A workspace's file gives its targets and MCP servers, and lays its
    /// modes and default mode; nothing else of it is read, whatever it writes there.
    #[test]
    fn a_workspaces_file_gives_its_targets_servers_and_modes_and_nothing_else() {
        let unread = "default_model: nowhere/none\ndelegations: {wide: {model: nowhere/none, \
                      children: {}}}\nproviders: {local: {dialect: nonsense}}\nserver: x\n";
        let written = format!("{TARGETS}{MCP}    capabilities: [host.review]\n{MODES}{unread}");
        let (config, workspace) = given(&written).unwrap();
        assert_eq!(config.default_mode.as_str(), "look");
        assert_eq!(names(&workspace), (vec!["web".into()], vec!["docs".into()]));
    }

    /// A fault in any key read refuses the configuration, with all faults reported.
    #[test]
    fn a_workspace_reports_every_invalid_setting_together() {
        let target = "targets:\n  web:\n    host: 'a b'\n    transport: {ssh: {}}\n";
        let mode = "modes:\n  look: {capabilities: [wirte]}\n";
        let broken = "  broken: {transport: nonsense}\n";
        let unknown = format!("{MCP}    capabilities: [read, unknown.feature]\n");
        let at =
            "config.yaml:5:26: `mcp.docs.capabilities[1]`: unknown capability `unknown.feature`";
        for (written, faults) in [
            (format!("{unknown}{MODES}"), &[at][..]),
            (format!("{target}{MODES}"), &["`targets.web.host`"]),
            (
                format!("{TARGETS}{mode}"),
                &["`modes.look.capabilities[0]`"],
            ),
            (
                format!("{TARGETS}default_mode: gone\n"),
                &["`default_mode`"],
            ),
            (
                format!("{target}{mode}{unknown}{broken}"),
                &[
                    "`targets.web.host`",
                    "`modes.look.capabilities[0]`",
                    "`mcp.docs.capabilities[1]`",
                    "`mcp.broken.transport`",
                ],
            ),
            // A control in what it writes makes no line of its own.
            (target.replace("web:", "\"w\\neb\":"), &["`targets.w\\neb`"]),
        ] {
            let said = given(&written).err().unwrap().workspace();
            assert!(said.starts_with("could not load the workspace config.yaml\n  /work/"));
            assert_eq!(said.lines().count(), faults.len() + 1, "{said}");
            assert!(faults.iter().all(|fault| said.contains(fault)), "{said}");
        }
    }

    /// No file, or an empty one, gives nothing and says nothing; one that cannot be read,
    /// holds no YAML, or no mapping of settings, refuses the configuration; a
    /// root out of reach gives nothing and says why.
    #[test]
    fn each_kind_of_file_is_answered() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config.yaml");
        let read = |place: &dyn Fn(&Path)| {
            let _ = std::fs::remove_file(&path);
            let _ = std::fs::remove_dir(&path);
            place(&path);
            let got = Got::Read(skyhook_config::file::read(&path));
            lay(got).map(|(_, workspace)| workspace)
        };
        let write = |text: &'static str| move |path: &Path| std::fs::write(path, text).unwrap();
        for nothing in [read(&|_| {}), read(&write(""))] {
            assert_eq!(names(&nothing.unwrap()), (vec![], vec![]));
        }
        type Place<'a> = &'a dyn Fn(&Path);
        let unreadable: [(Place, &str); 4] = [
            (
                &write("- web\n"),
                "must be a mapping of settings, not a list",
            ),
            (&write("modes: [\n"), "invalid YAML"),
            (
                &|path| std::fs::create_dir(path).unwrap(),
                "could not read configuration",
            ),
            (
                &|path| std::os::unix::fs::symlink("/dev/null", path).unwrap(),
                "could not read configuration: not a regular file",
            ),
        ];
        for (place, said) in unreadable {
            let skipped = read(place).unwrap_err().workspace();
            assert!(skipped.contains(said), "{skipped}");
            assert_eq!(skipped.lines().count(), 2, "{skipped}");
        }
        let said = "could not load the workspace config.yaml\n  offline".to_owned();
        let got = Got::Unreached(said.clone());
        let (_, workspace) = lay(got).unwrap();
        assert_eq!(workspace.said(), Some(said.as_str()));
        assert_eq!(
            names(&Workspace::Gives(workspace.given())),
            (vec![], vec![])
        );
    }
}
