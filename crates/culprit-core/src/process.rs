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

/// One process as seen in a single scan.
///
/// macOS hides memory and CPU time for other users' processes. Those fields are
/// `None` then, never zero, so hidden usage is never mistaken for no usage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessSample {
    pub id: ProcessId,
    pub parent_pid: i32,
    pub user_id: u32,
    pub name: String,
    /// The program's file. `None` for zombies and kernel_task.
    pub path: Option<String>,
    pub zombie: bool,
    /// Bytes, as Activity Monitor's Memory column counts them.
    pub footprint: Option<u64>,
    /// Nanoseconds of user and system time since the process started.
    pub cpu_ns: Option<u64>,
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
