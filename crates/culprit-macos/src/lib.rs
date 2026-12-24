//! Reads processes, system counters and clocks from macOS. This is the only crate that calls
//! macOS directly.

pub mod clock;
pub mod process;
pub mod system;
