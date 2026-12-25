//! Compares found CPU with what simulated processes really used. The real-Mac version is in
//! culprit-macos/tests/child_cpu.rs.

mod common;

use common::{MS, Trouble, World};
use culprit_core::child_cpu::{ChildCpu, FoundCpu};
use culprit_core::process::{ProcessId, Scan};
use std::collections::HashMap;

const RUNS: u64 = 50;
/// Adds up the CPU of processes we saw running.
#[derive(Default)]
struct OwnCpu {
    total_ns: u64,
    last_scan_ns: Option<u64>,
    last_seen: HashMap<ProcessId, Option<u64>>,
}

impl OwnCpu {
    fn update(&mut self, scan: &Scan) {
        let mut seen = HashMap::new();
        for process in &scan.processes {
            let now = process.cpu_ns.map(|reading| reading.value);
            let is_new =
                self.last_scan_ns < process.started_awake_ns && self.last_scan_ns.is_some();
            let before = match self.last_seen.get(&process.id) {
                Some(before) => *before,
                None => is_new.then_some(0),
            };
            if let (Some(before), Some(now)) = (before, now) {
                self.total_ns += now - before;
            }
            seen.insert(process.id, now);
        }
        self.last_seen = seen;
        self.last_scan_ns = Some(scan.time.awake_ns);
    }
}

#[derive(Default)]
struct Results {
    real_ns: u64,
    counted_ns: u64,
    exact_runs: u64,
    /// Runs that counted more CPU than was used.
    too_much: u64,
    /// Runs with found CPU that's older than its time window.
    wrong_window: u64,
    set_aside: u64,
}

/// Runs many random families, and compares what we counted with what was really used.
fn simulate(name: &str, trouble: Trouble) -> Results {
    let mut results = Results::default();
    for seed in 0..RUNS {
        let mut world = World::new(seed, trouble);
        let mut tracker = ChildCpu::new();
        let mut own = OwnCpu::default();
        let mut found_ns = 0;
        let mut too_much = false;
        let mut wrong_window = false;
        let first = world.scan();
        own.update(&first);
        tracker.update(&first);

        for number in 0..50 {
            if number == 40 {
                // Stop the trouble and let every process but the root exit, so nothing is
                // still on its way when we compare totals.
                world.winding_down = true;
                world.trouble = Trouble {
                    orphan: trouble.orphan,
                    ..Trouble::default()
                };
            }
            for _ in 0..[20, 20, 20, 100][world.random.below(4) as usize] {
                world.step();
            }
            world.frozen = number == 49;
            if world.random.chance(world.trouble.sleep) {
                world.asleep_ns += 600_000 * MS;
            }
            if world.random.chance(world.trouble.skipped_scan) {
                continue;
            }

            let scan = world.scan();
            own.update(&scan);
            for found in tracker.update(&scan).into_values().flatten() {
                match found {
                    FoundCpu::SetAside { .. } => results.set_aside += 1,
                    FoundCpu::Credited { ns, since_awake_ns } => {
                        found_ns += ns;
                        let possible = world.used_by_now() - world.used_before(since_awake_ns);
                        wrong_window |= ns > possible;
                    }
                }
            }
            too_much |= own.total_ns + found_ns > world.used_by_now();
        }

        let counted_ns = own.total_ns + found_ns;
        results.real_ns += world.used_by_now();
        results.counted_ns += counted_ns;
        results.exact_runs += u64::from(counted_ns == world.used_by_now());
        results.too_much += u64::from(too_much);
        results.wrong_window += u64::from(wrong_window);
    }
    let percent = 100.0 * results.counted_ns as f64 / results.real_ns as f64;
    println!(
        "{name}: counted {percent:.1}%, exact in {} of {RUNS} runs, too much in {}, set aside \
         {} times",
        results.exact_runs, results.too_much, results.set_aside
    );
    results
}

#[test]
fn normal_runs_are_exact() {
    let skipped_scans = Trouble {
        skipped_scan: 30,
        ..Trouble::default()
    };
    let sleep = Trouble {
        sleep: 20,
        ..Trouble::default()
    };
    for (name, trouble) in [
        ("normal", Trouble::default()),
        ("skipped scans", skipped_scans),
        ("sleep", sleep),
    ] {
        let results = simulate(name, trouble);
        assert_eq!(results.exact_runs, RUNS, "{name}");
        assert_eq!(results.too_much, 0, "{name}");
        assert_eq!(results.wrong_window, 0, "{name}");
        assert_eq!(results.set_aside, 0, "{name}");
    }
}

#[test]
fn trouble_never_makes_us_count_too_much() {
    let orphans = Trouble {
        orphan: true,
        ..Trouble::default()
    };
    let unreadable = Trouble {
        unreadable_child: 6,
        ..Trouble::default()
    };
    let failed = Trouble {
        failed_reading: 10,
        ..Trouble::default()
    };
    let everything = Trouble {
        skipped_scan: 20,
        sleep: 10,
        orphan: true,
        unreadable_child: 6,
        failed_reading: 5,
        missed_process: 0,
    };
    for (name, trouble) in [
        ("orphans", orphans),
        ("unreadable children", unreadable),
        ("failed readings", failed),
        ("everything", everything),
    ] {
        let results = simulate(name, trouble);
        assert_eq!(results.too_much, 0, "{name}");
        assert_eq!(results.wrong_window, 0, "{name}");
        assert!(results.set_aside > 0, "{name}");
    }
}

/// A known limit: if a scan misses a process that's still running, we can count too much. That
/// never happened in 118,410 real scans, so here it's only kept rare.
#[test]
fn missing_a_running_process_is_rarely_wrong() {
    let missed = Trouble {
        missed_process: 5,
        ..Trouble::default()
    };
    let results = simulate("missed processes", missed);
    assert!(results.too_much <= RUNS / 20);
    assert!(results.wrong_window <= RUNS / 20);
}
