//! Checks the number macOS gives for waiting against a stopwatch, on the real Mac.

mod common;

use common::Helper;
use culprit_core::history::History;
use culprit_core::process::{ProcessSample, Scan};
use culprit_macos::allocation::allocated_size;
use culprit_macos::apps::bundle_id;
use culprit_macos::process::scan;
use std::thread;
use std::time::Duration;

fn find(scan: &Scan, pid: u32) -> &ProcessSample {
    let mut processes = scan.processes.iter();
    processes.find(|p| p.id.pid == pid as i32).unwrap()
}

/// One thread that never stops wants exactly one core, however busy the Mac is. With twice as
/// many of them as cores, they can only get about half of that.
#[test]
fn runnable_time_matches_the_clock_and_shows_waiting() {
    let cores = scan().unwrap().core_count.get();
    let helpers: Vec<_> = (0..2 * cores).map(|_| Helper::busy()).collect();
    thread::sleep(Duration::from_millis(300));
    let before = scan().unwrap();
    thread::sleep(Duration::from_millis(2_000));
    let after = scan().unwrap();
    let pids: Vec<_> = helpers.iter().map(|helper| helper.child.id()).collect();
    drop(helpers);

    let passed = (after.time.awake_ns - before.time.awake_ns) as f64;
    let (mut runnable, mut cpu) = (0.0, 0.0);
    for pid in &pids {
        let (old, new) = (find(&before, *pid), find(&after, *pid));
        let (old_wait, new_wait) = (old.scheduling.unwrap(), new.scheduling.unwrap());
        runnable += (new_wait.runnable_ns - old_wait.runnable_ns) as f64;
        cpu += (new.cpu_ns.unwrap().value - old.cpu_ns.unwrap().value) as f64;
    }
    let wanted = runnable / pids.len() as f64 / passed;
    println!(
        "each wanted {wanted:.3} cores, and was slowed {:.2}x",
        runnable / cpu
    );
    assert!((0.9..1.1).contains(&wanted), "{wanted}");

    let mut history = History::new(allocated_size, bundle_id);
    history.add_scan(before).unwrap();
    let usage = history.add_scan(after).unwrap().usage.unwrap();
    let contention = usage.contention.unwrap();
    println!("{contention:?}");
    assert!(contention.counted >= pids.len() as u32);
    assert!(contention.slowdown().unwrap() > 1.5);
    assert_eq!(contention.invalid, 0);
    // launchd and other root processes are always hidden from us.
    assert!(contention.unavailable > 0);
}
