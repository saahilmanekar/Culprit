//! Checks summaries of real scans against the raw readings.

mod common;

use common::Helper;
use culprit_core::history::History;
use culprit_core::process::{ProcessId, ProcessSample};
use culprit_core::summaries::Summaries;
use culprit_macos::allocation::allocated_size;
use culprit_macos::apps::bundle_id;
use culprit_macos::process::scan;
use std::collections::HashMap;
use std::process::Command;
use std::thread;
use std::time::Duration;

/// Busy about half the time, and keeps starting short children. macOS stops it after 10 s of
/// CPU time, in case the test can't.
const BURSTS: &str = r#"
ulimit -t 10
while :; do
    i=0; while [ $i -lt 20000 ]; do i=$((i+1)); done
    sleep 0.05
done
"#;

#[derive(Debug, Default, PartialEq)]
struct Totals {
    cpu_ns: u64,
    cpu_readings: u32,
    footprints: u64,
    footprint_readings: u32,
    processes: u32,
    peak_footprint: Option<u64>,
}

#[test]
fn a_real_window_matches_the_raw_scans() {
    let helper = Helper::start(Command::new("sh").args(["-c", BURSTS]));
    let helper_pid = helper.child.id() as i32;
    let mut history = History::new(allocated_size, bundle_id);
    let mut summaries = Summaries::new();
    let mut scans = Vec::new();
    let summary = loop {
        let scan = scan().unwrap();
        let added = history.add_scan(scan.clone()).unwrap();
        let summary = summaries.add(&scan, &added.groups, added.usage.as_ref());
        scans.push((scan, added.groups));
        if let Some(summary) = summary {
            break summary;
        }
        thread::sleep(Duration::from_millis(500));
    };

    let mut expected: HashMap<_, Totals> = HashMap::new();
    for pair in scans.windows(2) {
        let [(before, _), (after, groups)] = pair else {
            unreachable!()
        };
        let earlier: HashMap<ProcessId, &ProcessSample> =
            before.processes.iter().map(|p| (p.id, p)).collect();
        let mut footprints: HashMap<_, u64> = HashMap::new();
        for process in &after.processes {
            let group = &groups[&process.id];
            let totals = expected.entry(group).or_default();
            totals.processes += 1;
            let used = match (earlier.get(&process.id), process.cpu_ns) {
                (Some(old), Some(new)) => old.cpu_ns.map(|old| new.value - old.value),
                // Processes can take up to 10 ms to be listed.
                (None, Some(new)) => process
                    .started_awake_ns
                    .filter(|started| started + 10_000_000 > before.time.awake_ns)
                    .map(|_| new.value),
                (_, None) => None,
            };
            totals.cpu_ns += used.unwrap_or(0);
            totals.cpu_readings += u32::from(used.is_some());
            if let Some(footprint) = process.footprint {
                totals.footprints += footprint.value;
                totals.footprint_readings += 1;
                *footprints.entry(group).or_default() += footprint.value;
            }
        }
        for (group, footprint) in footprints {
            let totals = expected.get_mut(group).unwrap();
            totals.peak_footprint = totals.peak_footprint.max(Some(footprint));
        }
    }

    let found: HashMap<_, _> = summary
        .workloads
        .iter()
        .map(|(group, workload)| {
            assert_eq!(
                workload.cpu.readings.expected,
                workload.memory.readings.expected
            );
            let totals = Totals {
                cpu_ns: workload.cpu.ns,
                cpu_readings: workload.cpu.readings.taken,
                footprints: workload.memory.sum,
                footprint_readings: workload.memory.readings.taken,
                processes: workload.cpu.readings.expected,
                peak_footprint: workload.memory.peak,
            };
            (group, totals)
        })
        .collect();
    assert_eq!(found, expected);
    assert_eq!(summary.steps as usize, scans.len() - 1);
    assert!((9_000_000_000..11_000_000_000).contains(&summary.covered_ns()));

    // The helper's own CPU is in there.
    let (last, groups) = scans.last().unwrap();
    let id = last
        .processes
        .iter()
        .find(|p| p.id.pid == helper_pid)
        .unwrap()
        .id;
    let cpu_in = |scan: usize| {
        let processes = &scans[scan].0.processes;
        processes
            .iter()
            .find(|p| p.id == id)
            .unwrap()
            .cpu_ns
            .unwrap()
            .value
    };
    let used = cpu_in(scans.len() - 1) - cpu_in(0);
    println!(
        "{} workloads from {} processes; the helper used {:.2} s of its workload's {:.2} s",
        summary.workloads.len(),
        last.processes.len(),
        used as f64 / 1e9,
        summary.workloads[&groups[&id]].cpu.ns as f64 / 1e9
    );
    assert!(used > 500_000_000);
    assert!(summary.workloads[&groups[&id]].cpu.ns >= used);
}
