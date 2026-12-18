//! The guards a file passes before it is opened.
use std::io;

use serde::{Deserialize, Serialize};
use skyhook_base::failure::OsError;

use skyhook_base::failure::Fault;

/// Why a regular file could not be opened, read or removed.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq, thiserror::Error)]
pub enum FsError {
    #[error("{0}")]
    Os(OsError),
    #[error("not a regular file")]
    NotRegular,
    #[error("file exceeds the {limit}-byte limit")]
    TooLarge { limit: u64 },
    #[error(transparent)]
    Live(#[from] crate::fs::LiveDatabase),
}

impl From<FsError> for Fault {
    fn from(error: FsError) -> Self {
        match error {
            FsError::Os(error) => Self::Os(error),
            FsError::NotRegular => Self::NotRegular,
            FsError::TooLarge { limit } => Self::TooLarge { limit },
            FsError::Live(_) => Self::Live,
        }
    }
}

impl From<io::Error> for FsError {
    fn from(error: io::Error) -> Self {
        Self::Os(error.into())
    }
}
