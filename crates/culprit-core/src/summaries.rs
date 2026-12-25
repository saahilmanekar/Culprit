use crate::child_cpu::FoundCpu;
use crate::clock::{Gap, Timestamp};
use crate::groups::{Group, ProcessGroups};
use crate::heap_size::HeapSize;
use crate::process::{ProcessId, ProcessSample, Scan, Source};
use crate::ring::Missed;
use crate::usage::{Interval, Usage};
use std::collections::{HashMap, HashSet};
use std::num::NonZeroU32;

/// Windows are meant to be 10 s, but scans can be slightly early or late. Waiting for the full
/// 10 s would often add a whole extra scan.
const SHORTEST_FULL_WINDOW_NS: u64 = 9_000_000_000;

/// Adds up what each workload used over windows of about 10 s.
///
/// A window is made of steps. A step is the time between two scans, together with the readings
/// of the second one, so every step and every reading is in one window at most.
#[derive(Debug, Clone, Default)]
pub struct Summaries {
    window: Option<Summary>,
    /// These are from the last scan.
    core_count: Option<NonZeroU32>,
    listed: Vec<Listed>,
}

#[derive(Debug, Clone)]
struct Listed {
    id: ProcessId,
    group: Group,
    zombie: bool,
}

/// What every workload used during one window.
///
/// It keeps amounts and what they were measured over, so windows of different lengths can be
/// combined without averaging averages.
#[derive(Debug, Clone, PartialEq)]
pub struct Summary {
    /// The scan the first step starts from. Its own readings aren't in this window.
    pub start: Timestamp,
    pub end: Timestamp,
    pub steps: u32,
    /// See `Interval::is_continuous`.
    pub continuous_steps: u32,
    /// A burst can hide anywhere inside a step, so a long one says little about its peaks.
    pub longest_step_ns: u64,
    /// Steps whose second scan was slow. See `Scan::is_slow`.
    pub slow_scans: u32,
    pub missed: Missed,
    /// What came right after `end`, if that's why the window ended. Nothing from that interval
    /// is in any window. If the Mac was awake for it, the core count changed.
    pub interrupted_by: Option<Interval>,
    /// Only workloads that were in at least one of the scans.
    pub workloads: HashMap<Group, Workload>,
}

/// What one workload used, going by the processes that the scans listed.
///
/// A scan that doesn't list any of its processes isn't a reading of zero. They probably exited,
/// but the scan could have missed them, so that time is only left out of `listed_ns`.
///
/// A process counts under the workload it has at the end of each step. If it changed during the
/// step, we don't know when, so its earlier CPU is counted there too.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Workload {
    /// The most processes in one scan.
    pub most_processes: u32,
    /// How often a process was gone from the next scan without proof that it exited. Most did
    /// exit, but any that were missed make the amounts here too low. Only counted from the
    /// first scan in the window that lists the workload.
    pub unconfirmed_exits: u32,
    /// Scans that listed at least one of its processes, and how long their steps took.
    pub listed_scans: u32,
    pub listed_ns: u64,
    pub cpu: CpuUse,
    pub memory: MemoryUse,
    pub found_cpu: FoundTotals,
}

/// If any readings are missing, the amount and the peak are the least it could have been.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CpuUse {
    pub ns: u64,
    /// The length of the steps with at least one reading.
    pub measured_ns: u64,
    /// All processes together, in the step where that was highest. It's the average over that
    /// step, so there can have been a higher peak within it.
    pub peak_cores: Option<f64>,
    pub readings: Readings,
}

/// If any readings are missing, the sum and the peak are the least it could have been.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MemoryUse {
    /// Every footprint in every scan added up, in bytes.
    pub sum: u64,
    /// Scans with at least one reading.
    pub measured_scans: u32,
    /// All processes together, in the scan where that was highest.
    pub peak: Option<u64>,
    pub readings: Readings,
}

/// How many readings there should have been, one for each process in each step, and how many
/// we got.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Readings {
    pub taken: u32,
    pub expected: u32,
    /// Each source that was used, once.
    pub sources: Vec<Source>,
}

/// CPU of exited children. Never add these together or to `CpuUse`. See `FoundCpu`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FoundTotals {
    pub credited_ns: u64,
    /// The credited CPU was used after this, which can be before the window. `None` if there
    /// isn't any.
    pub credited_since_awake_ns: Option<u64>,
    /// Not evidence of anything.
    pub set_aside_ns: u64,
    /// How often we couldn't tell yet, once for each process in each step.
    pub unknown: u32,
}

impl Summaries {
    pub fn new() -> Self {
        Self::default()
    }

    /// Takes the next scan that was stored, and returns a summary if it ends a window.
    ///
    /// Without `usage`, the scan is only somewhere to start from.
    pub fn add(
        &mut self,
        scan: &Scan,
        groups: &ProcessGroups,
        usage: Option<&Usage>,
    ) -> Option<Summary> {
        let cores_before = self.core_count.replace(scan.core_count);
        let listed_before = std::mem::replace(&mut self.listed, listed(scan, groups));
        let window = self.window.take();
        let (Some(mut window), Some(usage)) = (window, usage) else {
            self.window = Some(Summary::starting_at(&scan.time));
            return None;
        };

        match usage.interval.gap {
            Gap::Awake { awake_ns } if cores_before == Some(scan.core_count) => {
                window.add_step(awake_ns, scan, groups, usage, &listed_before);
            }
            _ => window.interrupted_by = Some(usage.interval),
        }
        if window.interrupted_by.is_none() && window.covered_ns() < SHORTEST_FULL_WINDOW_NS {
            self.window = Some(window);
            return None;
        }
        self.window = Some(Summary::starting_at(&scan.time));
        (window.steps > 0).then_some(window)
    }

    /// How much memory this keeps, where `allocated_size` is the same as for the ring. App
    /// names are included, even though `Groups` can share them.
    pub fn retained_bytes(&self, allocated_size: fn(usize) -> usize) -> usize {
        let heap_size = HeapSize::new(allocated_size);
        let window = self.window.as_ref();
        let workloads = window.map(|window| &window.workloads);

        let mut seen = HashSet::new();
        let in_window = workloads.into_iter().flat_map(HashMap::keys);
        let text = in_window
            .chain(self.listed.iter().map(|process| &process.group))
            .filter_map(Group::text)
            .filter(|text| seen.insert(text.as_ptr()))
            .map(|text| heap_size.shared_text(text));

        let boot_ids = window.into_iter().flat_map(|w| [&w.start, &w.end]);
        let boot_ids = boot_ids.map(|time| heap_size.text(time.boot_id.as_deref().unwrap_or("")));
        let readings = workloads
            .into_iter()
            .flat_map(HashMap::values)
            .flat_map(|workload| [&workload.cpu.readings, &workload.memory.readings]);
        let sources = readings.map(|r| heap_size.list::<Source>(r.sources.capacity()));

        size_of::<Self>()
            + heap_size.list::<Listed>(self.listed.capacity())
            + heap_size.map::<Group, Workload>(workloads.map_or(0, HashMap::capacity))
            + text.sum::<usize>()
            + boot_ids.sum::<usize>()
            + sources.sum::<usize>()
    }
}

fn listed(scan: &Scan, groups: &ProcessGroups) -> Vec<Listed> {
    let processes = scan.processes.iter().map(|process| Listed {
        id: process.id,
        group: groups[&process.id].clone(),
        zombie: process.zombie,
    });
    processes.collect()
}

impl Summary {
    fn starting_at(time: &Timestamp) -> Self {
        Self {
            start: time.clone(),
            end: time.clone(),
            steps: 0,
            continuous_steps: 0,
            longest_step_ns: 0,
            slow_scans: 0,
            missed: Missed::default(),
            interrupted_by: None,
            workloads: HashMap::new(),
        }
    }

    /// The length of all steps together. The Mac was awake for all of it.
    pub fn covered_ns(&self) -> u64 {
        self.end.awake_ns - self.start.awake_ns
    }

    /// Whether every step was a normal one. If not, don't treat this as strong evidence.
    pub fn is_continuous(&self) -> bool {
        self.continuous_steps == self.steps
    }

    fn add_step(
        &mut self,
        awake_ns: u64,
        scan: &Scan,
        groups: &ProcessGroups,
        usage: &Usage,
        listed_before: &[Listed],
    ) {
        self.end = scan.time.clone();
        self.steps += 1;
        self.continuous_steps += u32::from(usage.interval.is_continuous());
        self.longest_step_ns = self.longest_step_ns.max(awake_ns);
        self.slow_scans += u32::from(scan.is_slow());
        self.missed.add_later(usage.interval.missed);

        let mut members: HashMap<&Group, Vec<&ProcessSample>> = HashMap::new();
        for process in &scan.processes {
            let group = &groups[&process.id];
            members.entry(group).or_default().push(process);
        }
        for (group, processes) in members {
            let workload = self.workloads.entry(group.clone()).or_default();
            workload.add_step(awake_ns, &processes, usage);
        }

        // If its PID is still listed, either it's still there or another process has it now.
        let present = scan.processes.iter().map(|process| process.id);
        let pids: HashSet<_> = present
            .chain(scan.exited_during.iter().copied())
            .map(|id| id.pid)
            .collect();
        for process in listed_before {
            if !process.zombie
                && !pids.contains(&process.id.pid)
                && let Some(workload) = self.workloads.get_mut(&process.group)
            {
                workload.unconfirmed_exits += 1;
            }
        }
    }
}

impl Workload {
    fn add_step(&mut self, awake_ns: u64, processes: &[&ProcessSample], usage: &Usage) {
        self.most_processes = self.most_processes.max(processes.len() as u32);
        self.listed_scans += 1;
        self.listed_ns += awake_ns;

        let (mut cpu_ns, mut footprint) = (None, None);
        for process in processes {
            let cores = usage.average_cores.get(&process.id).copied().flatten();
            let used = cores.map(|cores| (cores * awake_ns as f64).round() as u64);
            let source = process.cpu_ns.map(|reading| reading.source);
            self.cpu.readings.add(used.and(source));
            cpu_ns = add_known(cpu_ns, used);

            let reading = process.footprint;
            self.memory.readings.add(reading.map(|r| r.source));
            footprint = add_known(footprint, reading.map(|r| r.value));

            let found = usage.found_cpu.get(&process.id).copied().flatten();
            self.found_cpu.add(found);
        }

        if let Some(ns) = cpu_ns {
            let cores = ns as f64 / awake_ns as f64;
            self.cpu.ns += ns;
            self.cpu.measured_ns += awake_ns;
            self.cpu.peak_cores = Some(self.cpu.peak_cores.map_or(cores, |peak| peak.max(cores)));
        }
        if let Some(bytes) = footprint {
            self.memory.sum += bytes;
            self.memory.measured_scans += 1;
            self.memory.peak = self.memory.peak.max(Some(bytes));
        }
    }
}

/// Adds up what's known. It only stays `None` if nothing is.
fn add_known(total: Option<u64>, amount: Option<u64>) -> Option<u64> {
    match (total, amount) {
        (Some(total), Some(amount)) => Some(total + amount),
        (total, amount) => total.or(amount),
    }
}

impl CpuUse {
    /// Average cores while it was measured, so longer steps count for more. `None` if it never
    /// was.
    ///
    /// This isn't its share of the whole window: 8 cores for 2 s out of 10 s is still 8 here.
    /// For that, compare `ns` with `Summary::covered_ns`, which only shows what we measured.
    pub fn average_cores(&self) -> Option<f64> {
        (self.measured_ns > 0).then(|| self.ns as f64 / self.measured_ns as f64)
    }
}

impl MemoryUse {
    /// Average bytes over the scans that were measured, not over time. Each scan counts the same,
    /// however long its step was, because one reading doesn't tell us about the time before it.
    /// `None` if none were.
    pub fn average(&self) -> Option<f64> {
        (self.measured_scans > 0).then(|| self.sum as f64 / f64::from(self.measured_scans))
    }
}

impl Readings {
    pub fn is_complete(&self) -> bool {
        self.taken == self.expected
    }

    /// `source` is `None` if there was no reading.
    fn add(&mut self, source: Option<Source>) {
        self.expected += 1;
        let Some(source) = source else {
            return;
        };
        self.taken += 1;
        if !self.sources.contains(&source) {
            self.sources.push(source);
        }
    }
}

impl FoundTotals {
    fn add(&mut self, found: Option<FoundCpu>) {
        match found {
            // Processes without exited children are credited zero every time, which says nothing
            // about when CPU was used.
            Some(FoundCpu::Credited { ns: 0, .. }) => {}
            Some(FoundCpu::Credited { ns, since_awake_ns }) => {
                self.credited_ns += ns;
                let earliest = self.credited_since_awake_ns.unwrap_or(since_awake_ns);
                self.credited_since_awake_ns = Some(earliest.min(since_awake_ns));
            }
            Some(FoundCpu::SetAside { ns }) => self.set_aside_ns += ns,
            None => self.unknown += 1,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::groups::AppId;
    use crate::history::History;
    use crate::process::Reading;
    use std::time::{Duration, SystemTime};

    const SECOND: u64 = 1_000_000_000;
    const GB: u64 = 1_000_000_000;
    const START: u64 = 100;
    const BUILD: &str = "/Applications/Build.app/Contents/MacOS/compiler";

    fn reading(value: u64) -> Option<Reading> {
        Some(Reading {
            value,
            source: Source::PidRusage,
        })
    }

    /// A process that has run since before the first scan.
    fn process(path: &str, pid: i32, cpu_seconds: u64, footprint: u64) -> ProcessSample {
        ProcessSample {
            id: ProcessId {
                pid,
                started_at_us: 1,
            },
            started_awake_ns: Some(SECOND),
            parent_pid: 1,
            user_id: 501,
            name: "test".to_string(),
            path: Some(path.to_string()),
            zombie: false,
            footprint: reading(footprint),
            cpu_ns: reading(cpu_seconds * SECOND),
            children_cpu_ns: reading(0),
        }
    }

    fn started_at(seconds: u64, process: ProcessSample) -> ProcessSample {
        ProcessSample {
            started_awake_ns: Some(seconds * SECOND),
            ..process
        }
    }

    fn unreadable(process: ProcessSample) -> ProcessSample {
        ProcessSample {
            started_awake_ns: None,
            footprint: None,
            cpu_ns: None,
            children_cpu_ns: None,
            ..process
        }
    }

    fn scan(seconds: u64, processes: Vec<ProcessSample>) -> Scan {
        Scan {
            time: Timestamp {
                awake_ns: seconds * SECOND,
                total_ns: seconds * SECOND,
                wall: SystemTime::UNIX_EPOCH + Duration::from_secs(seconds),
                boot_id: Some("this boot".to_string()),
            },
            took: Duration::from_millis(5),
            core_count: NonZeroU32::new(8).unwrap(),
            processes,
            exited_during: Vec::new(),
        }
    }

    fn build() -> Group {
        Group::App(AppId::Bundle("com.build".into()))
    }

    fn single(pid: i32) -> Group {
        Group::Single(ProcessId {
            pid,
            started_at_us: 1,
        })
    }

    struct Live {
        history: History,
        summaries: Summaries,
    }

    impl Live {
        fn new() -> Self {
            let bundle_id = |folder: &str| {
                (folder == "/Applications/Build.app").then(|| "com.build".to_string())
            };
            Self {
                history: History::new(|bytes| bytes, bundle_id),
                summaries: Summaries::new(),
            }
        }

        fn add(&mut self, scan: Scan) -> Option<Summary> {
            let added = self.history.add_scan(scan.clone()).unwrap();
            self.summaries
                .add(&scan, &added.groups, added.usage.as_ref())
        }
    }

    fn summaries(scans: impl IntoIterator<Item = Scan>) -> Vec<Summary> {
        let mut live = Live::new();
        scans.into_iter().filter_map(|s| live.add(s)).collect()
    }

    /// The summary of the only window in these scans, which has to end with the last one.
    fn only_summary(scans: Vec<Scan>) -> Summary {
        let end = scans.last().unwrap().time.clone();
        let [summary] = summaries(scans).try_into().unwrap();
        assert_eq!(summary.end, end);
        summary
    }

    /// Scans 2 s apart, with the same process in each.
    fn quiet(turns: std::ops::Range<u64>) -> Vec<Scan> {
        turns
            .map(|turn| scan(START + 2 * turn, vec![process("/bin/zsh", 7, turn, GB)]))
            .collect()
    }

    #[test]
    fn totals_match_hand_worked_numbers_and_peaks_are_simultaneous() {
        // CPU seconds so far and GB for two compilers, which peak at different times. Together
        // they use 1, 3, 2, 3 and 1 cores, and 2, 4, 2, 4 and 2 GB.
        let first = [(0, 9), (2, 1), (7, 3), (9, 1), (10, 1), (11, 1)];
        let second = [(0, 9), (0, 1), (1, 1), (3, 1), (8, 3), (9, 1)];
        let scans = (0..6).map(|turn| {
            let (a, b) = (first[turn], second[turn]);
            let mut processes = vec![
                process(BUILD, 10, a.0, a.1 * GB),
                process(BUILD, 11, b.0, b.1 * GB),
            ];
            let seconds = START + 2 * turn as u64;
            // Starts during the second step, and is gone before the last scan.
            if (2..5).contains(&turn) {
                let cpu = [1, 2, 2][turn - 2];
                let brief = process("/opt/bin/brief", 12, cpu, GB);
                processes.push(started_at(START + 3, brief));
            }
            scan(seconds, processes)
        });
        let summary = only_summary(scans.collect());

        assert_eq!(summary.start.awake_ns, START * SECOND);
        assert_eq!(summary.covered_ns(), 10 * SECOND);
        assert_eq!((summary.steps, summary.longest_step_ns), (5, 2 * SECOND));
        assert!(summary.is_continuous());
        assert_eq!(summary.interrupted_by, None);
        assert_eq!(summary.workloads.len(), 2);

        let build = &summary.workloads[&build()];
        assert_eq!(build.most_processes, 2);
        assert_eq!(
            (build.cpu.ns, build.cpu.measured_ns),
            (20 * SECOND, 10 * SECOND)
        );
        assert_eq!(build.cpu.average_cores(), Some(2.0));
        assert_eq!(build.cpu.peak_cores, Some(3.0));
        // The 18 GB in the first scan belongs to the window before.
        assert_eq!(
            (build.memory.sum, build.memory.measured_scans),
            (14 * GB, 5)
        );
        assert_eq!(build.memory.average(), Some(2.8e9));
        assert_eq!(build.memory.peak, Some(4 * GB));
        for readings in [&build.cpu.readings, &build.memory.readings] {
            assert_eq!((readings.taken, readings.expected), (10, 10));
            assert_eq!(readings.sources, [Source::PidRusage]);
        }
        assert_eq!(build.unconfirmed_exits, 0);

        // Nothing is claimed about the four seconds in which no scan listed it.
        let brief = &summary.workloads[&single(12)];
        assert_eq!((brief.listed_scans, brief.listed_ns), (3, 6 * SECOND));
        assert_eq!(
            (brief.cpu.ns, brief.cpu.measured_ns),
            (2 * SECOND, 6 * SECOND)
        );
        assert_eq!(brief.cpu.peak_cores, Some(0.5));
        assert_eq!(brief.memory.average(), Some(1e9));
        assert_eq!(brief.unconfirmed_exits, 1);
    }

    #[test]
    fn cpu_is_averaged_over_time_and_memory_over_scans() {
        // One core for 2 s, then a quarter of one for 8 s.
        let summary = only_summary(vec![
            scan(START, vec![process("/bin/zsh", 7, 0, 0)]),
            scan(START + 2, vec![process("/bin/zsh", 7, 2, GB)]),
            scan(START + 10, vec![process("/bin/zsh", 7, 4, 3 * GB)]),
        ]);
        let workload = &summary.workloads[&single(7)];
        assert_eq!(workload.cpu.average_cores(), Some(0.4));
        assert_eq!(workload.cpu.peak_cores, Some(1.0));
        assert_eq!(workload.memory.average(), Some(2e9));
        // It's clear that most of it rests on a single long step.
        assert_eq!(summary.longest_step_ns, 8 * SECOND);
        assert_eq!((summary.steps, summary.continuous_steps), (2, 1));
        assert!(!summary.is_continuous());
    }

    #[test]
    fn unavailable_readings_lower_coverage_and_are_never_zero() {
        let scans = (0..6).map(|turn| {
            let known = process(BUILD, 10, turn, GB);
            let hidden = unreadable(process(BUILD, 11, 0, 0));
            // Its CPU can't be read in the third scan, so there's no rate on either side.
            let mut flaky = process("/bin/zsh", 7, turn, GB);
            if turn == 2 {
                flaky.cpu_ns = None;
            }
            let idle = process("/bin/sleep", 9, 0, 0);
            let secret = unreadable(process("/opt/secret", 8, 0, 0));
            scan(START + 2 * turn, vec![known, hidden, flaky, idle, secret])
        });
        let summary = only_summary(scans.collect());

        let build = &summary.workloads[&build()];
        assert_eq!(build.cpu.average_cores(), Some(0.5));
        for readings in [&build.cpu.readings, &build.memory.readings] {
            assert_eq!((readings.taken, readings.expected), (5, 10));
            assert!(!readings.is_complete());
        }

        let flaky = &summary.workloads[&single(7)];
        assert_eq!(
            (flaky.cpu.ns, flaky.cpu.measured_ns),
            (3 * SECOND, 6 * SECOND)
        );
        assert_eq!(flaky.listed_ns, 10 * SECOND);
        assert_eq!(
            (flaky.cpu.readings.taken, flaky.cpu.readings.expected),
            (3, 5)
        );
        assert!(flaky.memory.readings.is_complete());

        let idle = &summary.workloads[&single(9)];
        assert_eq!(idle.cpu.average_cores(), Some(0.0));
        assert_eq!(idle.cpu.peak_cores, Some(0.0));
        assert_eq!(
            (idle.memory.average(), idle.memory.peak),
            (Some(0.0), Some(0))
        );

        let secret = &summary.workloads[&single(8)];
        assert_eq!(secret.cpu.average_cores(), None);
        assert_eq!(secret.cpu.peak_cores, None);
        assert_eq!((secret.memory.average(), secret.memory.peak), (None, None));
        assert_eq!(
            (secret.cpu.readings.taken, secret.cpu.readings.expected),
            (0, 5)
        );
        assert!(secret.cpu.readings.sources.is_empty());
        assert_eq!(secret.listed_scans, 5);
        assert_eq!(secret.found_cpu.unknown, 5);
    }

    #[test]
    fn every_source_is_kept() {
        let summary = only_summary(
            (0..6)
                .map(|turn| {
                    let mut other = process(BUILD, 11, turn, GB);
                    for reading in [&mut other.cpu_ns, &mut other.footprint] {
                        reading.as_mut().unwrap().source = Source::Test;
                    }
                    scan(START + 2 * turn, vec![process(BUILD, 10, turn, GB), other])
                })
                .collect(),
        );
        let build = &summary.workloads[&build()];
        assert_eq!(
            build.cpu.readings.sources,
            [Source::PidRusage, Source::Test]
        );
        assert_eq!(
            build.memory.readings.sources,
            [Source::PidRusage, Source::Test]
        );
    }

    #[test]
    fn the_three_kinds_of_cpu_stay_apart() {
        let mut live = Live::new();
        let mut results = Vec::new();
        for scan in quiet(0..6) {
            let added = live.history.add_scan(scan.clone()).unwrap();
            results.push((scan, added));
        }
        // What was found in each step.
        let found = [
            Some(FoundCpu::Credited {
                ns: 0,
                since_awake_ns: 1,
            }),
            Some(FoundCpu::Credited {
                ns: 5,
                since_awake_ns: 90,
            }),
            Some(FoundCpu::Credited {
                ns: 7,
                since_awake_ns: 80,
            }),
            Some(FoundCpu::SetAside { ns: 11 }),
            None,
        ];
        let mut summary = None;
        for (turn, (scan, mut added)) in results.into_iter().enumerate() {
            if let Some(usage) = &mut added.usage {
                *usage.found_cpu.values_mut().next().unwrap() = found[turn - 1];
            }
            summary = live
                .summaries
                .add(&scan, &added.groups, added.usage.as_ref());
        }
        let workload = &summary.unwrap().workloads[&single(7)];
        assert_eq!(workload.cpu.ns, 5 * SECOND);
        let expected = FoundTotals {
            credited_ns: 12,
            credited_since_awake_ns: Some(80),
            set_aside_ns: 11,
            unknown: 1,
        };
        assert_eq!(workload.found_cpu, expected);
    }

    #[test]
    fn anything_that_breaks_the_time_ends_the_window() {
        /// What changes, and whether the gap it leaves is the right kind.
        type Break = (fn(&mut Scan), fn(Gap) -> bool);
        let breaks: [Break; 3] = [
            (
                |scan| scan.time.total_ns += 600 * SECOND,
                |gap| matches!(gap, Gap::Slept { .. }),
            ),
            (
                |scan| scan.time.boot_id = None,
                |gap| gap == Gap::UnknownBoot,
            ),
            (
                |scan| scan.core_count = NonZeroU32::new(4).unwrap(),
                |gap| matches!(gap, Gap::Awake { .. }),
            ),
        ];
        for (change, is_expected) in breaks {
            let mut scans = quiet(0..9);
            // The break stays, so only the step from the third to the fourth scan is broken.
            scans[3..].iter_mut().for_each(change);
            let unknown_boot = scans[3].time.boot_id.is_none();
            if unknown_boot {
                // Without it, nothing after could be compared either.
                scans[4..]
                    .iter_mut()
                    .for_each(|s| s.time.boot_id = Some("this boot".to_string()));
            }
            let times: Vec<_> = scans.iter().map(|scan| scan.time.clone()).collect();
            let summaries = summaries(scans);

            let first = &summaries[0];
            assert_eq!((&first.start, &first.end), (&times[0], &times[2]));
            assert!(is_expected(first.interrupted_by.unwrap().gap));
            assert_eq!(first.workloads[&single(7)].cpu.ns, 2 * SECOND);
            assert_eq!(first.workloads[&single(7)].memory.measured_scans, 2);

            // A scan without a boot ID breaks the steps on both sides, and there's nothing in
            // between to summarize.
            if unknown_boot {
                assert_eq!(summaries.len(), 1);
                continue;
            }
            let second = &summaries[1];
            assert_eq!((&second.start, &second.end), (&times[3], &times[8]));
            assert_eq!(second.interrupted_by, None);
            assert_eq!(second.workloads[&single(7)].cpu.ns, 5 * SECOND);
            assert_eq!(second.workloads[&single(7)].memory.measured_scans, 5);
        }
    }

    #[test]
    fn a_restart_ends_the_window() {
        // The ring turns these away, but scans can also come from a recording.
        let mut live = Live::new();
        let mut before = quiet(0..3);
        for scan in before.drain(..) {
            assert_eq!(live.add(scan), None);
        }
        let mut scan = quiet(3..4).remove(0);
        let mut added = live.history.add_scan(scan.clone()).unwrap();
        scan.time.boot_id = Some("next boot".to_string());
        added.usage.as_mut().unwrap().interval.gap = Gap::Restarted;
        let summary = live
            .summaries
            .add(&scan, &added.groups, added.usage.as_ref())
            .unwrap();
        assert_eq!(summary.steps, 2);
        assert_eq!(summary.interrupted_by.unwrap().gap, Gap::Restarted);
    }

    #[test]
    fn slightly_early_scans_still_give_10_s_windows() {
        let mut scans = quiet(0..16);
        for (turn, scan) in scans.iter_mut().enumerate() {
            // Every window opens late and would end just short of 10 s.
            let late = 10_000_000 / (turn as u64 + 1);
            scan.time.awake_ns += late;
            scan.time.total_ns += late;
        }
        let summaries = summaries(scans);
        assert_eq!(summaries.len(), 3);
        for pair in summaries.windows(2) {
            assert_eq!(pair[0].end, pair[1].start);
        }
        for summary in &summaries {
            assert_eq!(summary.steps, 5);
            assert!(summary.covered_ns() < 10 * SECOND);
        }
    }

    #[test]
    fn missed_and_slow_scans_are_marked() {
        let mut live = Live::new();
        let mut scans = quiet(0..6);
        scans[4].took = Duration::from_millis(201);
        let skipped: Vec<_> = [1, 3].map(|turn| scans[turn].time.clone()).into();
        let mut summary = None;
        for (turn, scan) in scans.into_iter().enumerate() {
            match turn {
                1 | 3 => live.history.add_skipped(&scan.time),
                _ => summary = live.add(scan),
            }
            if turn == 3 {
                live.history.add_failed(None);
            }
        }
        let summary = summary.unwrap();
        assert_eq!(summary.covered_ns(), 10 * SECOND);
        assert_eq!((summary.steps, summary.continuous_steps), (3, 1));
        assert_eq!(summary.longest_step_ns, 4 * SECOND);
        assert_eq!(summary.slow_scans, 1);
        assert_eq!((summary.missed.skipped, summary.missed.failed), (2, 1));
        let times = summary.missed.times.unwrap();
        assert_eq!(times.first.awake_ns, skipped[0].awake_ns);
        assert_eq!(times.last.awake_ns, skipped[1].awake_ns);
        // The CPU used meanwhile is still counted once.
        assert_eq!(summary.workloads[&single(7)].cpu.ns, 5 * SECOND);
    }

    #[test]
    fn a_process_counts_under_its_workload_at_the_end_of_each_step() {
        let scans = (0..6).map(|turn| {
            let path = if turn < 3 { "/bin/sh" } else { BUILD };
            scan(START + 2 * turn, vec![process(path, 7, turn * turn, GB)])
        });
        let summary = only_summary(scans.collect());
        let (before, after) = (&summary.workloads[&single(7)], &summary.workloads[&build()]);
        assert_eq!((before.cpu.ns, before.listed_ns), (4 * SECOND, 4 * SECOND));
        // Including all 5 s from the step in which it changed.
        assert_eq!((after.cpu.ns, after.listed_ns), (21 * SECOND, 6 * SECOND));
        assert_eq!(
            (before.memory.measured_scans, after.memory.measured_scans),
            (2, 3)
        );
        // It changed workload, but it never went away.
        assert_eq!((before.unconfirmed_exits, after.unconfirmed_exits), (0, 0));
    }

    #[test]
    fn only_a_process_that_vanished_without_proof_is_an_unconfirmed_exit() {
        let scans = (0..6).map(|turn| {
            let mut processes = vec![process(BUILD, 10, turn, GB)];
            let mut exited_during = Vec::new();
            if turn < 3 {
                let vanished = process(BUILD, 11, turn, GB);
                let mut zombie = process(BUILD, 12, turn, GB);
                zombie.zombie = turn == 2;
                let replaced = process(BUILD, 13, turn, GB);
                let mid_scan = process(BUILD, 14, turn, GB);
                processes.extend([vanished, zombie, replaced, mid_scan]);
            } else {
                let mut new = started_at(START + 5, process(BUILD, 13, 0, GB));
                new.id.started_at_us = 2;
                processes.push(new);
            }
            if turn == 3 {
                exited_during.push(process(BUILD, 14, 0, 0).id);
            }
            Scan {
                exited_during,
                ..scan(START + 2 * turn, processes)
            }
        });
        let summary = only_summary(scans.collect());
        assert_eq!(summary.workloads[&build()].unconfirmed_exits, 1);
    }

    #[test]
    fn a_living_process_that_a_scan_missed_leaves_a_trace() {
        let scans = (0..6).map(|turn| {
            let mut processes = vec![process(BUILD, 10, turn, GB)];
            if turn != 3 {
                processes.push(process(BUILD, 11, turn, GB));
            }
            scan(START + 2 * turn, processes)
        });
        let summary = only_summary(scans.collect());
        let build = &summary.workloads[&build()];
        assert_eq!(build.unconfirmed_exits, 1);
        // It was there all along, but two of its seconds can't be placed. Once it's back, that
        // shows as a missing reading.
        assert_eq!(build.cpu.ns, 8 * SECOND);
        assert_eq!(
            (build.cpu.readings.taken, build.cpu.readings.expected),
            (8, 9)
        );
    }
}
