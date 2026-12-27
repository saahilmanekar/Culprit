use crate::clock::Timestamp;
use std::num::NonZeroU32;
use std::time::Duration;

/// A tenth of the 2 s between scans.
const SLOW_SCAN: Duration = Duration::from_millis(200);

/// A process, identified by its PID and start time.
///
/// macOS reuses PIDs, so a PID alone can refer to different processes over time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ProcessId {
    /// Same type as macOS's `pid_t`.
    pub pid: i32,
    /// Microseconds since the Unix epoch.
    pub started_at_us: u64,
}

/// The macOS call a reading came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Source {
    /// `proc_pid_rusage`, which only works on the user's own processes.
    PidRusage,
    /// `ledger`, which also works on other users' processes. Apple doesn't document it.
    Ledger,
}

/// Whether `ledger`'s readings were used in a scan. If not, the processes they're for have none.
///
/// Memory and CPU are checked apart, because one can be right while the other isn't.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LedgerState {
    pub memory: LedgerCheck,
    pub cpu: LedgerCheck,
}

/// How `ledger` compared with `proc_pid_rusage` on the user's own processes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum LedgerCheck {
    /// This macOS doesn't have it, or gives something else than we expect.
    #[default]
    Unavailable,
    /// There hasn't been enough to compare yet.
    Unchecked,
    /// The only one that means its readings were used.
    Passed,
    /// They didn't match, so its readings aren't used again until Culprit restarts.
    Failed,
}

/// A measured number and where it came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reading {
    pub value: u64,
    pub source: Source,
}

/// One process as seen in a single scan.
///
/// A reading is `None` when macOS wouldn't give it to us, never zero, so hidden usage
/// is never mistaken for no usage. Each one can be missing on its own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessSample {
    pub id: ProcessId,
    /// When it started, on the same clock as `Timestamp::awake_ns`.
    pub started_awake_ns: Option<u64>,
    pub parent_pid: i32,
    pub user_id: u32,
    pub name: String,
    /// The program's file. `None` for zombies and kernel_task.
    pub path: Option<String>,
    pub zombie: bool,
    /// Bytes, as Activity Monitor's Memory column counts them.
    pub footprint: Option<Reading>,
    /// Nanoseconds of user and system time since the process started.
    pub cpu_ns: Option<Reading>,
    /// Nanoseconds used by children that exited and were reaped, including their own
    /// children. Don't add it to `cpu_ns`: it repeats time we saw while they were running.
    pub children_cpu_ns: Option<Reading>,
    /// From the same call as `cpu_ns`. The ring doesn't keep it, only what `Contention` makes of
    /// it.
    pub scheduling: Option<Scheduling>,
}

/// How a process got to use the CPU, in nanoseconds since it started.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Scheduling {
    /// How long its threads were running or waiting for a core, added up.
    pub runnable_ns: u64,
    /// The part of its CPU time that ran at background, maintenance or utility priority.
    pub low_priority_ns: u64,
}

/// Every process on the Mac at one moment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Scan {
    /// Read just before the processes.
    pub time: Timestamp,
    /// How long the scan took, not counting sleep.
    pub took: Duration,
    /// Cores macOS could use at the time.
    pub core_count: NonZeroU32,
    pub processes: Vec<ProcessSample>,
    /// Processes that were there when the scan started, but exited before we could read them.
    pub exited_during: Vec<ProcessId>,
    pub ledger: LedgerState,
}

impl Scan {
    /// Whether the scan took so long that its processes weren't read at nearly the same
    /// moment, which makes their CPU rates less exact.
    pub fn is_slow(&self) -> bool {
        self.took > SLOW_SCAN
    }
}

/// How many processes macOS allows at once. Zombies count towards both limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProcessLimits {
    pub total: u32,
    pub per_user: u32,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::time::SystemTime;

    const SESSION: ProcessId = ProcessId {
        pid: 4821,
        started_at_us: 1_000,
    };
    const REUSED_PID: ProcessId = ProcessId {
        pid: 4821,
        started_at_us: 2_000,
    };

    #[test]
    fn reused_pid_is_a_different_process() {
        assert_ne!(SESSION, REUSED_PID);
    }

    #[test]
    fn same_pid_and_start_time_is_the_same_process() {
        let seen_again = ProcessId {
            pid: 4821,
            started_at_us: 1_000,
        };
        assert_eq!(SESSION, seen_again);
    }

    #[test]
    fn a_scan_is_slow_past_200_ms() {
        let mut scan = Scan {
            time: Timestamp {
                awake_ns: 0,
                total_ns: 0,
                wall: SystemTime::UNIX_EPOCH,
                boot_id: None,
            },
            took: Duration::from_millis(200),
            core_count: NonZeroU32::new(8).unwrap(),
            processes: Vec::new(),
            exited_during: Vec::new(),
            ledger: LedgerState::default(),
        };
        assert!(!scan.is_slow());
        scan.took = Duration::from_millis(201);
        assert!(scan.is_slow());
    }

    #[test]
    fn works_as_a_map_key() {
        let mut footprints: HashMap<ProcessId, u64> = HashMap::new();
        footprints.insert(SESSION, 5_400_000_000);

        assert_eq!(footprints.get(&SESSION), Some(&5_400_000_000));
        assert_eq!(footprints.get(&REUSED_PID), None);
    }
}
