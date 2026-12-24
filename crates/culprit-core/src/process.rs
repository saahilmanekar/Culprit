use crate::clock::Timestamp;

/// A process, identified by its PID and start time.
///
/// macOS reuses PIDs, so a PID alone can refer to different processes over time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ProcessId {
    /// Same type as macOS's `pid_t`.
    pub pid: i32,
    /// Microseconds since the Unix epoch.
    pub started_at_us: u64,
}

/// The macOS call a reading came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// `proc_pid_rusage`, which only works on the user's own processes.
    PidRusage,
    /// A second source for tests, until there is a real one.
    #[cfg(test)]
    Test,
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
}

/// Every process on the Mac at one moment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Scan {
    /// Read just before the processes.
    pub time: Timestamp,
    pub processes: Vec<ProcessSample>,
    /// Processes that were there when the scan started, but exited before we could read them.
    pub exited_during: Vec<ProcessId>,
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
    fn works_as_a_map_key() {
        let mut footprints: HashMap<ProcessId, u64> = HashMap::new();
        footprints.insert(SESSION, 5_400_000_000);

        assert_eq!(footprints.get(&SESSION), Some(&5_400_000_000));
        assert_eq!(footprints.get(&REUSED_PID), None);
    }
}
