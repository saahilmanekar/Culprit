//! Measures a real family of processes on the real Mac. The simulated version is in
//! culprit-core/tests/child_cpu_simulation.rs.

mod common;

use common::Helper;
use culprit_core::child_cpu::{ChildCpu, FoundCpu};
use culprit_core::cpu::process_rates;
use culprit_core::lineage::ProcessTree;
use culprit_core::process::Scan;
use culprit_macos::process::scan;
use std::collections::HashSet;
use std::process::{self, Command};
use std::time::Duration;
use std::{mem, thread};

/// Three generations below the first shell: ones we'll see running, ones too short to see,
/// and a parent that exits right after its children.
const FAMILY: &str = r#"
burn() { i=0; while [ $i -lt $1 ]; do i=$((i+1)); done; }
(
    (burn 200000) &
    (burn 100000; (burn 100000)) &
    wait
    burn 50000
)
n=0; while [ $n -lt 100 ]; do /usr/bin/true; n=$((n+1)); done
(burn 100000; (burn 100000; (burn 50000)))
"#;

/// Collects a child if it has finished, and returns the CPU seconds macOS says it and its children used.
fn collect(pid: i32) -> Option<f64> {
    // SAFETY: `rusage` only holds numbers, so all zeros is a valid value.
    let mut usage: libc::rusage = unsafe { mem::zeroed() };
    // SAFETY: macOS writes the usage into `usage`, which outlives the call.
    let result = unsafe { libc::wait4(pid, &mut 0, libc::WNOHANG, &mut usage) };
    let seconds = |time: libc::timeval| time.tv_sec as f64 + time.tv_usec as f64 / 1e6;
    (result == pid).then(|| seconds(usage.ru_utime) + seconds(usage.ru_stime))
}

#[test]
fn family_total_matches_macos() {
    let us = process::id() as i32;
    let cores = thread::available_parallelism().unwrap().get();
    let mut tracker = ChildCpu::new(cores);
    // If anything exits during the very first scan, the tracker doesn't trust the second one,
    // so do both before starting the family.
    tracker.update(&scan().unwrap());
    let mut last: Scan = scan().unwrap();
    tracker.update(&last);

    let mut family = Some(Helper::start(Command::new("sh").args(["-c", FAMILY])));
    let mut running = 0.0;
    let mut found = 0.0;
    let mut seen = HashSet::new();
    let mut expected = None;
    // Two more scans after the family is gone, in case the last one couldn't settle.
    let mut scans_left = 2;
    while scans_left > 0 {
        thread::sleep(Duration::from_millis(100));
        if let Some(helper) = &family {
            expected = collect(helper.child.id() as i32);
            if expected.is_some() {
                // It's finished and collected, so there's nothing left to stop.
                mem::forget(family.take());
            }
        } else {
            scans_left -= 1;
        }

        let now = scan().unwrap();
        let seconds = (now.time.awake_ns - last.time.awake_ns) as f64 / 1e9;
        let rates = process_rates(&last, &now);
        let found_now = tracker.update(&now);
        let tree = ProcessTree::new(now.processes.clone());
        for process in &now.processes {
            let ancestors = tree.ancestors_of(process);
            if ancestors.iter().any(|ancestor| ancestor.id.pid == us) {
                seen.insert(process.id);
                running += rates[&process.id].unwrap() * seconds;
            } else if process.id.pid != us {
                continue;
            }
            match found_now[&process.id] {
                Some(FoundCpu::Credited { ns, .. }) => found += ns as f64 / 1e9,
                Some(other) => panic!("nothing here should be uncertain, but got {other:?}"),
                None => {}
            }
        }
        last = now;
    }

    let expected = expected.unwrap();
    let counted = running + found;
    println!(
        "macOS says {expected:.3} s. We counted {counted:.3} s: {running:.3} s from {} \
         processes while they ran, and {found:.3} s after they exited",
        seen.len()
    );
    assert!(seen.len() >= 5, "only saw {} processes", seen.len());
    assert!(found > 0.0, "some children were too short to see");
    assert!(
        (counted - expected).abs() < 0.01 + expected * 0.01,
        "counted {counted:.3} s, but macOS says {expected:.3} s"
    );
}
