//! Reads processes, system counters and clocks from macOS. This is the only crate that calls
//! macOS directly.

pub mod allocation;
pub mod apps;
pub mod clock;
mod ledger;
pub mod process;
pub mod signals;
pub mod system;
