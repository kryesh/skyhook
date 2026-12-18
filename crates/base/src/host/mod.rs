//! Machines as every end describes them: what a machine runs, and how loaded it is.

mod load;
mod platform;

pub use load::{Cpu, HostTotals, Load, Memory, OverWhole, Permille, Storage};
pub use platform::{Arch, Os, Platform};
