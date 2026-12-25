use crate::child_cpu::FoundCpu;
use crate::clock::{Gap, Timestamp, gap};
use crate::cpu::core_usage;
use crate::groups::{Group, ProcessGroups};
use crate::heap_size::HeapSize;
use crate::memory::memory_rates;
use crate::process::{ProcessId, ProcessSample, Scan, Source};
use crate::ring::Missed;
use crate::system::{CoreTicks, Pressure, SystemSample};
use crate::usage::{Interval, Usage};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::num::NonZeroU32;

/// Windows are meant to be 10 s, but scans can be slightly early or late. Waiting for the full
/// 10 s would often add a whole extra scan.
const SHORTEST_FULL_WINDOW_NS: u64 = 9_000_000_000;

// A process has to stay under all of these to be summarized under `Summary::other`.
const SMALL_FOOTPRINT: u64 = 50_000_000;
const SMALL_CORES: f64 = 0.05;
/// For its own CPU, and again for what its exited children used. Over a long step, even a big
/// burst averages out to few cores.
const SMALL_CPU_NS: u64 = 500_000_000;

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
    /// From the samples since the last scan. We only know if they belong in the window once the
    /// next scan is in.
    mac: MacUse,
    last_sample: Option<SystemSample>,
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
    /// What came right after `end`, if that's why the window ended. No scan or sample that ended
    /// that interval is in any window. If the Mac was awake for it, the core count changed.
    pub interrupted_by: Option<Interval>,
    /// Only workloads that were in at least one of the scans, and aren't in `other` or
    /// `unmeasured`.
    pub workloads: HashMap<Group, Workload>,
    /// Single processes that looked small for as long as we saw them, all together. That's not
    /// a promise that they were: see `Workload::unconfirmed_exits`. Together they can be big.
    pub other: Option<Workload>,
    /// Single processes we couldn't read anything about, all together. Only the counts say
    /// something. They could have used any amount.
    pub unmeasured: Option<Workload>,
    pub mac: MacUse,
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
    /// Only for single processes, and only until the window ends, when some are put together.
    steps: Vec<Step>,
}

/// What a workload used in one step.
#[derive(Debug, Clone, Default, PartialEq)]
struct Step {
    awake_ns: u64,
    processes: u32,
    cpu_ns: Option<u64>,
    footprint: Option<u64>,
    /// Which step of the window it is.
    number: u32,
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

/// How busy the whole Mac was, from system samples.
///
/// Samples have their own schedule, so this doesn't cover exactly the same time as the window.
/// The time between two samples counts where the second one is, even if it started long before.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MacUse {
    pub samples: u32,
    /// The time these samples say something about, on the same clock as `Timestamp::awake_ns`.
    /// `None` without samples.
    pub start_awake_ns: Option<u64>,
    pub end_awake_ns: Option<u64>,
    /// The longest time between two samples. A burst can hide in a long one.
    pub longest_gap_ns: u64,

    /// CPU time of all cores together, and the time it was measured over.
    pub cpu_ns: u64,
    pub cpu_measured_ns: u64,
    /// The highest average between two samples.
    pub peak_cores: Option<f64>,

    /// In bytes. See `MemoryRates`.
    pub swapped_in: u64,
    pub swapped_out: u64,
    pub compressed: u64,
    pub decompressed: u64,
    /// The time those four were measured over.
    pub memory_measured_ns: u64,

    pub worst_pressure: Option<Pressure>,
    /// Samples that had a pressure reading.
    pub pressure_samples: u32,
    /// Bytes, from the last sample. `None` if that one couldn't read it, whatever earlier ones
    /// said.
    pub swap_used: Option<u64>,
}

impl Summaries {
    pub fn new() -> Self {
        Self::default()
    }

    /// Takes the next scan that was stored, and returns a summary if it ends a window.
    ///
    /// Without `usage`, the scan is only somewhere to start from.
    pub fn add_scan(
        &mut self,
        scan: &Scan,
        groups: &ProcessGroups,
        usage: Option<&Usage>,
    ) -> Option<Summary> {
        let cores_before = self.core_count.replace(scan.core_count);
        let listed_before = std::mem::replace(&mut self.listed, listed(scan, groups));
        let mac = std::mem::take(&mut self.mac);
        let window = self.window.take();
        let (Some(mut window), Some(usage)) = (window, usage) else {
            self.window = Some(Summary::starting_at(&scan.time));
            return None;
        };

        match usage.interval.gap {
            Gap::Awake { awake_ns } if cores_before == Some(scan.core_count) => {
                window.add_step(awake_ns, scan, groups, usage, &listed_before);
                window.mac.add_later(mac);
            }
            _ => window.interrupted_by = Some(usage.interval),
        }
        if window.interrupted_by.is_none() && window.covered_ns() < SHORTEST_FULL_WINDOW_NS {
            self.window = Some(window);
            return None;
        }
        self.window = Some(Summary::starting_at(&scan.time));
        if window.steps == 0 {
            return None;
        }
        window.put_together();
        Some(window)
    }

    /// Takes the next system sample that was stored. It counts toward the step that ends with
    /// the next scan.
    pub fn add_system_sample(&mut self, sample: SystemSample) {
        let step = MacUse::between(self.last_sample.as_ref(), &sample);
        self.mac.add_later(step);
        self.last_sample = Some(sample);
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

        let sample = self.last_sample.as_ref();
        let cores = sample.and_then(|sample| sample.cores.as_ref());
        let times = window.into_iter().flat_map(|w| [&w.start, &w.end]);
        let boot_ids = times.chain(sample.map(|sample| &sample.time));
        let boot_ids = boot_ids.map(|time| heap_size.text(time.boot_id.as_deref().unwrap_or("")));
        let steps = workloads.into_iter().flat_map(HashMap::values);
        let steps = steps.map(|workload| heap_size.list::<Step>(workload.steps.capacity()));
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
            + steps.sum::<usize>()
            + heap_size.list::<CoreTicks>(cores.map_or(0, Vec::capacity))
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
            other: None,
            unmeasured: None,
            mac: MacUse::default(),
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

    /// Replaces the rows of small and unmeasured single processes with one row each.
    fn put_together(&mut self) {
        let rows = &mut self.workloads;
        let single = |group: &Group| matches!(group, Group::Single(_));
        let small = rows.extract_if(|group, row| single(group) && row.looked_small());
        self.other = Workload::together(small.map(|(_, row)| row));
        let unmeasured = rows.extract_if(|group, row| single(group) && row.is_unmeasured());
        self.unmeasured = Workload::together(unmeasured.map(|(_, row)| row));
        // Usually most rows are gone now.
        rows.shrink_to_fit();
        for row in rows.values_mut() {
            row.steps = Vec::new();
        }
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
            let step = workload.add_processes(awake_ns, &processes, usage);
            if matches!(group, Group::Single(_)) {
                workload.steps.push(Step {
                    number: self.steps,
                    ..step
                });
            }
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
    /// Adds one step, and returns what was used in it.
    fn add_processes(
        &mut self,
        awake_ns: u64,
        processes: &[&ProcessSample],
        usage: &Usage,
    ) -> Step {
        let mut step = Step {
            awake_ns,
            processes: processes.len() as u32,
            ..Step::default()
        };
        for process in processes {
            let cores = usage.average_cores.get(&process.id).copied().flatten();
            let used = cores.map(|cores| (cores * awake_ns as f64).round() as u64);
            let source = process.cpu_ns.map(|reading| reading.source);
            self.cpu.readings.add(used.and(source));
            step.cpu_ns = add_known(step.cpu_ns, used);

            let reading = process.footprint;
            self.memory.readings.add(reading.map(|r| r.source));
            step.footprint = add_known(step.footprint, reading.map(|r| r.value));

            let found = usage.found_cpu.get(&process.id).copied().flatten();
            self.found_cpu.add(found);
        }
        self.add_step(&step);
        step
    }

    fn add_step(&mut self, step: &Step) {
        self.most_processes = self.most_processes.max(step.processes);
        self.listed_scans += 1;
        self.listed_ns += step.awake_ns;
        if let Some(ns) = step.cpu_ns {
            let cores = ns as f64 / step.awake_ns as f64;
            self.cpu.ns += ns;
            self.cpu.measured_ns += step.awake_ns;
            self.cpu.peak_cores = Some(self.cpu.peak_cores.map_or(cores, |peak| peak.max(cores)));
        }
        if let Some(bytes) = step.footprint {
            self.memory.sum += bytes;
            self.memory.measured_scans += 1;
            self.memory.peak = self.memory.peak.max(Some(bytes));
        }
    }

    /// Whether we saw everything it did while it was listed, and none of it was much.
    fn looked_small(&self) -> bool {
        let found = &self.found_cpu;
        self.cpu.readings.is_complete()
            && self.memory.readings.is_complete()
            && found.unknown == 0
            && self.cpu.peak_cores.is_some_and(|peak| peak < SMALL_CORES)
            && self.memory.peak.is_some_and(|peak| peak < SMALL_FOOTPRINT)
            && self.cpu.ns < SMALL_CPU_NS
            && found.credited_ns + found.set_aside_ns < SMALL_CPU_NS
    }

    /// Whether we know nothing about what it used, not even through its children.
    fn is_unmeasured(&self) -> bool {
        self.cpu.readings.taken == 0
            && self.memory.readings.taken == 0
            && self.found_cpu.credited_ns == 0
            && self.found_cpu.set_aside_ns == 0
    }

    /// Puts single processes together, as if they had been one workload all along. `None` if
    /// there aren't any.
    fn together(rows: impl Iterator<Item = Self>) -> Option<Self> {
        let mut total = Self::default();
        let mut steps: BTreeMap<u32, Step> = BTreeMap::new();
        for row in rows {
            total.unconfirmed_exits += row.unconfirmed_exits;
            total.cpu.readings.add_all(row.cpu.readings);
            total.memory.readings.add_all(row.memory.readings);
            total.found_cpu.add_all(&row.found_cpu);
            for step in row.steps {
                let all = steps.entry(step.number).or_default();
                all.awake_ns = step.awake_ns;
                all.processes += step.processes;
                all.cpu_ns = add_known(all.cpu_ns, step.cpu_ns);
                all.footprint = add_known(all.footprint, step.footprint);
            }
        }
        // Adding up each step first gives peaks that really happened, and counts its time once.
        for step in steps.values() {
            total.add_step(step);
        }
        (!steps.is_empty()).then_some(total)
    }
}

impl MacUse {
    /// What one sample adds, compared with the one before it.
    fn between(before: Option<&SystemSample>, now: &SystemSample) -> Self {
        let mut step = Self {
            samples: 1,
            start_awake_ns: Some(now.time.awake_ns),
            end_awake_ns: Some(now.time.awake_ns),
            worst_pressure: now.pressure,
            pressure_samples: u32::from(now.pressure.is_some()),
            swap_used: now.swap_used,
            ..Self::default()
        };
        let Some(before) = before else {
            return step;
        };
        let gap = gap(&before.time, &now.time);
        let Gap::Awake { awake_ns } = gap else {
            return step;
        };
        step.start_awake_ns = Some(before.time.awake_ns);
        step.longest_gap_ns = awake_ns;

        let cores = before.cores.as_ref().zip(now.cores.as_ref());
        if let Some(usage) = cores.and_then(|(before, now)| core_usage(before, now, gap)) {
            let busy: f64 = usage.iter().sum();
            step.cpu_ns = (busy * awake_ns as f64).round() as u64;
            step.cpu_measured_ns = awake_ns;
            step.peak_cores = Some(busy);
        }
        if let Some(rates) = memory_rates(before, now) {
            let bytes = |rate: f64| (rate * awake_ns as f64 / 1e9).round() as u64;
            step.swapped_in = bytes(rates.swap_in);
            step.swapped_out = bytes(rates.swap_out);
            step.compressed = bytes(rates.compress);
            step.decompressed = bytes(rates.decompress);
            step.memory_measured_ns = awake_ns;
        }
        step
    }

    fn add_later(&mut self, later: Self) {
        if later.samples == 0 {
            return;
        }
        self.samples += later.samples;
        self.start_awake_ns = self.start_awake_ns.or(later.start_awake_ns);
        self.end_awake_ns = later.end_awake_ns;
        self.longest_gap_ns = self.longest_gap_ns.max(later.longest_gap_ns);
        self.cpu_ns += later.cpu_ns;
        self.cpu_measured_ns += later.cpu_measured_ns;
        self.peak_cores = match (self.peak_cores, later.peak_cores) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        };
        self.swapped_in += later.swapped_in;
        self.swapped_out += later.swapped_out;
        self.compressed += later.compressed;
        self.decompressed += later.decompressed;
        self.memory_measured_ns += later.memory_measured_ns;
        self.worst_pressure = self.worst_pressure.max(later.worst_pressure);
        self.pressure_samples += later.pressure_samples;
        self.swap_used = later.swap_used;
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

    fn add_all(&mut self, more: Self) {
        self.taken += more.taken;
        self.expected += more.expected;
        for source in more.sources {
            self.add_source(source);
        }
    }

    /// `source` is `None` if there was no reading.
    fn add(&mut self, source: Option<Source>) {
        self.expected += 1;
        let Some(source) = source else {
            return;
        };
        self.taken += 1;
        self.add_source(source);
    }

    fn add_source(&mut self, source: Source) {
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
                self.note_start(since_awake_ns);
            }
            Some(FoundCpu::SetAside { ns }) => self.set_aside_ns += ns,
            None => self.unknown += 1,
        }
    }

    fn add_all(&mut self, more: &Self) {
        self.credited_ns += more.credited_ns;
        self.set_aside_ns += more.set_aside_ns;
        self.unknown += more.unknown;
        if let Some(since_awake_ns) = more.credited_since_awake_ns {
            self.note_start(since_awake_ns);
        }
    }

    fn note_start(&mut self, since_awake_ns: u64) {
        let earliest = self.credited_since_awake_ns.unwrap_or(since_awake_ns);
        self.credited_since_awake_ns = Some(earliest.min(since_awake_ns));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::groups::AppId;
    use crate::history::History;
    use crate::process::Reading;
    use crate::system::{Memory, MemoryCounters, MemoryGauges};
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

    fn new_history() -> History {
        let bundle_id =
            |folder: &str| (folder == "/Applications/Build.app").then(|| "com.build".to_string());
        History::new(|bytes| bytes, bundle_id)
    }

    fn add(history: &mut History, scan: Scan) -> Option<Summary> {
        history.add_scan(scan).unwrap().summary
    }

    fn summaries(scans: impl IntoIterator<Item = Scan>) -> Vec<Summary> {
        let mut history = new_history();
        let scans = scans.into_iter();
        scans.filter_map(|scan| add(&mut history, scan)).collect()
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

        let idle = summary.other.as_ref().unwrap();
        assert_eq!(idle.cpu.average_cores(), Some(0.0));
        assert_eq!(idle.cpu.peak_cores, Some(0.0));
        assert_eq!(
            (idle.memory.average(), idle.memory.peak),
            (Some(0.0), Some(0))
        );

        assert_eq!(summary.workloads.len(), 2);
        let secret = summary.unmeasured.as_ref().unwrap();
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

    /// The summary of six scans, where these were found for one of the processes.
    fn summary_with_found(scans: Vec<Scan>, pid: i32, found: [Option<FoundCpu>; 5]) -> Summary {
        let mut history = new_history();
        let mut summaries = Summaries::new();
        let mut summary = None;
        for (turn, scan) in scans.into_iter().enumerate() {
            let mut added = history.add_scan(scan.clone()).unwrap();
            if let Some(usage) = &mut added.usage {
                let id = scan.processes.iter().find(|p| p.id.pid == pid).unwrap().id;
                usage.found_cpu.insert(id, found[turn - 1]);
            }
            summary = summaries.add_scan(&scan, &added.groups, added.usage.as_ref());
        }
        summary.unwrap()
    }

    #[test]
    fn the_three_kinds_of_cpu_stay_apart() {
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
        let summary = summary_with_found(quiet(0..6), 7, found);
        let workload = &summary.workloads[&single(7)];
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
        let mut history = new_history();
        let mut summaries = Summaries::new();
        let mut summary = None;
        for (turn, scan) in quiet(0..4).into_iter().enumerate() {
            let mut added = history.add_scan(scan.clone()).unwrap();
            if turn == 3 {
                added.usage.as_mut().unwrap().interval.gap = Gap::Restarted;
            }
            assert_eq!(summary, None);
            summary = summaries.add_scan(&scan, &added.groups, added.usage.as_ref());
        }
        let summary = summary.unwrap();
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
        let mut history = new_history();
        let mut scans = quiet(0..6);
        scans[4].took = Duration::from_millis(201);
        let skipped: Vec<_> = [1, 3].map(|turn| scans[turn].time.clone()).into();
        let mut summary = None;
        for (turn, scan) in scans.into_iter().enumerate() {
            match turn {
                1 | 3 => history.add_skipped(&scan.time),
                _ => summary = add(&mut history, scan),
            }
            if turn == 3 {
                history.add_failed(None);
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

    /// Six scans of one process that's just below every limit for a small one.
    fn almost_too_big() -> Vec<Scan> {
        let small = |turn: u64| {
            let mut process = process("/bin/zsh", 7, 0, SMALL_FOOTPRINT - 1);
            process.cpu_ns = reading(turn * 99_999_999);
            scan(START + 2 * turn, vec![process])
        };
        (0..6).map(small).collect()
    }

    fn is_in_other(summary: &Summary) -> bool {
        assert_eq!(
            summary.workloads.len(),
            usize::from(summary.other.is_none())
        );
        assert_eq!(summary.unmeasured, None);
        summary.other.is_some()
    }

    #[test]
    fn a_process_only_looks_small_below_every_limit() {
        assert!(is_in_other(&only_summary(almost_too_big())));

        // 50 MB in one scan, or 0.05 cores in one step.
        let mut scans = almost_too_big();
        scans[3].processes[0].footprint = reading(50_000_000);
        assert!(!is_in_other(&only_summary(scans)));
        let mut scans = almost_too_big();
        for scan in &mut scans[3..] {
            scan.processes[0].cpu_ns.as_mut().unwrap().value += 1;
        }
        assert!(!is_in_other(&only_summary(scans)));

        // What its children used, however it was found.
        let credited = |ns| {
            Some(FoundCpu::Credited {
                ns,
                since_awake_ns: 1,
            })
        };
        let set_aside = |ns| Some(FoundCpu::SetAside { ns });
        let none = credited(0);
        for (found, expected) in [
            ([none, credited(499_999_999), none, none, none], true),
            ([none, credited(500_000_000), none, none, none], false),
            ([none, set_aside(500_000_000), none, none, none], false),
            (
                [
                    none,
                    credited(250_000_000),
                    set_aside(250_000_000),
                    none,
                    none,
                ],
                false,
            ),
            ([none, None, none, none, none], false),
        ] {
            let summary = summary_with_found(almost_too_big(), 7, found);
            assert_eq!(is_in_other(&summary), expected, "{found:?}");
        }
    }

    #[test]
    fn other_keeps_what_was_found() {
        let credited = |ns, since_awake_ns| Some(FoundCpu::Credited { ns, since_awake_ns });
        let set_aside = Some(FoundCpu::SetAside { ns: 30 });
        let found = [
            credited(10, 9),
            set_aside,
            credited(20, 5),
            set_aside,
            credited(0, 1),
        ];
        let summary = summary_with_found(almost_too_big(), 7, found);
        let expected = FoundTotals {
            credited_ns: 30,
            credited_since_awake_ns: Some(5),
            set_aside_ns: 60,
            unknown: 0,
        };
        assert_eq!(summary.other.unwrap().found_cpu, expected);
    }

    #[test]
    fn a_long_step_cannot_hide_a_burst_in_other() {
        // Only 0.025 cores on average, but it could all have been one burst.
        for (cpu_ns, expected) in [(499_999_999, true), (500_000_000, false)] {
            let mut scans = almost_too_big();
            scans.truncate(2);
            scans[1].time = scan(START + 20, Vec::new()).time;
            scans[1].processes[0].cpu_ns = reading(cpu_ns);
            let summary = only_summary(scans);
            assert_eq!(is_in_other(&summary), expected);
            assert!(!summary.is_continuous());
        }
    }

    #[test]
    fn a_process_with_a_missing_reading_is_never_in_other() {
        for lose in [
            |process: &mut ProcessSample| process.cpu_ns = None,
            |process: &mut ProcessSample| process.footprint = None,
        ] {
            let mut scans = almost_too_big();
            lose(&mut scans[3].processes[0]);
            assert!(!is_in_other(&only_summary(scans)));
        }

        // Even if everything else about it is known.
        let mut history = new_history();
        let mut summaries = Summaries::new();
        let mut summary = None;
        for (turn, scan) in almost_too_big().into_iter().enumerate() {
            let mut added = history.add_scan(scan.clone()).unwrap();
            if turn == 3 {
                let usage = added.usage.as_mut().unwrap();
                usage.average_cores.insert(scan.processes[0].id, None);
            }
            summary = summaries.add_scan(&scan, &added.groups, added.usage.as_ref());
        }
        assert!(!is_in_other(&summary.unwrap()));
    }

    #[test]
    fn other_shares_its_time_and_has_peaks_that_really_happened() {
        const MB: u64 = 1_000_000;
        const MS: u64 = 1_000_000;
        // MB and ms of CPU in each step. One peaks as the other is low, and the second one
        // is only there for the middle steps, which aren't all the same length.
        let first = [(0, 0), (40, 40), (10, 20), (10, 20), (10, 20), (10, 20)];
        let second = [(0, 0), (0, 0), (40, 80), (45, 20), (0, 0), (0, 0)];
        let times = [0, 1, 3, 6, 8, 10];
        let mut used = [0, 0];
        let scans = (0..6).map(|turn| {
            let mut processes = Vec::new();
            for (index, (path, values)) in
                [("/bin/a", first), ("/bin/b", second)].iter().enumerate()
            {
                let (footprint, cpu) = values[turn];
                used[index] += cpu * MS;
                if index == 0 || (2..4).contains(&turn) {
                    let mut process = process(path, 20 + index as i32, 0, footprint * MB);
                    process.cpu_ns = reading(used[index]);
                    if index == 1 {
                        process = started_at(START + 2, process);
                    }
                    processes.push(process);
                }
            }
            scan(START + times[turn], processes)
        });
        let summary = only_summary(scans.collect());
        assert!(summary.workloads.is_empty());
        let other = summary.other.unwrap();

        // Two processes, but the window is still only 10 s long.
        assert_eq!((other.listed_scans, other.listed_ns), (5, 10 * SECOND));
        assert_eq!(other.most_processes, 2);
        assert_eq!(
            (other.cpu.ns, other.cpu.measured_ns),
            (220 * MS, 10 * SECOND)
        );
        assert_eq!(other.cpu.average_cores(), Some(0.022));
        // 100 ms in 2 s. Their own peaks add up to more, and so do steps of different lengths.
        assert_eq!(other.cpu.peak_cores, Some(0.05));
        assert_eq!(
            (other.memory.sum, other.memory.measured_scans),
            (165 * MB, 5)
        );
        assert_eq!(other.memory.average(), Some(33e6));
        assert_eq!(other.memory.peak, Some(55 * MB));
        for readings in [&other.cpu.readings, &other.memory.readings] {
            assert_eq!((readings.taken, readings.expected), (7, 7));
            assert_eq!(readings.sources, [Source::PidRusage]);
        }
        // It looked small while we saw it, but we can't be sure that it exited.
        assert_eq!(other.unconfirmed_exits, 1);
    }

    #[test]
    fn unmeasured_processes_are_counted_and_nothing_more() {
        let secret = |pid| unreadable(process("/opt/secret", pid, 0, 0));
        let scans = (0..6).map(|turn| {
            let mut processes = vec![secret(8)];
            if turn < 3 {
                processes.push(secret(9));
            }
            scan(START + 2 * turn, processes)
        });
        let summary = only_summary(scans.collect());
        assert!(summary.workloads.is_empty() && summary.other.is_none());
        let unmeasured = summary.unmeasured.unwrap();
        assert_eq!(unmeasured.most_processes, 2);
        assert_eq!(
            (unmeasured.listed_scans, unmeasured.listed_ns),
            (5, 10 * SECOND)
        );
        assert_eq!(unmeasured.unconfirmed_exits, 1);
        for readings in [&unmeasured.cpu.readings, &unmeasured.memory.readings] {
            assert_eq!((readings.taken, readings.expected), (0, 7));
        }
        assert_eq!(unmeasured.cpu.average_cores(), None);
        assert_eq!(unmeasured.cpu.peak_cores, None);
        assert_eq!(
            (unmeasured.memory.average(), unmeasured.memory.peak),
            (None, None)
        );
        // Their children could have used CPU too.
        assert_eq!(unmeasured.found_cpu.unknown, 7);
    }

    #[test]
    fn a_process_with_one_kind_of_reading_is_not_unmeasured() {
        for lose in [
            |process: &mut ProcessSample| process.cpu_ns = None,
            |process: &mut ProcessSample| process.footprint = None,
        ] {
            let mut scans = quiet(0..6);
            for scan in &mut scans {
                lose(&mut scan.processes[0]);
            }
            let summary = only_summary(scans);
            assert!(summary.workloads.contains_key(&single(7)));
            assert_eq!((summary.other, summary.unmeasured), (None, None));
        }
    }

    #[test]
    fn found_cpu_keeps_an_unreadable_process_out_of_unmeasured() {
        let scans = || {
            let secret = unreadable(process("/opt/secret", 8, 0, 0));
            (0..6).map(move |turn| scan(START + 2 * turn, vec![secret.clone()]))
        };
        let credited = FoundCpu::Credited {
            ns: 1,
            since_awake_ns: 1,
        };
        for found in [credited, FoundCpu::SetAside { ns: 1 }] {
            let found = [None, Some(found), None, None, None];
            let summary = summary_with_found(scans().collect(), 8, found);
            assert_eq!(summary.unmeasured, None);
            assert_eq!(summary.workloads[&single(8)].found_cpu.unknown, 4);
        }
        let nothing = summary_with_found(scans().collect(), 8, [None; 5]);
        assert!(nothing.workloads.is_empty() && nothing.unmeasured.is_some());
    }

    #[test]
    fn only_single_processes_are_put_together() {
        let scans = (0..6).map(|turn| {
            let mut child = process("/bin/zsh", 31, 0, 0);
            child.parent_pid = 30;
            child.id.started_at_us = 2;
            let processes = vec![
                process("/usr/local/bin/claude", 30, 0, 0),
                child,
                process(BUILD, 10, 0, 0),
                process("/usr/libexec/helper", 40, 0, 0),
                unreadable(process(
                    "/Applications/Secret.app/Contents/MacOS/x",
                    50,
                    0,
                    0,
                )),
                process("/bin/zsh", 60, 0, 0),
            ];
            scan(START + 2 * turn, processes)
        });
        let summary = only_summary(scans.collect());
        let mut kinds: Vec<_> = summary
            .workloads
            .keys()
            .map(|group| match group {
                Group::Session(_) => "session",
                Group::App(_) => "app",
                Group::System => "system",
                Group::Single(_) => "single",
            })
            .collect();
        kinds.sort_unstable();
        assert_eq!(kinds, ["app", "app", "session", "system"]);
        assert_eq!(summary.other.unwrap().most_processes, 1);
        assert_eq!(summary.unmeasured, None);
    }

    const PAGE: u64 = 16_384;

    /// A sample of a Mac with two cores, which have been busy for this many seconds, and that
    /// has moved this many pages in each way.
    fn sample(tenths: u64, busy: [u32; 2], pages: u64) -> SystemSample {
        let mut time = scan(0, Vec::new()).time;
        time.awake_ns = START * SECOND + tenths * SECOND / 10;
        time.total_ns = time.awake_ns;
        let core = |busy: u32| CoreTicks {
            user: busy * 100,
            system: 0,
            idle: (START * 100 + tenths * 10) as u32 - busy * 100,
            nice: 0,
        };
        SystemSample {
            time,
            cores: Some(busy.map(core).to_vec()),
            memory: Some(Memory {
                page_size: PAGE,
                gauges: MemoryGauges {
                    free: 0,
                    active: 0,
                    inactive: 0,
                    wired: 0,
                    internal: 0,
                    purgeable: 0,
                    compressor: 0,
                    compressed_from: 0,
                },
                counters: MemoryCounters {
                    swap_ins: pages,
                    swap_outs: 2 * pages,
                    compressions: 3 * pages,
                    decompressions: 4 * pages,
                },
            }),
            swap_used: Some(pages),
            pressure: Some(Pressure::Normal),
            load_average: None,
        }
    }

    /// The first summary from quiet scans 2 s apart, with samples added just before the scan
    /// that comes next.
    fn with_samples(scans: Vec<Scan>, samples: Vec<SystemSample>) -> Vec<Summary> {
        let mut history = new_history();
        let mut samples = samples.into_iter().peekable();
        let mut summaries = Vec::new();
        for scan in scans {
            let is_before = |s: &SystemSample| s.time.awake_ns <= scan.time.awake_ns;
            while let Some(sample) = samples.next_if(is_before) {
                history.add_system_sample(sample).unwrap();
            }
            summaries.extend(add(&mut history, scan));
        }
        summaries
    }

    #[test]
    fn mac_totals_match_hand_worked_numbers() {
        // Before the window, then 1.5, 4, 2 and 2.4 s apart.
        let mut samples = vec![
            sample(0, [0, 0], 0),
            sample(15, [1, 0], 10),
            sample(55, [5, 4], 30),
            sample(75, [5, 4], 30),
            sample(99, [7, 4], 31),
            // Belongs to the next window.
            sample(105, [7, 4], 99),
        ];
        samples[2].pressure = Some(Pressure::Critical);
        samples[3].pressure = None;
        let summary = with_samples(quiet(0..7), samples).remove(0);
        let mac = summary.mac;

        assert_eq!(mac.samples, 4);
        assert_eq!(mac.start_awake_ns, Some(START * SECOND));
        assert_eq!(mac.end_awake_ns, Some(START * SECOND + 9_900_000_000));
        assert_eq!(mac.longest_gap_ns, 4 * SECOND);
        assert_eq!(
            (mac.cpu_ns, mac.cpu_measured_ns),
            (11 * SECOND, 9_900_000_000)
        );
        assert_eq!(mac.peak_cores, Some(2.0));
        assert_eq!(mac.memory_measured_ns, 9_900_000_000);
        assert_eq!(
            [
                mac.swapped_in,
                mac.swapped_out,
                mac.compressed,
                mac.decompressed
            ],
            [31 * PAGE, 62 * PAGE, 93 * PAGE, 124 * PAGE]
        );
        assert_eq!(mac.worst_pressure, Some(Pressure::Critical));
        assert_eq!(mac.pressure_samples, 3);
        assert_eq!(mac.swap_used, Some(31));
    }

    #[test]
    fn missing_mac_readings_are_never_zero() {
        let mut samples: Vec<_> = (0..=10).map(|s| sample(10 * s, [s as u32, 0], s)).collect();
        // One bad reading costs the time on both sides of it.
        samples[3].cores = None;
        samples[7].memory = None;
        samples[8].memory = None;
        samples[10].swap_used = None;
        let mac = with_samples(quiet(0..6), samples).remove(0).mac;
        assert_eq!((mac.cpu_ns, mac.cpu_measured_ns), (8 * SECOND, 8 * SECOND));
        assert_eq!(
            (mac.swapped_in, mac.memory_measured_ns),
            (7 * PAGE, 7 * SECOND)
        );
        assert_eq!((mac.samples, mac.longest_gap_ns), (10, SECOND));
        assert_eq!(mac.swap_used, None);

        assert_eq!(only_summary(quiet(0..6)).mac, MacUse::default());

        let mut blank = sample(50, [0, 0], 0);
        (blank.cores, blank.memory) = (None, None);
        (blank.pressure, blank.swap_used) = (None, None);
        let mac = with_samples(quiet(0..6), vec![blank]).remove(0).mac;
        assert_eq!((mac.samples, mac.pressure_samples), (1, 0));
        assert_eq!((mac.peak_cores, mac.worst_pressure), (None, None));
        assert_eq!((mac.cpu_measured_ns, mac.memory_measured_ns), (0, 0));
    }

    #[test]
    fn a_late_mac_sample_says_how_far_back_it_reaches() {
        // Nothing for 25 s, so the third window gets time from both windows before it.
        let samples = vec![sample(10, [0, 0], 0), sample(260, [5, 0], 0)];
        let summaries = with_samples(quiet(0..16), samples);
        assert_eq!(summaries[0].mac.samples, 1);
        assert_eq!(summaries[0].mac.cpu_measured_ns, 0);
        // Steps without samples don't change what the last one said.
        assert_eq!(summaries[0].mac.swap_used, Some(0));
        assert_eq!(summaries[0].mac.end_awake_ns, Some((START + 1) * SECOND));
        assert_eq!(summaries[1].mac, MacUse::default());
        let mac = &summaries[2].mac;
        assert_eq!(mac.start_awake_ns, Some((START + 1) * SECOND));
        assert!(mac.start_awake_ns.unwrap() < summaries[2].start.awake_ns);
        assert_eq!(
            (mac.longest_gap_ns, mac.cpu_measured_ns),
            (25 * SECOND, 25 * SECOND)
        );
        assert_eq!(mac.cpu_ns, 5 * SECOND);
        // The window itself had no gaps, so this can't be left to `is_continuous`.
        assert!(summaries[2].is_continuous());
    }

    #[test]
    fn mac_samples_around_sleep_stay_out_of_the_wrong_window() {
        let mut scans = quiet(0..9);
        for scan in &mut scans[3..] {
            scan.time.total_ns += 600 * SECOND;
        }
        let mut samples: Vec<_> = (0..=16).map(|s| sample(10 * s, [s as u32, 0], 0)).collect();
        // The Mac sleeps after the sample at 4 s, and wakes up with critical pressure.
        for sample in &mut samples[5..] {
            sample.time.total_ns += 600 * SECOND;
        }
        samples[5].pressure = Some(Pressure::Critical);
        samples[6].pressure = Some(Pressure::Critical);
        let summaries = with_samples(scans, samples);

        let (before, after) = (&summaries[0].mac, &summaries[1].mac);
        assert_eq!((before.samples, before.cpu_measured_ns), (4, 4 * SECOND));
        assert_eq!(before.worst_pressure, Some(Pressure::Normal));
        assert_eq!((after.samples, after.cpu_measured_ns), (10, 10 * SECOND));
        assert_eq!(after.start_awake_ns, Some((START + 6) * SECOND));
        assert_eq!(after.worst_pressure, Some(Pressure::Normal));
    }

    #[test]
    fn rejected_scans_and_samples_only_show_as_missed() {
        let mut history = new_history();
        let mut summary = None;
        for (turn, scan) in (0..).zip(quiet(0..6)) {
            history
                .add_system_sample(sample(20 * turn, [0, 0], 0))
                .unwrap();
            assert_eq!(summary, None);
            summary = add(&mut history, scan.clone());
            if turn == 2 {
                let mut late = sample(1, [0, 0], 1_000);
                late.pressure = Some(Pressure::Critical);
                history.add_system_sample(late).unwrap_err();
                let mut wrong = scan;
                wrong.time.awake_ns = 0;
                wrong.processes.push(process(BUILD, 10, 50, 50 * GB));
                history.add_scan(wrong).unwrap_err();
            }
        }
        let summary = summary.unwrap();
        assert_eq!((summary.steps, summary.missed.failed), (5, 1));
        assert_eq!(summary.continuous_steps, 4);
        assert_eq!(summary.workloads.len(), 1);
        assert_eq!(
            (summary.mac.samples, summary.mac.longest_gap_ns),
            (5, 2 * SECOND)
        );
        assert_eq!(summary.mac.worst_pressure, Some(Pressure::Normal));
        assert_eq!(summary.mac.swapped_in, 0);
    }
}
