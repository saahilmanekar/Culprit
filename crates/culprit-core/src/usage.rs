use crate::child_cpu::{ChildCpu, FoundCpu};
use crate::clock::{Gap, Timestamp, gap};
use crate::contention::Contention;
use crate::cpu::process_rates;
use crate::process::{ProcessId, Scan};
use crate::ring::Missed;
use std::collections::HashMap;

/// Scans are 2 s apart and can be up to 1 s late.
const LONGEST_NORMAL_NS: u64 = 3_000_000_000;

/// The time between one scan and the next one we have.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Interval {
    pub gap: Gap,
    /// Scans that should have been in between.
    pub missed: Missed,
}

impl Interval {
    pub(crate) fn between(before: &Timestamp, missed: Missed, after: &Timestamp) -> Self {
        Self {
            gap: gap(before, after),
            missed,
        }
    }

    /// Whether this was a normal gap between scans. If not, anything measured over it can hide
    /// what happened in between, so don't treat it as strong evidence.
    pub fn is_continuous(&self) -> bool {
        let normal = matches!(self.gap, Gap::Awake { awake_ns } if awake_ns <= LONGEST_NORMAL_NS);
        normal && self.missed.is_none()
    }
}

/// The CPU used between two scans.
///
/// The two kinds stay apart, because found CPU may have been used before this interval.
#[derive(Debug, Clone, PartialEq)]
pub struct Usage {
    pub interval: Interval,
    /// How many cores each process kept busy, averaged over the whole interval. After a long
    /// one, a short burst and steady use look the same.
    pub average_cores: HashMap<ProcessId, Option<f64>>,
    /// CPU of exited children that we hadn't counted.
    pub found_cpu: HashMap<ProcessId, Option<FoundCpu>>,
    /// `None` if it couldn't be measured. A replay takes it from live, because the ring doesn't
    /// have what it's made from.
    pub contention: Option<Contention>,
}

/// Works out what was used between two scans. Live results and replays both come from here.
pub(crate) fn measure(
    before: &Scan,
    missed: Missed,
    after: &Scan,
    contention: Option<Contention>,
    children: &mut ChildCpu,
) -> Usage {
    Usage {
        interval: Interval::between(&before.time, missed, &after.time),
        average_cores: process_rates(before, after),
        found_cpu: children.update(after),
        contention,
    }
}
