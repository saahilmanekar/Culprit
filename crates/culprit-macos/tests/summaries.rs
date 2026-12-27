//! Checks summaries of real scans against the raw readings.

mod common;

use common::{Helper, as_stored};
use culprit_core::groups::{AppId, Group, ProcessGroups};
use culprit_core::history::{Added, History};
use culprit_core::process::{ProcessId, ProcessSample, Scan};
use culprit_core::store::{SavedKind, Store};
use culprit_core::summaries::{Finished, MacUse, Summaries, Summary, Workload};
use culprit_core::system::{CoreTicks, SystemSample};
use culprit_macos::allocation::allocated_size;
use culprit_macos::apps::bundle_id;
use culprit_macos::process::scan;
use culprit_macos::system;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant, SystemTime};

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

/// Adds up every workload again from the raw readings, from the first scan to the last.
fn raw_totals(scans: &[(Scan, ProcessGroups)]) -> HashMap<&Group, Totals> {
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
    expected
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

    let mut expected = raw_totals(&scans);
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
    check_saved(&summary, &scans);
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

/// Saves it, closes the database, and compares everything with what comes back.
fn check_saved(summary: &Summary, scans: &[(Scan, ProcessGroups)]) {
    let folder = std::env::temp_dir().join(format!("culprit-real-window-{}", std::process::id()));
    let _ = fs::remove_dir_all(&folder);
    let path = folder.join("culprit.sqlite");
    // SAFETY: it only returns a number.
    let user_id = unsafe { libc::getuid() };
    let mut store = Store::open(&path, user_id).unwrap();
    store.save(std::slice::from_ref(summary), &[]).unwrap();
    store.close().unwrap();
    let bytes = fs::read(&path).unwrap();
    let store = Store::open(&path, user_id).unwrap();
    let [mut saved] = store
        .windows(SystemTime::UNIX_EPOCH..SystemTime::now())
        .unwrap()
        .try_into()
        .unwrap();
    store.close().unwrap();
    fs::remove_dir_all(&folder).unwrap();

    let mut workloads = std::mem::take(&mut saved.workloads);
    let count = workloads.len();
    for (group, workload) in &summary.workloads {
        let (kind, name, process) = match group {
            Group::Session(session) => (
                SavedKind::Session,
                Some(session.agent.name()),
                Some(session.root),
            ),
            Group::App(AppId::Bundle(id)) => (SavedKind::App, Some(&**id), None),
            Group::App(AppId::Folder(path)) => {
                (SavedKind::AppFolder, path.rsplit('/').next(), None)
            }
            Group::System => (SavedKind::System, None, None),
            Group::Single(id) => {
                let name = summary.names.get(id).map(|name| name.as_str());
                (SavedKind::Process, name, Some(*id))
            }
        };
        let who = workloads.iter().find_map(|(who, saved)| {
            let same = who.kind == kind && who.name.as_deref() == name && who.process == process;
            (same && saved == workload).then(|| who.clone())
        });
        let who = who.unwrap_or_else(|| panic!("{group:?} didn't come back"));
        workloads.remove(&who);
    }
    assert!(workloads.is_empty());
    let without_workloads = Summary {
        workloads: HashMap::new(),
        names: HashMap::new(),
        ..summary.clone()
    };
    assert_eq!(format!("{saved:?}"), format!("{without_workloads:?}"));

    // No folder of any program that ran is in the file.
    let has = |text: &str| bytes.windows(text.len()).any(|b| b == text.as_bytes());
    let paths = scans.iter().flat_map(|(scan, _)| &scan.processes);
    let folders: HashSet<_> = paths
        .filter_map(|process| process.path.as_deref()?.rsplit_once('/'))
        .map(|(folder, _)| folder)
        .filter(|folder| folder.len() > 1)
        .collect();
    assert!(folders.len() > 10);
    for folder in &folders {
        assert!(!has(folder), "{folder} was saved");
    }
    assert!(!has("/Users/"));
    println!(
        "{count} workloads came back the same, and none of {} folders is in the {} KB file",
        folders.len(),
        bytes.len() / 1000
    );
}

/// Checks a minute against the raw scans it covers.
fn check_minute(minute: &Summary, live: &[(Scan, Added)]) {
    let position = |time: u64| {
        let found = live.iter().position(|(scan, _)| scan.time.awake_ns == time);
        found.unwrap()
    };
    let inside = position(minute.start.awake_ns)..=position(minute.end.awake_ns);
    let scans: Vec<_> = live[inside]
        .iter()
        .map(|(scan, added)| (scan.clone(), added.groups.clone()))
        .collect();
    assert_eq!(minute.steps as usize, scans.len() - 1);
    let raw = raw_totals(&scans);

    // Nothing may be lost or counted twice, whatever row it's in.
    let add = |sum: Totals, row: &Totals| Totals {
        cpu_ns: sum.cpu_ns + row.cpu_ns,
        cpu_readings: sum.cpu_readings + row.cpu_readings,
        footprints: sum.footprints + row.footprints,
        footprint_readings: sum.footprint_readings + row.footprint_readings,
        processes: sum.processes + row.processes,
        // These don't add up.
        peak_footprint: None,
    };
    let rest = minute.rest.iter().map(|rest| &rest.totals);
    let together = minute.other.iter().chain(&minute.unmeasured).chain(rest);
    let rows = minute.workloads.values().chain(together).map(totals);
    let everything = raw.values().fold(Totals::default(), add);
    assert_eq!(
        rows.fold(Totals::default(), |sum, row| add(sum, &row)),
        everything
    );

    // Single processes can be in `other` for some of the windows, but these can't be.
    if minute.rest.is_none() {
        for (group, expected) in &raw {
            if !matches!(group, Group::Single(_)) {
                assert_eq!(&totals(&minute.workloads[*group]), expected, "{group:?}");
            }
        }
    }
}

/// Replays what's still in the ring. Everything has to be the same as live, and so do the
/// minutes from the first one that's still complete. Returns how many scans and minutes that was.
fn check_replay(history: &History, live: &[(Scan, Added)]) -> (usize, usize) {
    let stored = history.ring().scans().map(Result::unwrap);
    let stored: Vec<_> = stored.map(|stored| (stored.scan, stored.groups)).collect();
    let replayed: Vec<_> = history.ring().replay().map(Result::unwrap).collect();
    let live = &live[live.len() - stored.len()..];
    for (replayed, (scan, added)) in replayed.iter().zip(&live[1..]) {
        assert_eq!(
            (&replayed.scan, &replayed.groups),
            (&as_stored(scan.clone()), &added.groups)
        );
        assert_eq!(Some(&replayed.usage), added.usage.as_ref());
    }
    assert_eq!(replayed.len(), live.len() - 1);

    let mut samples = history.ring().system_samples().peekable();
    let first_sample = samples.peek().unwrap().time.awake_ns;
    let minutes = live.iter().filter_map(|(_, added)| added.minute.as_ref());
    // A sample from before it has to be there too, because the first one inside is compared
    // with that.
    let whole =
        |minute: &&Summary| minute.start.awake_ns >= stored[0].0.time.awake_ns.max(first_sample);
    let expected: Vec<_> = minutes.filter(whole).collect();
    let Some(first) = expected.first() else {
        return (replayed.len(), 0);
    };

    let is_start = |(scan, _): &(Scan, _)| scan.time == first.start;
    let start = stored.iter().position(is_start).unwrap();
    let mut summaries = Summaries::new();
    let mut add_samples = |summaries: &mut Summaries, scan: &Scan| {
        let time = scan.time.awake_ns;
        while let Some(sample) = samples.next_if(|sample| sample.time.awake_ns <= time) {
            summaries.add_system_sample(sample.clone());
        }
    };
    let (scan, groups) = &stored[start];
    add_samples(&mut summaries, scan);
    assert_eq!(summaries.add_scan(scan, groups, None), Finished::default());
    let mut again = Vec::new();
    for r in &replayed[start..] {
        add_samples(&mut summaries, &r.scan);
        again.extend(
            summaries
                .add_scan(&r.scan, &r.groups, Some(&r.usage))
                .minute,
        );
    }
    assert!(again.iter().eq(expected.iter().copied()));
    (replayed.len(), again.len())
}

/// Follows the real schedule, for longer than the ring can hold. Build it with `--release`, or
/// the checks can delay the scans.
#[test]
#[ignore = "takes 12 minutes"]
fn real_minutes_match_the_raw_scans_and_replay() {
    let _helper = Helper::start(Command::new("sh").args(["-c", BURSTS]));
    let mut history = History::new(allocated_size, bundle_id);
    let mut live: Vec<(Scan, Added)> = Vec::new();
    let (mut skipped, mut failed, mut minutes, mut compared) = (0, 0, 0, 0);
    let start = Instant::now();
    for second in 0..=12 * 60 + 10 {
        let due = start + Duration::from_secs(second);
        thread::sleep(due.saturating_duration_since(Instant::now()));
        if due.elapsed() > Duration::from_secs(1) {
            if second % 2 == 0 {
                history.add_skipped(&culprit_macos::clock::now().unwrap());
                skipped += 1;
            }
            continue;
        }
        if let Some(sample) = system::read() {
            history.add_system_sample(sample).unwrap();
        }
        if second % 2 != 0 {
            continue;
        }
        let Ok(scan) = scan() else {
            history.add_failed(None);
            failed += 1;
            continue;
        };
        let added = history.add_scan(scan.clone()).unwrap();
        let minute = added.minute.clone();
        live.push((scan, added));
        let Some(minute) = minute else {
            continue;
        };
        check_minute(&minute, &live);
        let (scans, same) = check_replay(&history, &live);
        minutes += 1;
        compared += same;
        let own_row_in_some = minute.workloads.values();
        let own_row_in_some = own_row_in_some.filter(|row| row.windows < minute.windows);
        println!(
            "minute {minutes}: {} windows over {:.1} s, {} rows ({} not in every window), rest: \
             {}; {scans} scans and {same} minutes replayed the same; ring {:.2} MB, summaries \
             {:.3} MB",
            minute.windows,
            minute.covered_ns() as f64 / 1e9,
            minute.workloads.len()
                + usize::from(minute.other.is_some())
                + usize::from(minute.unmeasured.is_some()),
            own_row_in_some.count(),
            minute.rest.is_some(),
            history.ring().retained_bytes() as f64 / 1e6,
            history.summaries().retained_bytes(allocated_size) as f64 / 1e6,
        );
    }
    let dropped = live.len() - history.ring().scans().count();
    let processes = live.iter().map(|(scan, _)| scan.processes.len());
    println!(
        "{} scans of {} to {} processes, {skipped} skipped, {failed} failed, {dropped} dropped",
        live.len(),
        processes.clone().min().unwrap(),
        processes.max().unwrap()
    );
    assert!(minutes >= 11 && compared > minutes && dropped > 0);
}
