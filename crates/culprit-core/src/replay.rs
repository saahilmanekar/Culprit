use crate::child_cpu::{ChildCpu, FoundCpu};
use crate::clock::Timestamp;
use crate::process::{ProcessId, Scan};
use crate::ring::{Missed, RecordError};
use crate::usage::{Usage, measure};
use std::collections::HashSet;

/// How much a replay knows about what came before its first scan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplayKind {
    /// It has the accounting from back then, so it gives the same results as live did, as long
    /// as the accounting code is the same. That includes any mistakes live made.
    Exact,
    /// It only has the scans. CPU of exited children is set aside for every process that was
    /// already running, even if the first scan missed it, because some of it may have been
    /// counted before.
    Cold,
}

/// Goes through stored scans and works out CPU use again, one interval at a time.
///
/// Results start with the second scan. What happened before the first one needs a scan that
/// isn't there, so there's no result for it. After an error, there are no more results.
pub struct Replay<I> {
    kind: ReplayKind,
    children: ChildCpu,
    scans: I,
    before: Option<(Scan, Missed)>,
    /// For a cold replay, the processes in the first scan and when it was taken.
    first: Option<(Timestamp, HashSet<ProcessId>)>,
    stopped: bool,
}

impl<I: Iterator<Item = Result<(Scan, Missed), RecordError>>> Replay<I> {
    /// `opening` is the accounting right after the first of these scans.
    pub(crate) fn exact(opening: ChildCpu, scans: I) -> Self {
        Self::new(ReplayKind::Exact, opening, scans)
    }

    /// Replays scans on their own, each with the ones missed right after it.
    pub fn cold(scans: I) -> Self {
        Self::new(ReplayKind::Cold, ChildCpu::new(), scans)
    }

    fn new(kind: ReplayKind, children: ChildCpu, scans: I) -> Self {
        Self {
            kind,
            children,
            scans,
            before: None,
            first: None,
            stopped: false,
        }
    }

    pub fn kind(&self) -> ReplayKind {
        self.kind
    }

    fn next_usage(&mut self) -> Result<Option<(Scan, Usage)>, RecordError> {
        let (before, missed) = match self.before.take() {
            Some(before) => before,
            None => {
                let Some(first) = self.scans.next().transpose()? else {
                    return Ok(None);
                };
                if self.kind == ReplayKind::Cold {
                    self.children.update(&first.0);
                    let running = first.0.processes.iter().map(|p| p.id).collect();
                    self.first = Some((first.0.time.clone(), running));
                }
                first
            }
        };
        let Some((scan, missed_after)) = self.scans.next().transpose()? else {
            return Ok(None);
        };

        let mut usage = measure(&before, missed, &scan, &mut self.children);
        if let Some((time, running)) = &self.first {
            for process in &scan.processes {
                // Live allows for processes that are listed a little late. Here that could credit
                // one that was already running, so it has to have started after the first scan.
                let started = process.started_awake_ns;
                let is_new = started.is_some_and(|started| started > time.awake_ns)
                    && !running.contains(&process.id);
                if let Some(Some(found)) = usage.found_cpu.get_mut(&process.id)
                    && let FoundCpu::Credited { ns, .. } = *found
                    && !is_new
                {
                    *found = FoundCpu::SetAside { ns };
                }
            }
        }
        self.before = Some((scan.clone(), missed_after));
        Ok(Some((scan, usage)))
    }
}

/// Each scan after the first, with what was used since the one before it.
impl<I: Iterator<Item = Result<(Scan, Missed), RecordError>>> Iterator for Replay<I> {
    type Item = Result<(Scan, Usage), RecordError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.stopped {
            return None;
        }
        let next = self.next_usage().transpose();
        self.stopped = !matches!(next, Some(Ok(_)));
        next
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::process::{ProcessSample, Reading, Source};
    use std::num::NonZeroU32;
    use std::time::{Duration, SystemTime};

    const SECOND: u64 = 1_000_000_000;

    /// A process whose exited children have used this many seconds.
    fn process(pid: i32, started_awake_ns: Option<u64>, children: u64) -> ProcessSample {
        let reading = |value| {
            Some(Reading {
                value,
                source: Source::PidRusage,
            })
        };
        ProcessSample {
            id: ProcessId {
                pid,
                started_at_us: pid as u64,
            },
            started_awake_ns,
            parent_pid: 0,
            user_id: 501,
            name: "test".to_string(),
            path: None,
            zombie: false,
            footprint: None,
            cpu_ns: reading(0),
            children_cpu_ns: reading(children * SECOND),
        }
    }

    fn scan(seconds: u64, processes: Vec<ProcessSample>) -> Scan {
        Scan {
            time: Timestamp {
                awake_ns: seconds * SECOND,
                total_ns: seconds * SECOND,
                wall: SystemTime::UNIX_EPOCH,
                boot_id: Some("this boot".to_string()),
            },
            took: Duration::from_millis(5),
            core_count: NonZeroU32::new(8).unwrap(),
            processes,
            exited_during: Vec::new(),
        }
    }

    #[test]
    fn cold_replay_never_guesses_that_a_process_is_new() {
        const MS: u64 = 1_000_000;
        // It started while the first scan was being taken, so only being in it shows we have
        // a starting point for it.
        let during = |children| process(1, Some(100 * SECOND + MS), children);
        // The first scan missed all of these.
        let just_before = |children| process(2, Some(100 * SECOND - MS), children);
        let same_moment = |children| process(3, Some(100 * SECOND), children);
        let unknown = |children| process(4, None, children);
        let just_after = |children| process(5, Some(100 * SECOND + MS), children);
        let all = |children| {
            vec![
                during(children),
                just_before(children),
                same_moment(children),
                unknown(children),
                just_after(children),
            ]
        };
        let scans = [
            scan(100, vec![during(0)]),
            scan(102, all(1)),
            scan(104, all(3)),
        ];

        let replay = Replay::cold(scans.into_iter().map(|scan| Ok((scan, Missed::default()))));
        let found: Vec<_> = replay
            .map(|result| {
                let (scan, usage) = result.unwrap();
                let found = scan.processes.iter().map(|p| usage.found_cpu[&p.id]);
                found.collect::<Vec<_>>()
            })
            .collect();
        let aside = |seconds: u64| {
            Some(FoundCpu::SetAside {
                ns: seconds * SECOND,
            })
        };
        let credited = |seconds: u64, since_awake_ns: u64| {
            Some(FoundCpu::Credited {
                ns: seconds * SECOND,
                since_awake_ns,
            })
        };
        let new = credited(1, 100 * SECOND + MS);
        assert_eq!(found[0], [aside(1), aside(1), aside(1), None, new]);
        let new = credited(2, 102 * SECOND);
        assert_eq!(found[1], [aside(2), aside(2), aside(2), aside(2), new]);
    }

    #[test]
    fn a_replay_stops_at_a_bad_scan() {
        let good = |seconds| Ok((scan(seconds, vec![]), Missed::default()));
        let bad = Err(RecordError::UnknownEntry(7));
        let mut replay =
            Replay::cold([good(100), good(102), bad, good(106), good(108)].into_iter());
        assert!(replay.next().unwrap().is_ok());
        assert_eq!(
            replay.next().unwrap().unwrap_err(),
            RecordError::UnknownEntry(7)
        );
        assert!(replay.next().is_none());
    }
}
