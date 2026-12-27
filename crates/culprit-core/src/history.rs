use crate::child_cpu::ChildCpu;
use crate::clock::Timestamp;
use crate::contention;
use crate::groups::{Groups, ProcessGroups};
use crate::process::Scan;
use crate::ring::{Ring, RingError};
use crate::sessions::Sessions;
use crate::summaries::{Finished, Summaries, Summary};
use crate::system::SystemSample;
use crate::usage::{Interval, Usage, measure};

/// The ring together with the live accounting.
///
/// Scans only reach the accounting once the ring has accepted them, so a replay sees exactly
/// what live did. The live part isn't covered by the ring's memory limit.
#[derive(Debug)]
pub struct History {
    ring: Ring,
    children: ChildCpu,
    sessions: Sessions,
    groups: Groups,
    summaries: Summaries,
    /// Reads the bundle ID of the app in a folder.
    bundle_id: fn(&str) -> Option<String>,
    last_scan: Option<Scan>,
}

/// What we worked out from a scan that was stored.
#[derive(Debug, Clone, PartialEq)]
pub struct Added {
    pub groups: ProcessGroups,
    /// `None` for the first scan, which has nothing to compare with.
    pub usage: Option<Usage>,
    /// The window that ended with this scan, or just before it, if one did.
    pub summary: Option<Summary>,
    /// The same for the minute, which includes that window. See `Finished`.
    pub minute: Option<Summary>,
}

impl History {
    /// See `Ring::new` and `Groups::advance`.
    pub fn new(allocated_size: fn(usize) -> usize, bundle_id: fn(&str) -> Option<String>) -> Self {
        Self::with(Ring::new(allocated_size), bundle_id)
    }

    /// See `Ring::with_limit`.
    pub fn with_limit(
        retained_limit: usize,
        allocated_size: fn(usize) -> usize,
        bundle_id: fn(&str) -> Option<String>,
    ) -> Self {
        Self::with(Ring::with_limit(retained_limit, allocated_size), bundle_id)
    }

    /// The ring has to be empty, or live would have missed what's in it.
    fn with(ring: Ring, bundle_id: fn(&str) -> Option<String>) -> Self {
        Self {
            ring,
            children: ChildCpu::new(),
            sessions: Sessions::new(),
            groups: Groups::new(),
            summaries: Summaries::new(),
            bundle_id,
            last_scan: None,
        }
    }

    /// Stores a scan, and works out its groups and what was used since the last one that was
    /// accepted. A scan that's turned away changes neither.
    pub fn add_scan(&mut self, scan: Scan) -> Result<Added, RingError> {
        let missed = self.ring.missed_since();
        let next_sessions = self.sessions.advance(&scan);
        let (next_groups, groups) = self.groups.advance(&scan, &next_sessions, &self.bundle_id);
        let contention = self.last_scan.as_ref().and_then(|last| {
            let interval = Interval::between(&last.time, missed, &scan.time);
            contention::measure(last, &interval, &scan)
        });
        self.ring.add_scan(&scan, &groups, contention)?;
        self.sessions = next_sessions;
        self.groups = next_groups;

        let usage = match &self.last_scan {
            Some(last) => {
                let children = &mut self.children;
                Some(measure(last, missed, &scan, contention, children))
            }
            None => {
                self.children.update(&scan);
                None
            }
        };
        let Finished { window, minute } = self.summaries.add_scan(&scan, &groups, usage.as_ref());
        self.last_scan = Some(scan);
        Ok(Added {
            groups,
            usage,
            summary: window,
            minute,
        })
    }

    /// See `Ring::add_failed`.
    pub fn add_failed(&mut self, time: Option<&Timestamp>) {
        self.ring.add_failed(time);
    }

    /// See `Ring::add_skipped`.
    pub fn add_skipped(&mut self, time: &Timestamp) {
        self.ring.add_skipped(time);
    }

    /// Samples and scans have to be added in the order they were taken.
    pub fn add_system_sample(&mut self, sample: SystemSample) -> Result<(), RingError> {
        self.ring.add_system_sample(sample.clone())?;
        self.summaries.add_system_sample(sample);
        Ok(())
    }

    /// What we remember about sessions after the last scan that was accepted.
    pub fn sessions(&self) -> &Sessions {
        &self.sessions
    }

    /// The same for groups.
    pub fn groups(&self) -> &Groups {
        &self.groups
    }

    /// The window and the minute that are still open.
    pub fn summaries(&self) -> &Summaries {
        &self.summaries
    }

    /// For reading only, so nothing can be stored without the accounting seeing it.
    pub fn ring(&self) -> &Ring {
        &self.ring
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::groups::{AppId, Group};
    use crate::process::LedgerState;
    use crate::process::{ProcessId, ProcessSample, Reading, Source};
    use crate::replay::Replay;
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
            scheduling: None,
        }
    }

    const SLACK: &str = "/Applications/Slack.app/Contents/MacOS/Slack";

    fn bundle_id(folder: &str) -> Option<String> {
        (folder == "/Applications/Slack.app").then(|| "com.slack".to_string())
    }

    fn without_path(process: &ProcessSample) -> ProcessSample {
        ProcessSample {
            path: None,
            ..process.clone()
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
            ledger: LedgerState::default(),
        }
    }

    #[test]
    fn a_rejected_scan_changes_no_sessions_or_groups() {
        let codex = process("/usr/local/bin/codex", 60, 1);
        let shell = process("/bin/zsh", 70, 60);
        let slack = process(SLACK, 75, 1);
        let first = scan(100, &[codex, shell.clone(), slack.clone()]);
        // Without the agent, and with Slack running something else.
        let left = [shell.clone(), process("/bin/ls", 75, 1)];

        let mut too_many = left.to_vec();
        too_many.extend((1_000..4_000).map(|pid| process("/bin/ls", pid, 1)));
        let mut restarted = scan(104, &left);
        restarted.time.boot_id = Some("another boot".to_string());
        // Two of each, because two scans without the agent would finish its session.
        let rejected = [
            (scan(100, &left), RingError::WrongTime),
            (restarted, RingError::WrongTime),
            (scan(104, &too_many), RingError::TooBig),
        ];
        for (bad, error) in rejected {
            let mut history = History::with_limit(100_000, |bytes| bytes, bundle_id);
            let groups = history.add_scan(first.clone()).unwrap().groups;
            let before = (history.sessions().clone(), history.groups().clone());
            for _ in 0..2 {
                assert_eq!(history.add_scan(bad.clone()), Err(error));
                assert_eq!(
                    (history.sessions(), history.groups()),
                    (&before.0, &before.1)
                );
            }
            // So this is only the first one without the agent, and a new agent still joins.
            let agent = process("/usr/local/bin/claude", 90, 70);
            let next = [shell.clone(), agent.clone(), without_path(&slack)];
            let added = history.add_scan(scan(106, &next)).unwrap();
            let session = groups[&shell.id].clone();
            let expected = [
                (shell.id, session.clone()),
                (agent.id, session),
                (slack.id, groups[&slack.id].clone()),
            ];
            assert_eq!(added.groups, expected.into());
        }

        // This one gets furthest before it fails, and the ring can't take new processes again.
        let mut history = History::with_limit(100_000, |bytes| bytes, bundle_id);
        history.add_scan(first).unwrap();
        let before = (history.sessions().clone(), history.groups().clone());
        history.ring.use_up_numbers();
        let error = RingError::Record(RecordError::OutOfEntryNumbers);
        assert_eq!(history.add_scan(scan(102, &left)), Err(error));
        assert_eq!(
            (history.sessions(), history.groups()),
            (&before.0, &before.1)
        );
    }

    #[test]
    fn groups_and_agent_types_outlive_what_they_came_from() {
        let codex = process("/usr/local/bin/codex", 60, 1);
        let shell = process("/bin/zsh", 70, 60);
        let slack = process(SLACK, 75, 1);
        let logd = process("/usr/libexec/logd", 76, 1);
        let mut history = History::new(|bytes| bytes, bundle_id);
        history
            .add_scan(scan(
                100,
                &[codex.clone(), shell, slack.clone(), logd.clone()],
            ))
            .unwrap();
        // Every path goes, along with the agent, and then everything that ever showed them.
        let left = [process("/bin/zsh", 70, 1), slack, logd].map(|p| without_path(&p));
        for seconds in (102..=1_000).step_by(2) {
            history.add_scan(scan(seconds, &left)).unwrap();
        }

        let stored: Vec<_> = history.ring().scans().map(Result::unwrap).collect();
        let mut processes = stored.iter().flat_map(|stored| &stored.scan.processes);
        assert!(processes.all(|p| p.id != codex.id && p.path.is_none()));
        let exact = history.ring().replay().map(|r| r.unwrap().groups);
        let cold = Replay::cold(history.ring().scans()).map(|r| r.unwrap().groups);
        let everywhere = stored.iter().map(|stored| stored.groups.clone());
        for groups in everywhere.chain(exact).chain(cold) {
            let [shell, slack, logd] = left.each_ref().map(|process| &groups[&process.id]);
            let Group::Session(session) = shell else {
                panic!("{shell:?} isn't a session");
            };
            assert_eq!(session.root, codex.id);
            assert_eq!(session.agent.name(), "codex");
            assert_eq!(slack, &Group::App(AppId::Bundle("com.slack".into())));
            assert_eq!(logd, &Group::System);
        }
    }

    #[test]
    fn system_processes_can_still_be_told_apart() {
        let using = |path, pid, footprint: Option<u64>, cpu_ns| {
            let reading = |value| Reading {
                value,
                source: Source::PidRusage,
            };
            ProcessSample {
                footprint: footprint.map(reading),
                cpu_ns: Some(reading(cpu_ns)),
                ..process(path, pid, 1)
            }
        };
        let window_server = "/System/Library/PrivateFrameworks/SkyLight.framework/WindowServer";
        let spotlight = "/System/Library/Frameworks/CoreServices.framework/mds_stores";
        let scans = [
            scan(
                100,
                &[
                    using(window_server, 80, Some(900), 0),
                    using(spotlight, 81, Some(100), 0),
                ],
            ),
            // One of them can't be fully read, which is no reason to lose the rest.
            scan(
                102,
                &[
                    using(window_server, 80, None, 1_000_000_000),
                    using(spotlight, 81, Some(5_000), 3_000_000_000),
                ],
            ),
        ];
        let mut history = History::new(|bytes| bytes, bundle_id);
        for scan in &scans {
            history.add_scan(scan.clone()).unwrap();
        }

        let stored: Vec<_> = history.ring().scans().map(Result::unwrap).collect();
        for (stored, scan) in stored.iter().zip(&scans) {
            assert_eq!(&stored.scan, scan);
            assert!(stored.groups.values().all(|group| *group == Group::System));
        }
        let replayed = history.ring().replay().next().unwrap().unwrap();
        let cores = [80, 81].map(|pid| {
            let id = process("", pid, 1).id;
            replayed.usage.average_cores[&id]
        });
        assert_eq!(cores, [Some(0.5), Some(1.5)]);
    }
}
