//! A target as a configuration file defines it, what it is made of, and what it says of
//! itself: its name, where its connection is routed from, and its settings. Only the
//! names, and a machine's id, build for a browser.

#[cfg(not(target_family = "wasm"))]
mod definition;
mod name;

#[cfg(not(target_family = "wasm"))]
pub use definition::*;
pub use name::{
    InvalidMachineName, MAX_TARGET_NAME_BYTES, MachineId, MachineName, Revisions, TargetName,
    TargetNameError, TargetRef,
};
