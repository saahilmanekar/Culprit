//! Checks summaries of real scans against the raw readings.

mod common;

use common::Helper;
use culprit_core::groups::Group;
use culprit_core::history::History;
use culprit_core::process::{ProcessId, ProcessSample};
use culprit_core::summaries::{MacUse, Workload};
use culprit_core::system::{CoreTicks, SystemSample};
use culprit_macos::allocation::allocated_size;
use culprit_macos::apps::bundle_id;
use culprit_macos::process::scan;
use culprit_macos::system;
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

fn totals(workload: &Workload) -> Totals {
    let (cpu, memory) = (&workload.cpu, &workload.memory);
    assert_eq!(cpu.readings.expected, memory.readings.expected);
    Totals {
        cpu_ns: cpu.ns,
        cpu_readings: cpu.readings.taken,
        footprints: memory.sum,
        footprint_readings: memory.readings.taken,
        processes: cpu.readings.expected,
        peak_footprint: memory.peak,
    }
}

/// Compares the whole Mac's row with what changed from the first sample to the last.
fn check_mac(mac: &MacUse, samples: &[SystemSample]) {
    let (first, last) = (&samples[0], samples.last().unwrap());
    let took = last.time.awake_ns - first.time.awake_ns;
    assert_eq!(mac.samples as usize, samples.len() - 1);
    assert_eq!(mac.start_awake_ns, Some(first.time.awake_ns));
    assert_eq!(mac.end_awake_ns, Some(last.time.awake_ns));
    assert_eq!((mac.cpu_measured_ns, mac.memory_measured_ns), (took, took));

    // Ticks are 10 ms, and the clocks aren't read at exactly the same moment.
    let busy = |sample: &SystemSample| -> f64 {
        let busy = |core: &CoreTicks| f64::from(core.user + core.system + core.nice);
        sample.cores.as_ref().unwrap().iter().map(busy).sum()
    };
    let expected = (busy(last) - busy(first)) / 100.0;
    let counted = mac.cpu_ns as f64 / 1e9;
    println!("the Mac was busy for {counted:.2} core-seconds, or {expected:.2} by its counters");
    assert!((counted - expected).abs() < 0.1 + expected * 0.03);

    let (old, new) = (first.memory.unwrap(), last.memory.unwrap());
    let page_size = old.page_size;
    let moved = |old: u64, new: u64| (new - old) * page_size;
    let (old, new) = (old.counters, new.counters);
    assert_eq!(mac.swapped_in, moved(old.swap_ins, new.swap_ins));
    assert_eq!(mac.swapped_out, moved(old.swap_outs, new.swap_outs));
    assert_eq!(mac.compressed, moved(old.compressions, new.compressions));
    assert_eq!(
        mac.decompressed,
        moved(old.decompressions, new.decompressions)
    );
    assert_eq!(mac.swap_used, last.swap_used);
    assert_eq!(
        mac.worst_pressure,
        samples[1..].iter().filter_map(|s| s.pressure).max()
    );
}

#[test]
fn a_real_window_matches_the_raw_scans() {
    let helper = Helper::start(Command::new("sh").args(["-c", BURSTS]));
    let helper_pid = helper.child.id() as i32;
    let mut history = History::new(allocated_size, bundle_id);
    let (mut scans, mut samples) = (Vec::new(), Vec::new());
    let summary = loop {
        let sample = system::read().unwrap();
        history.add_system_sample(sample.clone()).unwrap();
        samples.push(sample);
        let scan = scan().unwrap();
        let added = history.add_scan(scan.clone()).unwrap();
        scans.push((scan, added.groups));
        if let Some(summary) = added.summary {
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

    // Normal use stays far below the row limits.
    assert_eq!(summary.rest, None);
    let before = expected.len();
    for (group, workload) in &summary.workloads {
        assert_eq!(expected.remove(group).as_ref(), Some(&totals(workload)));
    }
    // Everything that didn't get a row of its own has to be in one of these two.
    let (mut small, mut unmeasured) = (Totals::default(), Totals::default());
    for (group, totals) in expected {
        assert!(matches!(group, Group::Single(_)), "{group:?} is missing");
        let into = if totals.cpu_readings + totals.footprint_readings == 0 {
            &mut unmeasured
        } else {
            &mut small
        };
        into.cpu_ns += totals.cpu_ns;
        into.cpu_readings += totals.cpu_readings;
        into.footprints += totals.footprints;
        into.footprint_readings += totals.footprint_readings;
        into.processes += totals.processes;
    }
    for (row, expected) in [(&summary.other, small), (&summary.unmeasured, unmeasured)] {
        let row = row.as_ref().map(totals).unwrap_or_default();
        // Their peak has its own tests.
        assert_eq!(
            Totals {
                peak_footprint: None,
                ..row
            },
            expected
        );
    }
    let after = summary.workloads.len()
        + usize::from(summary.other.is_some())
        + usize::from(summary.unmeasured.is_some());
    println!("{before} rows before putting processes together, {after} after");
    check_mac(&summary.mac, &samples);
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
