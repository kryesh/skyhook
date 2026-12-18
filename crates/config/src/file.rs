use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use serde::{Deserialize, Serialize};
use skyhook_base::{
    decode::{Context, Decode, Diagnostics, Entry, Layer, Map, Node, Segment, Value},
    failure::IoKind,
    label::escape_controls,
};
use skyhook_worker::op::FsError;

use crate::{
    mcp::FileMcp,
    paths::{CONFIG_FILE, WORKSPACE_DIRECTORY},
    target::FileTargets,
};

/// What a root keeps of its own configuration file, and answers each session rooted on
/// it: the targets and the MCP servers the file defines. A root that reads no file that
/// exists keeps nothing.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct RootFile {
    pub targets: FileTargets,
    pub mcp: FileMcp,
}

impl From<FileTargets> for RootFile {
    fn from(targets: FileTargets) -> Self {
        Self {
            targets,
            ..Self::default()
        }
    }
}

/// Where the directory `workspace` keeps its configuration file.
pub fn workspace_file(workspace: &Path) -> PathBuf {
    workspace.join(WORKSPACE_DIRECTORY).join(CONFIG_FILE)
}

/// What says that a workspace's configuration file was not used, over `lines`, why: each
/// indented on a line of its own, its controls escaped, so none can make another.
pub fn unloaded<T: std::fmt::Display>(lines: impl IntoIterator<Item = T>) -> String {
    let lines: Vec<_> = lines.into_iter().map(escape_controls).collect();
    let lines = lines.join("\n  ");
    format!("{}\n  {lines}", workspace_unloaded(CONFIG_FILE))
}

/// What says that the workspace's file `name` could not be loaded, over its diagnostics.
pub fn workspace_unloaded(name: &str) -> String {
    format!("could not load the workspace {name}")
}

/// Lay `over`, a configuration file's settings, over `entries`, each of its values marked
/// as `layer`'s: an entry of a map `named` lists replaces the entry of that name whole and
/// in its place, and any other value replaces the value before it. Every configuration
/// file is laid over another by this rule.
pub fn lay(entries: &mut Map, over: Map, layer: Layer, named: &[&str]) {
    for (key, mut entry) in over {
        entry.at.layer = layer;
        entry.value.place(&mut |at| at.layer = layer);
        let named = named.contains(&key.as_str());
        let held = entries.get_mut(&key).map(|held| &mut held.value);
        match (held, entry.value.value) {
            (Some(Value::Map(held)), Value::Map(over)) if named => {
                (over.into_iter()).for_each(|(name, named)| held.insert(name, named));
            }
            (_, value) => {
                let at = entry.value.at;
                let value = Node { value, at };
                entries.insert(key, Entry { value, ..entry });
            }
        }
    }
}

/// What `document`, a configuration file's, writes under `key`, decoded where it writes
/// it: `T`'s default where it writes nothing there. The rest of the document is neither
/// decoded nor refused.
pub fn section<T: Decode + Default>(document: &Node, key: &str, cx: &mut Context) -> Option<T> {
    let map = match &document.value {
        Value::Null => return Some(T::default()),
        Value::Map(map) => map,
        _ => {
            cx.expected(document, "a mapping");
            return None;
        }
    };
    let Some(entry) = map.get(key) else {
        return Some(T::default());
    };
    cx.within(Segment::Key(key.into()), |cx| T::decode(entry, cx))
}

/// Why a configuration file says nothing: it cannot be read, or what it holds is no
/// configuration. Each line names the file, and a refused value where it is written.
#[derive(Debug, thiserror::Error)]
pub enum FileError {
    #[error(transparent)]
    Unread(#[from] Unread),
    #[error("{0}")]
    Invalid(#[from] Diagnostics),
}

impl FileError {
    /// What says that a workspace's file was not used for this.
    pub fn workspace(&self) -> String {
        match self {
            Self::Unread(unread) => unloaded([unread]),
            Self::Invalid(refused) => unloaded(&refused.0),
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[error("{}: {problem}", path.display())]
pub struct Unread {
    pub path: PathBuf,
    pub problem: Problem,
}

#[derive(Debug, thiserror::Error)]
pub enum Problem {
    #[error("file not found")]
    Missing,
    #[error("could not read configuration: {0}")]
    Read(FsError),
    #[error("invalid YAML: {0}")]
    Yaml(Box<serde_saphyr::Error>),
    #[error("configuration must be a mapping of settings, not {0}")]
    NotMapping(&'static str),
}

/// Read the selected file, or the first user file present, trying the next path only
/// when a default is missing. Keep absolute source positions for file-relative settings.
pub fn discover(
    explicit: Option<&Path>,
    candidates: impl IntoIterator<Item = PathBuf>,
) -> Result<Option<(PathBuf, Node)>, Unread> {
    if let Some(path) = explicit {
        let document = read(path)?.ok_or_else(|| Unread {
            path: path.to_owned(),
            problem: Problem::Missing,
        })?;
        return Ok(Some((path.to_owned(), document)));
    }
    for path in candidates {
        if let Some(document) = read(&path)? {
            return Ok(Some((path, document)));
        }
    }
    Ok(None)
}

/// The largest configuration file read.
pub const FILE_BYTES: u64 = 4 * 1024 * 1024;

/// The document the configuration file at `path` holds, each value placed where the
/// file writes it: a mapping of settings, or nothing where the file is empty; none
/// where there is no file. Only a regular file of at most [`FILE_BYTES`] is read, so
/// whoever can write where a file is looked for can neither stall its reader nor exhaust
/// its memory.
pub fn read(path: &Path) -> Result<Option<Node>, Unread> {
    let absolute = std::path::absolute(path).map_err(|error| Unread {
        path: path.to_owned(),
        problem: Problem::Read(error.into()),
    })?;
    match skyhook_worker::fs::read_regular_blocking(&absolute, FILE_BYTES) {
        Ok(bytes) => parse(&absolute, bytes).map(Some),
        Err(FsError::Os(error)) if error.kind == IoKind::NotFound => Ok(None),
        Err(error) => Err(Unread {
            path: path.to_owned(),
            problem: Problem::Read(error),
        }),
    }
}

/// The document `bytes`, all the configuration file at `path` holds, is: a mapping of
/// settings, or nothing where the file is empty, each value placed where it is written.
pub fn parse(path: &Path, bytes: Vec<u8>) -> Result<Node, Unread> {
    let unread = |problem| Unread {
        path: path.to_owned(),
        problem,
    };
    let text = String::from_utf8(bytes).map_err(|error| {
        let error = std::io::Error::new(std::io::ErrorKind::InvalidData, error.utf8_error());
        unread(Problem::Read(error.into()))
    })?;
    let node = crate::yaml::read(&text, Some(Arc::from(path)))
        .map_err(|error| unread(Problem::Yaml(Box::new(error))))?;
    match node.value {
        Value::Map(_) | Value::Null => Ok(node),
        _ => Err(unread(Problem::NotMapping(node.kind()))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A configuration file of 4 MiB is read; one a byte larger is not.
    #[test]
    fn a_file_larger_than_4_mib_is_not_read() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(CONFIG_FILE);
        // A comment of `bytes` in all, its `#` and line break among them.
        let comment = |bytes: usize| format!("#{}\n", "x".repeat(bytes - 2));
        std::fs::write(&path, comment(4 << 20)).unwrap();
        assert!(read(&path).unwrap().is_some());
        std::fs::write(&path, comment((4 << 20) + 1)).unwrap();
        let error = read(&path).unwrap_err();
        assert!(
            matches!(error.problem, Problem::Read(FsError::TooLarge { .. })),
            "{error}"
        );
    }
}
