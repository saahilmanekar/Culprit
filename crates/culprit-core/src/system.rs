use crate::clock::Timestamp;

/// How the whole Mac is doing at one moment.
///
/// Anything macOS wouldn't tell us is `None`, never zero or "normal". Each field always
/// comes from the same macOS call, so there's no source to keep track of.
#[derive(Debug, Clone, PartialEq)]
pub struct SystemSample {
    /// Read just before everything else.
    pub time: Timestamp,
    /// One entry per core, from `host_processor_info`. The order is macOS's own, and
    /// doesn't tell us which cores are the fast ones.
    pub cores: Option<Vec<CoreTicks>>,
    /// From `host_statistics64`.
    pub memory: Option<Memory>,
    /// Gauge, in bytes, from `vm.swapusage`.
    pub swap_used: Option<u64>,
    /// From `kern.memorystatus_vm_pressure_level`.
    pub pressure: Option<Pressure>,
    /// Gauge: how many threads were running or waiting for a core, averaged over the last
    /// minute. From `getloadavg`.
    pub load_average: Option<f64>,
}

/// Counters of how one core has spent its time, in ticks of 1/100 s.
///
/// They start over at zero after about 497 days of running.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CoreTicks {
    pub user: u32,
    pub system: u32,
    pub idle: u32,
    /// User time at lowered priority.
    pub nice: u32,
}

/// Memory statistics in pages, the way macOS counts them. Multiply by `page_size` for bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Memory {
    /// Bytes in one page.
    pub page_size: u64,
    pub gauges: MemoryGauges,
    pub counters: MemoryCounters,
}

/// Pages in each state right now. These go up and down, and some overlap: `internal`
/// pages, for example, are also counted as active or inactive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemoryGauges {
    /// Includes pages macOS filled early in case they're needed, which `vm_stat` lists
    /// separately as "speculative".
    pub free: u64,
    pub active: u64,
    pub inactive: u64,
    /// Can't be compressed or swapped out.
    pub wired: u64,
    /// Belong to processes rather than to files on disk.
    pub internal: u64,
    /// macOS can throw these away when it needs room.
    pub purgeable: u64,
    /// RAM the compressor takes up.
    pub compressor: u64,
    /// What the compressor's contents would take up uncompressed, including any swapped out.
    pub compressed_from: u64,
}

/// Pages moved since the Mac started. These only go up, so a rate needs two samples.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemoryCounters {
    pub swap_ins: u64,
    pub swap_outs: u64,
    pub compressions: u64,
    pub decompressions: u64,
}

/// How short of memory macOS says it is, from best to worst.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Pressure {
    Normal,
    Warning,
    Critical,
}
