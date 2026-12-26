//! Pure logic with no macOS calls, so everything here can be tested against recorded data.

pub mod agents;
pub mod child_cpu;
pub mod clock;
pub mod contention;
pub mod cpu;
pub mod gaps;
pub mod groups;
mod heap_size;
pub mod history;
pub mod lineage;
pub mod memory;
pub mod process;
mod records;
pub mod replay;
pub mod ring;
pub mod safe_name;
pub mod sessions;
pub mod store;
pub mod summaries;
pub mod system;
pub mod usage;
