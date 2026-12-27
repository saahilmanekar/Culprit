//! Checks the number macOS gives for waiting against a stopwatch, on the real Mac.

mod common;

use common::Helper;
use culprit_core::contention::Contention;
use culprit_core::history::History;
use culprit_core::process::{ProcessSample, Scan};
use culprit_macos::allocation::allocated_size;
use culprit_macos::apps::bundle_id;
use culprit_macos::process::scan;
use std::process::{Command, Stdio};
use std::time::Duration;
use std::{env, thread};

fn find(scan: &Scan, pid: u32) -> &ProcessSample {
    let mut processes = scan.processes.iter();
    processes.find(|p| p.id.pid == pid as i32).unwrap()
}

/// Programs that never stop, twice as many as there are cores, and what they did for 2 s.
struct Crowd {
    before: Scan,
    after: Scan,
    size: u32,
    cpu_ns: f64,
    low_priority_ns: f64,
}

impl Crowd {
    /// One thread that never stops wants exactly one core, however busy the Mac is. With twice as
    /// many of them as cores, they can only get about half of that.
    fn measure(start: fn() -> Helper) -> Self {
        let cores = scan().unwrap().core_count.get();
        let helpers: Vec<_> = (0..2 * cores).map(|_| start()).collect();
        thread::sleep(Duration::from_millis(300));
        let mut before = scan().unwrap();
        thread::sleep(Duration::from_millis(2_000));
        let mut after = scan().unwrap();
        let pids: Vec<_> = helpers.iter().map(|helper| helper.child.id()).collect();
        drop(helpers);

        let passed = (after.time.awake_ns - before.time.awake_ns) as f64;
        let (mut runnable, mut cpu_ns, mut low_priority_ns) = (0.0, 0.0, 0.0);
        for pid in &pids {
            let (old, new) = (find(&before, *pid), find(&after, *pid));
            let (old_wait, new_wait) = (old.scheduling.unwrap(), new.scheduling.unwrap());
            runnable += (new_wait.runnable_ns - old_wait.runnable_ns) as f64;
            low_priority_ns += (new_wait.low_priority_ns - old_wait.low_priority_ns) as f64;
            cpu_ns += (new.cpu_ns.unwrap().value - old.cpu_ns.unwrap().value) as f64;
        }
        let wanted = runnable / pids.len() as f64 / passed;
        let slowdown = runnable / cpu_ns;
        println!("each wanted {wanted:.3} cores, and was slowed {slowdown:.2}x");
        assert!((0.9..1.1).contains(&wanted), "{wanted}");
        assert!(slowdown > 1.5, "{slowdown}");

        // Only these and launchd, which is always hidden from us, so the counts below are exact.
        for scan in [&mut before, &mut after] {
            scan.processes
                .retain(|p| p.id.pid == 1 || pids.contains(&(p.id.pid as u32)));
        }
        Self {
            before,
            after,
            size: pids.len() as u32,
            cpu_ns,
            low_priority_ns,
        }
    }

    fn contention(self) -> Contention {
        let mut history = History::new(allocated_size, bundle_id);
        history.add_scan(self.before).unwrap();
        let usage = history.add_scan(self.after).unwrap().usage.unwrap();
        let contention = usage.contention.unwrap();
        println!("{contention:?}");
        assert_eq!((contention.unavailable, contention.invalid), (1, 0));
        contention
    }
}

// One after the other, because each needs the whole Mac.
#[test]
fn waiting_counts_unless_it_is_at_low_priority() {
    let mut normal = Crowd::measure(Helper::busy);
    if env::var_os("CI").is_some() {
        // GitHub starts everything at low priority, and there's no way out of that. The time they
        // ran and waited is still real, so only the priority is made up here.
        for scan in [&mut normal.before, &mut normal.after] {
            for scheduling in scan.processes.iter_mut().flat_map(|p| &mut p.scheduling) {
                scheduling.low_priority_ns = 0;
            }
        }
    } else {
        assert_eq!(normal.low_priority_ns, 0.0, "run this at normal priority");
    }
    let (size, cpu_ns) = (normal.size, normal.cpu_ns);
    let contention = normal.contention();
    assert_eq!((contention.counted, contention.low_priority), (size, 0));
    assert_eq!(contention.cpu_ns as f64, cpu_ns);
    assert!(contention.slowdown().unwrap() > 1.5);
    assert_eq!(contention.is_contended(Some(1.0)), Some(true));

    // These wait just as much, but macOS makes them, so none of it may count.
    let low = Crowd::measure(|| {
        Helper::start(
            Command::new("taskpolicy")
                .args(["-c", "utility", "sh", "-c", "ulimit -t 10; exec yes"])
                .stdout(Stdio::null()),
        )
    });
    assert!(low.low_priority_ns > 0.99 * low.cpu_ns);
    let size = low.size;
    let contention = low.contention();
    assert_eq!((contention.counted, contention.low_priority), (0, size));
    assert_eq!((contention.cpu_ns, contention.runnable_ns), (0, 0));
    assert_eq!(contention.slowdown(), None);
}
