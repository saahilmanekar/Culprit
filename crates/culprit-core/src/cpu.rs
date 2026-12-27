use crate::clock::{Gap, Timestamp, gap};
use crate::process::{ProcessId, ProcessSample, Scan};
use crate::system::CoreTicks;
use std::collections::HashMap;

const TICKS_PER_SECOND: f64 = 100.0;

/// A new process can take a moment to show up in the process list, so one that started this
/// long before a scan still counts as new. The longest delay we measured was 1.1 ms, on one Mac
/// (Apple silicon, macOS 15.7).
const LISTING_DELAY_NS: u64 = 10_000_000;

/// Works out how many cores each process kept busy between two scans, where 1.0 is one
/// core's full time. `None` means we can't tell, which is different from using no CPU.
///
/// Only covers processes in the second scan. For children that exited, see `ChildCpu`.
pub fn process_rates(before: &Scan, after: &Scan) -> HashMap<ProcessId, Option<f64>> {
    let gap = gap(&before.time, &after.time);
    let earlier: HashMap<_, _> = before.processes.iter().map(|p| (p.id, p)).collect();

    let mut rates = HashMap::new();
    for process in &after.processes {
        let used_ns = match earlier.get(&process.id) {
            Some(earlier) => cpu_since(earlier, process),
            None => cpu_if_new(process, &before.time),
        };
        let rate = match gap {
            Gap::Awake { awake_ns } => used_ns.map(|used| used as f64 / awake_ns as f64),
            Gap::Slept { .. } | Gap::Restarted | Gap::UnknownBoot | Gap::Invalid => None,
        };
        rates.insert(process.id, rate);
    }
    rates
}

/// Nanoseconds of CPU a process used since an earlier sample of it.
fn cpu_since(earlier: &ProcessSample, now: &ProcessSample) -> Option<u64> {
    let before = earlier.cpu_ns?;
    let after = now.cpu_ns?;
    // Different macOS calls can count differently, so their numbers can't be subtracted.
    if before.source != after.source {
        return None;
    }
    after.value.checked_sub(before.value)
}

/// Nanoseconds of CPU used by a process that wasn't in the last scan.
///
/// If it started after that scan, everything it has used is new. If it was already running,
/// the scan missed it, and we can't tell how much of its CPU time is new.
fn cpu_if_new(process: &ProcessSample, last_scan: &Timestamp) -> Option<u64> {
    let used = process.cpu_ns?;
    started_after(process, last_scan).then_some(used.value)
}

/// Whether a process started after a scan, rather than being missed by it.
pub(crate) fn started_after(process: &ProcessSample, scan: &Timestamp) -> bool {
    process
        .started_awake_ns
        .is_some_and(|started| started + LISTING_DELAY_NS > scan.awake_ns)
}

/// Works out how busy each core was, from 0.0 to 1.0. Adding them up gives the number of
/// busy cores. `None` if the two readings can't be compared.
pub fn core_usage(before: &[CoreTicks], after: &[CoreTicks], gap: Gap) -> Option<Vec<f64>> {
    let Gap::Awake { awake_ns } = gap else {
        return None;
    };
    if before.len() != after.len() {
        return None;
    }
    let expected_ticks = awake_ns as f64 / 1e9 * TICKS_PER_SECOND;

    let mut usage = Vec::new();
    for (before, after) in before.iter().zip(after) {
        // The counters start over at zero when they fill up, and wrapping_sub allows for that.
        let user = after.user.wrapping_sub(before.user);
        let system = after.system.wrapping_sub(before.system);
        let nice = after.nice.wrapping_sub(before.nice);
        let idle = after.idle.wrapping_sub(before.idle);

        let busy = f64::from(user) + f64::from(system) + f64::from(nice);
        let total = busy + f64::from(idle);
        // A counter that went backward looks like billions of ticks. Real ones stayed within
        // 2% of the clock on a busy Mac, so half to double is plenty of room.
        if total < expected_ticks / 2.0 || total > expected_ticks * 2.0 {
            return None;
        }
        usage.push(busy / total);
    }
    Some(usage)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::process::LedgerState;
    use crate::process::{Reading, Source};
    use std::num::NonZeroU32;
    use std::time::{Duration, SystemTime};

    const SECOND: u64 = 1_000_000_000;

    /// A scan this many seconds after the Mac started, with no sleep.
    fn scan(seconds: u64, processes: &[ProcessSample]) -> Scan {
        Scan {
            time: Timestamp {
                awake_ns: seconds * SECOND,
                total_ns: seconds * SECOND,
                wall: SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000 + seconds),
                boot_id: Some("this boot".to_string()),
            },
            took: Duration::from_millis(5),
            core_count: NonZeroU32::new(8).unwrap(),
            processes: processes.to_vec(),
            exited_during: Vec::new(),
            ledger: LedgerState::default(),
        }
    }

    /// A process that started 10 seconds after the Mac did.
    fn process(pid: i32, cpu_ns: u64) -> ProcessSample {
        ProcessSample {
            id: ProcessId {
                pid,
                started_at_us: 1_800_000_010_000_000,
            },
            started_awake_ns: Some(10 * SECOND),
            parent_pid: 1,
            user_id: 501,
            name: "test".to_string(),
            path: None,
            zombie: false,
            footprint: None,
            cpu_ns: Some(Reading {
                value: cpu_ns,
                source: Source::PidRusage,
            }),
            children_cpu_ns: None,
            scheduling: None,
        }
    }

    /// The rate of the only process in `after`.
    fn rate(before: &Scan, after: &Scan) -> Option<f64> {
        let rates = process_rates(before, after);
        assert_eq!(rates.len(), 1);
        rates[&after.processes[0].id]
    }

    #[test]
    fn rate_is_cpu_time_over_awake_time() {
        let before = scan(100, &[process(1, 5 * SECOND), process(2, 7 * SECOND)]);
        let after = scan(102, &[process(1, 8 * SECOND), process(2, 7 * SECOND)]);

        let rates = process_rates(&before, &after);
        assert_eq!(rates[&process(1, 0).id], Some(1.5));
        // Idle is a real zero, not unavailable.
        assert_eq!(rates[&process(2, 0).id], Some(0.0));
    }

    #[test]
    fn new_process_counts_everything_since_it_started() {
        let mut new = process(1, SECOND);
        new.started_awake_ns = Some(101 * SECOND);
        assert_eq!(rate(&scan(100, &[]), &scan(102, &[new])), Some(0.5));
    }

    #[test]
    fn process_that_started_just_before_a_scan_is_new() {
        let mut new = process(1, SECOND);
        new.started_awake_ns = Some(100 * SECOND - 2_000_000);
        assert_eq!(rate(&scan(100, &[]), &scan(102, &[new])), Some(0.5));
    }

    #[test]
    fn process_a_scan_missed_is_not_new() {
        // It has used an hour of CPU since it started, long before the first scan.
        let missed = process(1, 3_600 * SECOND);
        assert_eq!(rate(&scan(100, &[]), &scan(102, &[missed])), None);

        let mut unknown_start = process(1, SECOND);
        unknown_start.started_awake_ns = None;
        assert_eq!(rate(&scan(100, &[]), &scan(102, &[unknown_start])), None);
    }

    #[test]
    fn missing_reading_only_affects_its_own_process() {
        let mut hidden = process(1, 0);
        hidden.cpu_ns = None;

        let before = scan(100, &[hidden.clone(), process(2, 0)]);
        let after = scan(102, &[process(1, 9 * SECOND), process(2, SECOND)]);
        let rates = process_rates(&before, &after);
        assert_eq!(rates[&process(1, 0).id], None);
        assert_eq!(rates[&process(2, 0).id], Some(0.5));

        let before = scan(100, &[process(1, 0)]);
        assert_eq!(rate(&before, &scan(102, &[hidden])), None);
    }

    #[test]
    fn readings_from_different_sources_are_not_compared() {
        let mut other = process(1, 2 * SECOND);
        other.cpu_ns = Some(Reading {
            value: 2 * SECOND,
            source: Source::Ledger,
        });
        let before = scan(100, &[process(1, SECOND)]);
        assert_eq!(rate(&before, &scan(102, &[other])), None);
    }

    #[test]
    fn counter_going_backward_is_unavailable() {
        let before = scan(100, &[process(1, 5 * SECOND)]);
        let after = scan(102, &[process(1, 4 * SECOND)]);
        assert_eq!(rate(&before, &after), None);
    }

    #[test]
    fn reused_pid_does_not_continue_the_old_counter() {
        let old = process(1, SECOND);
        let mut reused = process(1, 2 * SECOND);
        reused.id.started_at_us += 91_000_000;
        reused.started_awake_ns = Some(101 * SECOND);

        let before = scan(100, &[old]);
        assert_eq!(rate(&before, &scan(102, &[reused])), Some(1.0));
    }

    #[test]
    fn only_a_normal_gap_gives_rates() {
        let before = scan(100, &[process(1, 0)]);
        let after = scan(102, &[process(1, SECOND)]);
        assert_eq!(rate(&before, &after), Some(0.5));

        let mut slept = after.clone();
        slept.time.total_ns += 600 * SECOND;
        assert_eq!(rate(&before, &slept), None);

        let mut restarted = after.clone();
        restarted.time.boot_id = Some("next boot".to_string());
        assert_eq!(rate(&before, &restarted), None);

        let mut unknown_boot = after.clone();
        unknown_boot.time.boot_id = None;
        assert_eq!(rate(&before, &unknown_boot), None);

        assert_eq!(rate(&after, &after), None);

        // Rates come back with the next scan after waking up.
        let mut next = scan(104, &[process(1, 2 * SECOND)]);
        next.time.total_ns += 600 * SECOND;
        assert_eq!(rate(&slept, &next), Some(0.5));
    }

    #[test]
    fn a_new_core_count_does_not_affect_process_rates() {
        let before = scan(100, &[process(1, 0)]);
        let mut after = scan(102, &[process(1, SECOND)]);
        after.core_count = NonZeroU32::new(6).unwrap();
        assert_eq!(rate(&before, &after), Some(0.5));
    }

    const TWO_SECONDS: Gap = Gap::Awake {
        awake_ns: 2 * SECOND,
    };

    fn core(user: u32, system: u32, nice: u32, idle: u32) -> CoreTicks {
        CoreTicks {
            user,
            system,
            nice,
            idle,
        }
    }

    #[test]
    fn measures_each_core_separately() {
        let before = [core(1_000, 500, 10, 9_000), core(0, 0, 0, 0)];
        // The first core was busy for 150 of 200 ticks, the second for none.
        let after = [core(1_100, 540, 20, 9_050), core(0, 0, 0, 200)];
        assert_eq!(
            core_usage(&before, &after, TWO_SECONDS),
            Some(vec![0.75, 0.0])
        );
    }

    #[test]
    fn full_core_counter_starts_over() {
        let before = [core(0, 0, 0, u32::MAX - 49)];
        let after = [core(100, 0, 0, 50)];
        assert_eq!(core_usage(&before, &after, TWO_SECONDS), Some(vec![0.5]));
    }

    #[test]
    fn core_readings_that_do_not_fit_are_unavailable() {
        let before = [core(1_000, 0, 0, 1_000)];
        let normal = [core(1_100, 0, 0, 1_100)];

        let went_backward = [core(999, 0, 0, 1_200)];
        assert_eq!(core_usage(&before, &went_backward, TWO_SECONDS), None);
        assert_eq!(core_usage(&before, &before, TWO_SECONDS), None);

        let extra_core = [normal[0], normal[0]];
        assert_eq!(core_usage(&before, &extra_core, TWO_SECONDS), None);
        assert_eq!(core_usage(&extra_core, &normal, TWO_SECONDS), None);

        let slept = Gap::Slept {
            awake_ns: 2 * SECOND,
            asleep_ns: 600 * SECOND,
        };
        assert_eq!(core_usage(&before, &normal, slept), None);
        assert_eq!(core_usage(&before, &normal, Gap::Restarted), None);
        assert_eq!(core_usage(&before, &normal, Gap::UnknownBoot), None);
        assert_eq!(core_usage(&before, &normal, Gap::Invalid), None);
    }
}
