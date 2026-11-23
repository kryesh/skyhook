use std::{
    io,
    path::{Path, PathBuf},
    sync::Arc,
};

use skyhook_base::decode::{Diagnostics, Node, Value};

/// Why a configuration file says nothing: it cannot be read, or what it holds is no
/// configuration. Each line names the file, and a refused value where it is written.
#[derive(Debug, thiserror::Error)]
pub enum FileError {
    #[error(transparent)]
    Unread(#[from] Unread),
    #[error("{0}")]
    Invalid(#[from] Diagnostics),
}

#[derive(Debug, thiserror::Error)]
#[error("{}: {problem}", path.display())]
pub struct Unread {
    pub path: PathBuf,
    pub problem: Problem,
}

#[derive(Debug, thiserror::Error)]
pub enum Problem {
    #[error("could not read configuration: {0}")]
    Read(io::Error),
    #[error("invalid YAML: {0}")]
    Yaml(Box<serde_saphyr::Error>),
    #[error("configuration must be a mapping of settings, not {0}")]
    NotMapping(&'static str),
}

/// The document the configuration file at `path` holds, each value placed where the
/// file writes it: a mapping of settings, or nothing where the file is empty; none
/// where there is no file.
pub fn read(path: &Path) -> Result<Option<Node>, Unread> {
    let unread = |problem| Unread {
        path: path.to_owned(),
        problem,
    };
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(unread(Problem::Read(error))),
    };
    let node = crate::yaml::read(&text, Some(Arc::from(path)))
        .map_err(|error| unread(Problem::Yaml(Box::new(error))))?;
    match node.value {
        Value::Map(_) | Value::Null => Ok(Some(node)),
        _ => Err(unread(Problem::NotMapping(node.kind()))),
    }
}
