use crate::child_cpu::ChildCpu;
use crate::clock::Timestamp;
use crate::process::Scan;
use crate::ring::{Ring, RingError};
use crate::sessions::{SessionRoots, Sessions};
use crate::system::SystemSample;
use crate::usage::{Usage, measure};

/// The ring together with the live accounting.
///
/// Scans only reach the accounting once the ring has accepted them, so a replay sees exactly
/// what live did. The live part isn't covered by the ring's memory limit.
#[derive(Debug)]
pub struct History {
    ring: Ring,
    children: ChildCpu,
    sessions: Sessions,
    last_scan: Option<Scan>,
}

/// What we worked out from a scan that was stored.
#[derive(Debug, Clone, PartialEq)]
pub struct Added {
    pub sessions: SessionRoots,
    /// `None` for the first scan, which has nothing to compare with.
    pub usage: Option<Usage>,
}

impl History {
    /// See `Ring::new`.
    pub fn new(allocated_size: fn(usize) -> usize) -> Self {
        Self::with(Ring::new(allocated_size))
    }

    /// See `Ring::with_limit`.
    pub fn with_limit(retained_limit: usize, allocated_size: fn(usize) -> usize) -> Self {
        Self::with(Ring::with_limit(retained_limit, allocated_size))
    }

    /// The ring has to be empty, or live would have missed what's in it.
    fn with(ring: Ring) -> Self {
        Self {
            ring,
            children: ChildCpu::new(),
            sessions: Sessions::new(),
            last_scan: None,
        }
    }

    /// Stores a scan, and works out its sessions and what was used since the last one that was
    /// accepted. A scan that's turned away changes neither.
    pub fn add_scan(&mut self, scan: Scan) -> Result<Added, RingError> {
        let missed = self.ring.missed_since();
        let (next, sessions) = self.sessions.advance(&scan);
        self.ring.add_scan(&scan, &sessions)?;
        self.sessions = next;

        let usage = match &self.last_scan {
            Some(last) => Some(measure(last, missed, &scan, &mut self.children)),
            None => {
                self.children.update(&scan);
                None
            }
        };
        self.last_scan = Some(scan);
        Ok(Added { sessions, usage })
    }

    /// See `Ring::add_failed`.
    pub fn add_failed(&mut self, time: Option<&Timestamp>) {
        self.ring.add_failed(time);
    }

    /// See `Ring::add_skipped`.
    pub fn add_skipped(&mut self, time: &Timestamp) {
        self.ring.add_skipped(time);
    }

    pub fn add_system_sample(&mut self, sample: SystemSample) -> Result<(), RingError> {
        self.ring.add_system_sample(sample)
    }

    /// What we remember about sessions after the last scan that was accepted.
    pub fn sessions(&self) -> &Sessions {
        &self.sessions
    }

    /// For reading only, so nothing can be stored without the accounting seeing it.
    pub fn ring(&self) -> &Ring {
        &self.ring
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::process::{ProcessId, ProcessSample};
    use crate::ring::RecordError;
    use std::num::NonZeroU32;
    use std::time::{Duration, SystemTime};

    fn process(path: &str, pid: i32, parent_pid: i32) -> ProcessSample {
        ProcessSample {
            id: ProcessId {
                pid,
                started_at_us: pid as u64,
            },
            started_awake_ns: None,
            parent_pid,
            user_id: 501,
            name: "test".to_string(),
            path: Some(path.to_string()),
            zombie: false,
            footprint: None,
            cpu_ns: None,
            children_cpu_ns: None,
        }
    }

    fn scan(seconds: u64, processes: &[ProcessSample]) -> Scan {
        Scan {
            time: Timestamp {
                awake_ns: seconds * 1_000_000_000,
                total_ns: seconds * 1_000_000_000,
                wall: SystemTime::UNIX_EPOCH,
                boot_id: Some("this boot".to_string()),
            },
            took: Duration::from_millis(5),
            core_count: NonZeroU32::new(8).unwrap(),
            processes: processes.to_vec(),
            exited_during: Vec::new(),
        }
    }

    #[test]
    fn a_rejected_scan_changes_no_sessions() {
        let claude = process("/usr/local/bin/claude", 60, 1);
        let shell = process("/bin/zsh", 70, 60);
        let left = std::slice::from_ref(&shell);

        let too_big: Vec<_> = (1_000..4_000)
            .map(|pid| process("/bin/ls", pid, 1))
            .collect();
        let mut restarted = scan(104, left);
        restarted.time.boot_id = Some("another boot".to_string());
        // Two of each, because two scans without the agent would finish its session.
        let rejected = [
            (scan(100, left), RingError::WrongTime),
            (restarted, RingError::WrongTime),
            (scan(104, &too_big), RingError::TooBig),
        ];
        for (bad, error) in rejected {
            let mut history = History::with_limit(100_000, |bytes| bytes);
            history
                .add_scan(scan(100, &[claude.clone(), shell.clone()]))
                .unwrap();
            let before = history.sessions().clone();
            for _ in 0..2 {
                assert_eq!(history.add_scan(bad.clone()), Err(error));
                assert_eq!(history.sessions(), &before);
            }
            // So this is only the first one without it, and a new agent still joins.
            let agent = process("/usr/local/bin/claude", 90, 70);
            let added = history.add_scan(scan(106, &[shell.clone(), agent.clone()]));
            let expected = [(shell.id, claude.id), (agent.id, claude.id)];
            assert_eq!(added.unwrap().sessions, expected.into());
        }

        // This one gets furthest before it fails, and the ring can't take new processes again.
        let mut history = History::with_limit(100_000, |bytes| bytes);
        history
            .add_scan(scan(100, &[claude, shell.clone()]))
            .unwrap();
        let before = history.sessions().clone();
        history.ring.use_up_numbers();
        let bad = scan(102, &[shell, process("/bin/ls", 80, 70)]);
        let error = RingError::Record(RecordError::OutOfEntryNumbers);
        assert_eq!(history.add_scan(bad), Err(error));
        assert_eq!(history.sessions(), &before);
    }
}
