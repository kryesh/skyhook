//! A process's pipes and how it ended, as a front end that runs none reads them too.
use serde::{Deserialize, Serialize};

use crate::enums::Kinds;

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub enum Pipe {
    Stdout,
    Stderr,
}

/// How a terminated process ended: with an exit code (Windows' 32-bit codes as
/// `i32`), or by a signal, which only unix has; spelled as a tool's result shows it.
#[derive(
    Clone, Copy, Debug, Deserialize, Serialize, schemars::JsonSchema, PartialEq, Eq, Kinds,
)]
#[kinds(name = ExitKind, serde(rename_all = "snake_case"))]
pub enum ExitStatus {
    #[serde(rename = "code")]
    Exited(i32),
    #[serde(rename = "signal")]
    Terminated(i32),
}

impl std::fmt::Display for ExitStatus {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Exited(code) => write!(formatter, "exit status: {code}"),
            Self::Terminated(signal) => write!(formatter, "signal: {signal}"),
        }
    }
}

impl From<std::process::ExitStatus> for ExitStatus {
    fn from(status: std::process::ExitStatus) -> Self {
        #[cfg(unix)]
        if let Some(signal) = std::os::unix::process::ExitStatusExt::signal(&status) {
            return Self::Terminated(signal);
        }
        Self::Exited(status.code().unwrap_or_default())
    }
}
