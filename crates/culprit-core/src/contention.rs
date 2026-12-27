use crate::clock::Gap;
use crate::cpu::started_after;
use crate::process::{ProcessSample, Scan};
use crate::usage::Interval;
use std::collections::{HashMap, HashSet};

// None of these three are settled. They're from a few measurements on one Mac, and everything
// they're based on is kept too, so they can be checked and changed later.

/// How many cores a process has to use before its slowdown counts. A nearly idle app with many
/// threads can look like it waited for ages.
pub const WORKING_CORES: f64 = 0.1;
/// How much of all cores has to be busy for contention.
pub const BUSY_SHARE: f64 = 0.9;
/// See `Contention::slowdown`.
pub const CONTENDED_SLOWDOWN: f64 = 1.5;

/// More threads than a process can have, so waiting for more cores than this isn't real.
const MOST_THREADS: u64 = 100_000;

/// CPU scheduling contention: how long working processes were ready to run between two scans, and
/// how long they really ran.
///
/// It says nothing about waiting for the disk, the network or memory. An app with many threads can
/// also mostly wait for itself. So it never proves that an app was slow or that the Mac didn't
/// respond.
///
/// Processes that started and exited in between aren't in here at all.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Contention {
    /// CPU time of the processes in `counted`, all together.
    pub cpu_ns: u64,
    /// How long their threads were running or waiting for a core, added up.
    pub runnable_ns: u64,
    pub counted: u32,

    // Processes that were left out, by reason.
    /// Used less than `WORKING_CORES`.
    pub mostly_idle: u32,
    /// Did most of its work at low priority, where macOS makes it wait on purpose. This doesn't
    /// include work started with `nice`.
    pub low_priority: u32,
    /// macOS wouldn't tell us, or we don't have an earlier reading to compare with.
    pub unavailable: u32,
    /// The numbers made no sense, for example because one went backward.
    pub invalid: u32,
    /// Was in the first scan but had exited by the second, so we don't know its last part.
    pub gone: u32,
}

impl Contention {
    /// Runnable time over CPU time, so 2 means they waited for a core as long as they ran. It comes
    /// from the totals, not from each process's own ratio. `None` if none were counted. It can be slightly under 1, because macOS doesn't update both
    /// numbers at exactly the same moment.
    pub fn slowdown(&self) -> Option<f64> {
        (self.cpu_ns > 0).then_some(self.runnable_ns as f64 / self.cpu_ns as f64)
    }

    /// Whether the CPU was nearly full and programs were waiting for it. `busy_share` is how much
    /// of all cores was busy, from 0 to 1. `None` if we can't tell.
    pub fn is_contended(&self, busy_share: Option<f64>) -> Option<bool> {
        if busy_share? < BUSY_SHARE {
            return Some(false);
        }
        Some(self.slowdown()? >= CONTENDED_SLOWDOWN)
    }

    pub(crate) fn add(&mut self, more: &Self) {
        self.cpu_ns += more.cpu_ns;
        self.runnable_ns += more.runnable_ns;
        self.counted += more.counted;
        self.mostly_idle += more.mostly_idle;
        self.low_priority += more.low_priority;
        self.unavailable += more.unavailable;
        self.invalid += more.invalid;
        self.gone += more.gone;
    }
}

/// Compares two scans. `None` if the time between them wasn't normal, because of sleep or a
/// missed scan for example.
pub(crate) fn measure(before: &Scan, interval: &Interval, after: &Scan) -> Option<Contention> {
    let Gap::Awake { awake_ns } = interval.gap else {
        return None;
    };
    if !interval.is_continuous() {
        return None;
    }
    let earlier: HashMap<_, _> = running(before).map(|p| (p.id, p)).collect();

    let mut result = Contention::default();
    for process in running(after) {
        let spent = match earlier.get(&process.id) {
            Some(earlier) => Spent::between(earlier, process),
            None if started_after(process, &before.time) => Spent::so_far(process),
            None => Err(Unusable::Unavailable),
        };
        let all_cores = u64::from(after.core_count.get());
        let kind = spent.and_then(|spent| Ok((spent.kind(awake_ns, all_cores)?, spent)));
        match kind {
            Ok((Kind::MostlyIdle, _)) => result.mostly_idle += 1,
            Ok((Kind::LowPriority, _)) => result.low_priority += 1,
            Ok((Kind::Working, spent)) => {
                result.counted += 1;
                result.cpu_ns += spent.cpu_ns;
                result.runnable_ns += spent.runnable_ns;
            }
            Err(Unusable::Unavailable) => result.unavailable += 1,
            Err(Unusable::Invalid) => result.invalid += 1,
        }
    }
    let present: HashSet<_> = running(after).map(|p| p.id).collect();
    let gone = running(before).filter(|p| !present.contains(&p.id));
    result.gone = gone.count() as u32;
    Some(result)
}

/// A zombie has already exited.
fn running(scan: &Scan) -> impl Iterator<Item = &ProcessSample> {
    scan.processes.iter().filter(|process| !process.zombie)
}

/// What one process did between two scans.
#[derive(Debug, Clone, Copy)]
struct Spent {
    cpu_ns: u64,
    runnable_ns: u64,
    low_priority_ns: u64,
}

#[derive(Debug, Clone, Copy)]
enum Unusable {
    Unavailable,
    Invalid,
}

#[derive(Debug, Clone, Copy)]
enum Kind {
    Working,
    MostlyIdle,
    LowPriority,
}

impl Spent {
    /// Since the process started.
    fn so_far(process: &ProcessSample) -> Result<Self, Unusable> {
        let known = process.cpu_ns.zip(process.scheduling);
        let (cpu, scheduling) = known.ok_or(Unusable::Unavailable)?;
        Ok(Self {
            cpu_ns: cpu.value,
            runnable_ns: scheduling.runnable_ns,
            low_priority_ns: scheduling.low_priority_ns,
        })
    }

    fn between(before: &ProcessSample, now: &ProcessSample) -> Result<Self, Unusable> {
        let (old, new) = (Self::so_far(before)?, Self::so_far(now)?);
        // Different macOS calls can count differently, so their numbers can't be subtracted.
        if before.cpu_ns.map(|r| r.source) != now.cpu_ns.map(|r| r.source) {
            return Err(Unusable::Unavailable);
        }
        let since = |old: u64, new: u64| new.checked_sub(old).ok_or(Unusable::Invalid);
        Ok(Self {
            cpu_ns: since(old.cpu_ns, new.cpu_ns)?,
            runnable_ns: since(old.runnable_ns, new.runnable_ns)?,
            low_priority_ns: since(old.low_priority_ns, new.low_priority_ns)?,
        })
    }

    fn kind(&self, awake_ns: u64, all_cores: u64) -> Result<Kind, Unusable> {
        // The clocks don't match exactly, so half to double leaves plenty of room.
        if self.cpu_ns / 2 > awake_ns.saturating_mul(all_cores)
            || self.runnable_ns > awake_ns.saturating_mul(MOST_THREADS)
        {
            return Err(Unusable::Invalid);
        }
        if (self.cpu_ns as f64) < WORKING_CORES * awake_ns as f64 {
            return Ok(Kind::MostlyIdle);
        }
        // Running counts as runnable, so it can't really be less.
        if self.runnable_ns < self.cpu_ns / 2 {
            return Err(Unusable::Invalid);
        }
        if self.low_priority_ns > self.cpu_ns / 2 {
            return Ok(Kind::LowPriority);
        }
        Ok(Kind::Working)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::Timestamp;
    use crate::process::LedgerState;
    use crate::process::{ProcessId, Reading, Scheduling, Source};
    use crate::ring::Missed;
    use std::num::NonZeroU32;
    use std::time::{Duration, SystemTime};

    const MS: u64 = 1_000_000;
    const STEP_MS: u64 = 2_000;
    /// Started long before the first scan.
    const OLD: u64 = 1;

    /// CPU, runnable and low-priority time in milliseconds.
    fn process(pid: i32, started_ms: u64, [cpu, runnable, low]: [u64; 3]) -> ProcessSample {
        ProcessSample {
            id: ProcessId {
                pid,
                started_at_us: started_ms * 1_000,
            },
            started_awake_ns: Some(started_ms * MS),
            parent_pid: 1,
            user_id: 501,
            name: "test".to_string(),
            path: None,
            zombie: false,
            footprint: None,
            cpu_ns: Some(Reading {
                value: cpu * MS,
                source: Source::PidRusage,
            }),
            children_cpu_ns: None,
            scheduling: Some(Scheduling {
                runnable_ns: runnable * MS,
                low_priority_ns: low * MS,
            }),
        }
    }

    fn scan(ms: u64, processes: Vec<ProcessSample>) -> Scan {
        Scan {
            time: Timestamp {
                awake_ns: ms * MS,
                total_ns: ms * MS,
                wall: SystemTime::UNIX_EPOCH,
                boot_id: Some("boot".to_string()),
            },
            took: Duration::from_millis(5),
            core_count: NonZeroU32::new(10).unwrap(),
            processes,
            exited_during: Vec::new(),
            ledger: LedgerState::default(),
        }
    }

    fn measure_scans(before: &Scan, after: &Scan) -> Option<Contention> {
        let interval = Interval::between(&before.time, Missed::default(), &after.time);
        measure(before, &interval, after)
    }

    fn between(before: Vec<ProcessSample>, after: Vec<ProcessSample>) -> Contention {
        measure_scans(&scan(10_000, before), &scan(10_000 + STEP_MS, after)).unwrap()
    }

    /// What one old process makes of these amounts in one step.
    fn only(amounts: [u64; 3]) -> Contention {
        let start = [5_000, 6_000, 100];
        let end = [0, 1, 2].map(|i| start[i] + amounts[i]);
        between(vec![process(1, OLD, start)], vec![process(1, OLD, end)])
    }

    #[test]
    fn adds_up_amounts_and_does_not_average_ratios() {
        let before = vec![process(1, OLD, [100, 100, 0]), process(2, OLD, [0, 50, 0])];
        let after = vec![
            // 1 time and 4 times as long, but the first one did far more.
            process(1, OLD, [1_900, 1_900, 0]),
            process(2, OLD, [200, 850, 0]),
        ];
        let result = between(before, after);
        let expected = Contention {
            cpu_ns: 2_000 * MS,
            runnable_ns: 2_600 * MS,
            counted: 2,
            ..Contention::default()
        };
        assert_eq!(result, expected);
        assert_eq!(result.slowdown(), Some(1.3));
    }

    #[test]
    fn leaves_out_idle_and_low_priority_processes() {
        // What a nearly idle video app really did: 7 ms of CPU, and 30 s of "waiting".
        let idle = only([7, 30_000, 0]);
        assert_eq!(
            (idle.mostly_idle, idle.counted, idle.slowdown()),
            (1, 0, None)
        );
        // A tenth of a core is just enough.
        assert_eq!(only([199, 199, 0]).mostly_idle, 1);
        assert_eq!(only([200, 200, 0]).counted, 1);

        let low = only([1_000, 4_000, 501]);
        assert_eq!((low.low_priority, low.counted, low.cpu_ns), (1, 0, 0));
        assert_eq!(only([1_000, 4_000, 500]).counted, 1);
    }

    #[test]
    fn numbers_that_make_no_sense_are_never_used() {
        let at = |amounts| vec![process(1, OLD, amounts)];
        // Any of the three can go backward.
        for lower in [[999, 9_000, 900], [9_000, 1_999, 900], [9_000, 9_000, 499]] {
            let result = between(at([1_000, 2_000, 500]), at(lower));
            assert_eq!((result.invalid, result.counted), (1, 0), "{lower:?}");
        }
        // More than all cores could have done, and running without being runnable.
        for wrong in [
            [50_000, 50_000, 0],
            [1_000, 400, 0],
            [1_000, u64::MAX / MS / 2, 0],
        ] {
            let result = only(wrong);
            assert_eq!((result.invalid, result.counted), (1, 0), "{wrong:?}");
        }
        // macOS updates the two at slightly different times.
        assert_eq!(only([1_000, 990, 0]).slowdown(), Some(0.99));
    }

    #[test]
    fn only_uses_all_of_a_process_if_it_is_new() {
        let used = [1_000, 3_000, 0];
        // It started after the first scan.
        let new = between(vec![], vec![process(1, 11_000, used)]);
        assert_eq!((new.counted, new.runnable_ns), (1, 3_000 * MS));
        // The first scan missed it, so most of this can be old.
        let missed = between(vec![], vec![process(1, OLD, used)]);
        assert_eq!((missed.unavailable, missed.counted), (1, 0));
        // Another process has the PID now. The old one's numbers aren't subtracted.
        let reused = between(
            vec![process(1, OLD, [900, 900, 0])],
            vec![process(1, 11_000, used)],
        );
        assert_eq!(
            (reused.counted, reused.cpu_ns, reused.gone),
            (1, 1_000 * MS, 1)
        );
    }

    #[test]
    fn says_what_it_could_not_see() {
        let hidden = |process: ProcessSample| ProcessSample {
            started_awake_ns: None,
            cpu_ns: None,
            scheduling: None,
            ..process
        };
        let zombie = |process: ProcessSample| ProcessSample {
            zombie: true,
            ..hidden(process)
        };
        let old = |pid| process(pid, OLD, [0, 0, 0]);
        let busy = |pid| process(pid, OLD, [1_000, 1_000, 0]);
        let result = between(
            vec![
                old(1),
                hidden(old(2)),
                old(3),
                old(4),
                old(5),
                zombie(old(6)),
            ],
            vec![busy(1), hidden(old(2)), hidden(old(3)), zombie(old(4))],
        );
        let expected = Contention {
            cpu_ns: 1_000 * MS,
            runnable_ns: 1_000 * MS,
            counted: 1,
            unavailable: 2,
            gone: 2,
            ..Contention::default()
        };
        assert_eq!(result, expected);

        // The same process twice in one list doesn't break the count.
        let twice = between(vec![old(1)], vec![busy(1), busy(1)]);
        assert_eq!(twice.gone, 0);

        // From another macOS call.
        let mut other = busy(1);
        other.cpu_ns = other.cpu_ns.map(|reading| Reading {
            source: Source::Ledger,
            ..reading
        });
        assert_eq!(between(vec![old(1)], vec![other.clone()]).unavailable, 1);

        // `ledger` has the CPU of other users' processes, but not how long they waited.
        other.scheduling = None;
        let hidden = between(vec![other.clone()], vec![other]);
        assert_eq!((hidden.unavailable, hidden.counted), (1, 0));
    }

    #[test]
    fn there_is_no_result_if_the_time_between_was_not_normal() {
        let before = scan(10_000, vec![process(1, OLD, [0, 0, 0])]);
        let after = |ms| scan(ms, vec![process(1, OLD, [1_000, 3_000, 0])]);
        assert!(measure_scans(&before, &after(12_000)).is_some());

        let mut slept = after(12_000);
        slept.time.total_ns += 60_000 * MS;
        let mut restarted = after(12_000);
        restarted.time.boot_id = Some("another boot".to_string());
        // Too long, no time at all, and backward.
        let others = [13_001, 10_000, 9_000].map(after);
        for after in [slept, restarted].iter().chain(&others) {
            assert_eq!(measure_scans(&before, after), None);
        }

        let missed = Missed {
            skipped: 1,
            ..Missed::default()
        };
        let after = after(12_000);
        let interval = Interval::between(&before.time, missed, &after.time);
        assert_eq!(measure(&before, &interval, &after), None);
    }

    #[test]
    fn only_contended_if_the_mac_is_busy_and_work_is_slowed() {
        let slowed = only([1_000, 1_500, 0]);
        assert_eq!(slowed.is_contended(Some(0.9)), Some(true));
        assert_eq!(slowed.is_contended(Some(0.89)), Some(false));
        assert_eq!(slowed.is_contended(None), None);
        // Full, but nobody had to wait for long.
        assert_eq!(only([1_000, 1_490, 0]).is_contended(Some(1.0)), Some(false));

        // With nothing to go by, only a Mac with room to spare is clear.
        let nothing = Contention::default();
        assert_eq!(nothing.is_contended(Some(1.0)), None);
        assert_eq!(nothing.is_contended(Some(0.1)), Some(false));
    }
}
