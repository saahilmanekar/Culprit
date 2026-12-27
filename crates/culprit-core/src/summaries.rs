use crate::child_cpu::FoundCpu;
use crate::clock::{Gap, Timestamp, gap};
use crate::contention::Contention;
use crate::cpu::core_usage;
use crate::groups::{Group, ProcessGroups};
use crate::heap_size::HeapSize;
use crate::memory::memory_rates;
use crate::process::{LedgerState, ProcessId, ProcessSample, Scan, Source};
use crate::ring::Missed;
use crate::safe_name::SafeName;
use crate::system::{CoreTicks, Pressure, SystemSample};
use crate::usage::{Interval, Usage};
use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::hash::Hash;
use std::num::NonZeroU32;

/// Windows are meant to be 10 s, but scans can be slightly early or late. Waiting for the full
/// 10 s would often add a whole extra scan.
const SHORTEST_FULL_WINDOW_NS: u64 = 9_000_000_000;
/// The same for a minute, which can only end when a window does.
const SHORTEST_FULL_MINUTE_NS: u64 = 55_000_000_000;

// A process has to stay under all of these to be summarized under `Summary::other`.
const SMALL_FOOTPRINT: u64 = 50_000_000;
const SMALL_CORES: f64 = 0.05;
/// For its own CPU, and again for what its exited children used. Over a long step, even a big
/// burst averages out to few cores.
const SMALL_CPU_NS: u64 = 500_000_000;

/// How many sessions can have their own row in one window. The same goes for apps, and for single
/// processes, so many of one kind can't push out another.
const MOST_ROWS: usize = 150;
/// With more than that, only the biggest keep their row: this many by each measure.
const BIGGEST_KEPT: usize = 50;

/// Adds up what each workload used over windows of about 10 s, and those over about a minute.
///
/// A window is made of steps. A step is the time between two scans, together with the readings
/// of the second one, so every step and every reading is in one window at most.
#[derive(Debug, Clone, Default)]
pub struct Summaries {
    window: Option<Summary>,
    /// The windows that ended since the last minute did, added up. `None` if there aren't any.
    minute: Option<Summary>,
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

/// What ended with a scan, or just before it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Finished {
    pub window: Option<Summary>,
    /// Includes that window. Sleep can end a minute without one.
    pub minute: Option<Summary>,
}

/// What every workload used during one window, or during the windows of about a minute.
///
/// This is only a history. Rows can be put together, and a minute can miss part of what a
/// workload did, so evidence about one process has to come from the ring.
///
/// It keeps amounts and what they were measured over, so windows of different lengths can be
/// combined without averaging averages.
///
/// `W` says who a workload is. Summaries read back from disk have less to go by, because paths
/// aren't saved.
#[derive(Debug, Clone, PartialEq)]
pub struct Summary<W: Eq + Hash = Group> {
    /// The scan the first step starts from. Its own readings aren't in this window.
    pub start: Timestamp,
    pub end: Timestamp,
    /// How many windows are in here. They aren't all the same length.
    pub windows: u32,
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
    /// Only workloads that were in at least one of the scans, and aren't in `other`,
    /// `unmeasured` or `rest`.
    pub workloads: HashMap<W, Workload>,
    /// The names of single processes in `workloads`, for saving. They're kept here because the
    /// ring can drop a process before its summary is saved. A process whose name we don't know
    /// isn't in here, and it's empty in summaries read back from disk.
    pub names: HashMap<ProcessId, SafeName>,
    /// Single processes that looked small for as long as we saw them, all together. That's not
    /// a promise that they were: see `Workload::unconfirmed_exits`. Together they can be big.
    pub other: Option<Workload>,
    /// Single processes we couldn't read anything about, all together. Only the counts say
    /// something. They could have used any amount.
    pub unmeasured: Option<Workload>,
    /// Only if there were too many workloads to give each its own row.
    pub rest: Option<Rest>,
    pub mac: MacUse,
    pub contention: ContentionUse,
    /// In the last scan. It says why other users' processes have readings or not.
    pub ledger: LedgerState,
}

/// Workloads that lost their own row, all together. Their usage is all here, but not who used
/// what.
///
/// At least 50 others of its kind used as much of their own CPU as any one of these, so each had
/// at most about 2% of what we measured in the window. That says nothing about its memory, its
/// children or what we couldn't measure, and together they can be most of the window.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Rest {
    /// How many workloads of each kind are in here. For a minute, it's the most in one window,
    /// because we no longer know which ones were the same.
    pub sessions: u32,
    pub apps: u32,
    pub singles: u32,
    pub totals: Workload,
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
    /// How many windows it had this row in. If that's fewer than `Summary::windows`, a minute
    /// doesn't say everything it did. In the others it wasn't listed, or it was put together
    /// with more workloads, and we don't know which.
    pub windows: u32,
    /// The most processes in one scan. Never how many different ones there were.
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
    /// Only until the window ends, when some workloads are put together.
    pub(crate) steps: Vec<Step>,
}

/// What a workload used in one step.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Step {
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
    /// Each source that was used, once, in the order they're listed in `Source`.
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

/// How much programs were competing for the CPU. See `Contention` for what that does and doesn't
/// say.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ContentionUse {
    /// Added up over the steps where we could measure it, so each process counts once for every
    /// one of them.
    pub total: Contention,
    pub measured_steps: u32,
    /// The highest `Contention::slowdown` of any step. A single process can cause it while the
    /// rest of the Mac is idle.
    pub highest_slowdown: Option<f64>,
    /// Steps where we also know how busy the Mac was, so we can tell if it was contended.
    pub judged_steps: u32,
    /// How many of those were. See `Contention::is_contended`.
    pub contended_steps: u32,
}

impl Summaries {
    pub fn new() -> Self {
        Self::default()
    }

    /// Takes the next scan that was stored, and returns what it ended.
    ///
    /// Without `usage`, the scan is only somewhere to start from.
    pub fn add_scan(
        &mut self,
        scan: &Scan,
        groups: &ProcessGroups,
        usage: Option<&Usage>,
    ) -> Finished {
        let cores_before = self.core_count.replace(scan.core_count);
        let listed_before = std::mem::replace(&mut self.listed, listed(scan, groups));
        let mac = std::mem::take(&mut self.mac);
        let window = self.window.take();
        let (Some(mut window), Some(usage)) = (window, usage) else {
            self.window = Some(Summary::starting_at(&scan.time));
            self.minute = None;
            return Finished::default();
        };

        match usage.interval.gap {
            Gap::Awake { awake_ns } if cores_before == Some(scan.core_count) => {
                window.add_step(awake_ns, scan, groups, usage, &listed_before);
                let busy = mac.busy_share(awake_ns, scan.core_count);
                window.contention.add_step(usage.contention.as_ref(), busy);
                window.mac.add_later(mac);
            }
            _ => window.interrupted_by = Some(usage.interval),
        }
        if window.interrupted_by.is_none() && window.covered_ns() < SHORTEST_FULL_WINDOW_NS {
            self.window = Some(window);
            return Finished::default();
        }
        self.window = Some(Summary::starting_at(&scan.time));
        window.put_together();
        let minute = self.add_to_minute(&window);
        Finished {
            window: (window.steps > 0).then_some(window),
            minute,
        }
    }

    /// Takes a window that just ended, and returns the minute if that has ended too.
    fn add_to_minute(&mut self, window: &Summary) -> Option<Summary> {
        match &mut self.minute {
            // Without steps, there's only the reason why it ended.
            Some(minute) if window.steps == 0 => minute.interrupted_by = window.interrupted_by,
            Some(minute) => minute.add_later(window),
            None if window.steps == 0 => return None,
            None => self.minute = Some(window.clone()),
        }
        self.minute.take_if(|minute| {
            minute.interrupted_by.is_some() || minute.covered_ns() >= SHORTEST_FULL_MINUTE_NS
        })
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
        let open = || self.window.iter().chain(&self.minute);
        let rows = || {
            open().flat_map(|summary| {
                let rest = summary.rest.iter().map(|rest| &rest.totals);
                let together = summary.other.iter().chain(&summary.unmeasured);
                summary.workloads.values().chain(together).chain(rest)
            })
        };

        let maps = open().map(|summary| summary.workloads.capacity());
        let maps = maps.map(|capacity| heap_size.map::<Group, Workload>(capacity));
        let name_maps = open().map(|summary| summary.names.capacity());
        let name_maps = name_maps.map(|capacity| heap_size.map::<ProcessId, SafeName>(capacity));
        let names = open().flat_map(|summary| summary.names.values());
        let names = names.map(|name| heap_size.text(name.as_str()));
        let mut seen = HashSet::new();
        let groups = open().flat_map(|summary| summary.workloads.keys());
        let text = groups
            .chain(self.listed.iter().map(|process| &process.group))
            .filter_map(Group::text)
            .filter(|text| seen.insert(text.as_ptr()))
            .map(|text| heap_size.shared_text(text));

        let sample = self.last_sample.as_ref();
        let cores = sample.and_then(|sample| sample.cores.as_ref());
        let times = open().flat_map(|summary| [&summary.start, &summary.end]);
        let boot_ids = times.chain(sample.map(|sample| &sample.time));
        let boot_ids = boot_ids.map(|time| heap_size.text(time.boot_id.as_deref().unwrap_or("")));
        let steps = rows().map(|row| heap_size.list::<Step>(row.steps.capacity()));
        let readings = rows().flat_map(|row| [&row.cpu.readings, &row.memory.readings]);
        let sources = readings.map(|r| heap_size.list::<Source>(r.sources.capacity()));

        size_of::<Self>()
            + heap_size.list::<Listed>(self.listed.capacity())
            + maps.sum::<usize>()
            + name_maps.sum::<usize>()
            + names.sum::<usize>()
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
            windows: 1,
            steps: 0,
            continuous_steps: 0,
            longest_step_ns: 0,
            slow_scans: 0,
            missed: Missed::default(),
            interrupted_by: None,
            workloads: HashMap::new(),
            names: HashMap::new(),
            other: None,
            unmeasured: None,
            rest: None,
            mac: MacUse::default(),
            contention: ContentionUse::default(),
            ledger: LedgerState::default(),
        }
    }

    /// The length of all steps together. The Mac was awake for all of it.
    pub fn covered_ns(&self) -> u64 {
        self.end.awake_ns - self.start.awake_ns
    }

    /// About how many cores were busy with something that isn't in any row's own CPU.
    ///
    /// It isn't a measurement of hidden processes. It also has whatever ran between two scans,
    /// what macOS did outside any process, and the differences between how the Mac and its
    /// processes are measured, which can even make it zero when something is missing. `None` if
    /// the Mac wasn't measured for at least half of the time.
    pub fn unaccounted_cores(&self) -> Option<f64> {
        let covered_ns = self.covered_ns();
        if covered_ns == 0 || self.mac.cpu_measured_ns < covered_ns / 2 {
            return None;
        }
        let together = [
            self.other.as_ref(),
            self.unmeasured.as_ref(),
            self.rest.as_ref().map(|rest| &rest.totals),
        ];
        let rows = self
            .workloads
            .values()
            .chain(together.into_iter().flatten());
        let measured_ns: u64 = rows.map(|row| row.cpu.ns).sum();
        let whole_mac = self.mac.cpu_ns as f64 / self.mac.cpu_measured_ns as f64;
        Some((whole_mac - measured_ns as f64 / covered_ns as f64).max(0.0))
    }

    /// Whether every step was a normal one. If not, don't treat this as strong evidence.
    pub fn is_continuous(&self) -> bool {
        self.continuous_steps == self.steps
    }

    /// Replaces the rows of small and unmeasured single processes with one row each, and then
    /// limits how many are left.
    fn put_together(&mut self) {
        let rows = &mut self.workloads;
        let single = |group: &Group| matches!(group, Group::Single(_));
        let small = rows.extract_if(|group, row| single(group) && row.looked_small());
        self.other = Workload::together(small.map(|(_, row)| row));
        let unmeasured = rows.extract_if(|group, row| single(group) && row.is_unmeasured());
        self.unmeasured = Workload::together(unmeasured.map(|(_, row)| row));
        self.rest = Rest::take_from(rows);
        // Usually most rows are gone now.
        rows.shrink_to_fit();
        self.names
            .retain(|id, _| rows.contains_key(&Group::Single(*id)));
        self.names.shrink_to_fit();
        for row in rows.values_mut() {
            row.steps = Vec::new();
        }
    }

    /// Adds the window that came right after this. Averages are left to the reader, who has the
    /// totals of both.
    fn add_later(&mut self, later: &Self) {
        self.end = later.end.clone();
        self.windows += later.windows;
        self.steps += later.steps;
        self.continuous_steps += later.continuous_steps;
        self.longest_step_ns = self.longest_step_ns.max(later.longest_step_ns);
        self.slow_scans += later.slow_scans;
        self.missed.add_later(later.missed);
        self.interrupted_by = later.interrupted_by;
        for (group, row) in &later.workloads {
            let total = self.workloads.entry(group.clone()).or_default();
            total.add_later(row);
        }
        self.names.extend(later.names.clone());
        if let Some(other) = &later.other {
            self.other.get_or_insert_default().add_later(other);
        }
        if let Some(unmeasured) = &later.unmeasured {
            let total = self.unmeasured.get_or_insert_default();
            total.add_later(unmeasured);
        }
        if let Some(rest) = &later.rest {
            self.rest.get_or_insert_default().add_later(rest);
        }
        self.mac.add_later(later.mac.clone());
        self.contention.add_later(&later.contention);
        self.ledger = later.ledger;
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
        self.ledger = scan.ledger;
        self.steps += 1;
        self.continuous_steps += u32::from(usage.interval.is_continuous());
        self.longest_step_ns = self.longest_step_ns.max(awake_ns);
        self.slow_scans += u32::from(scan.is_slow());
        self.missed.add_later(usage.interval.missed);

        let mut members: HashMap<&Group, Vec<&ProcessSample>> = HashMap::new();
        for process in &scan.processes {
            let group = &groups[&process.id];
            members.entry(group).or_default().push(process);
            if matches!(group, Group::Single(_)) {
                self.note_name(process);
            }
        }
        for (group, processes) in members {
            let workload = self.workloads.entry(group.clone()).or_default();
            let step = workload.add_processes(awake_ns, &processes, usage);
            workload.steps.push(Step {
                number: self.steps,
                ..step
            });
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

    /// Keeps the newest name, because it changes when a process starts running another program.
    fn note_name(&mut self, process: &ProcessSample) {
        // macOS cuts their names short.
        if process.zombie {
            return;
        }
        let known = self.names.get(&process.id);
        if known.is_some_and(|known| known.as_str() == process.name) {
            return;
        }
        match SafeName::new(&process.name) {
            Some(name) => self.names.insert(process.id, name),
            None => self.names.remove(&process.id),
        };
    }
}

impl Rest {
    /// Takes out the rows that are over the limit. System only has one, which always stays.
    fn take_from(rows: &mut HashMap<Group, Workload>) -> Option<Self> {
        let kept_sessions = biggest(rows, |group| matches!(group, Group::Session(_)));
        let kept_apps = biggest(rows, |group| matches!(group, Group::App(_)));
        let kept_singles = biggest(rows, |group| matches!(group, Group::Single(_)));

        let (mut sessions, mut apps, mut singles) = (0, 0, 0);
        let left_over = rows.extract_if(|group, _| {
            let (kept, count) = match group {
                Group::Session(_) => (&kept_sessions, &mut sessions),
                Group::App(_) => (&kept_apps, &mut apps),
                Group::Single(_) => (&kept_singles, &mut singles),
                Group::System => return false,
            };
            let is_over = kept.as_ref().is_some_and(|kept| !kept.contains(group));
            *count += u32::from(is_over);
            is_over
        });
        let totals = Workload::together(left_over.map(|(_, row)| row))?;
        Some(Self {
            sessions,
            apps,
            singles,
            totals,
        })
    }

    fn add_later(&mut self, later: &Self) {
        self.sessions = self.sessions.max(later.sessions);
        self.apps = self.apps.max(later.apps);
        self.singles = self.singles.max(later.singles);
        self.totals.add_later(&later.totals);
    }
}

/// The workloads of one kind that keep their row, or `None` if there's room for all of them.
fn biggest(rows: &HashMap<Group, Workload>, is_kind: fn(&Group) -> bool) -> Option<HashSet<Group>> {
    let of_kind: Vec<_> = rows.iter().filter(|(group, _)| is_kind(group)).collect();
    if of_kind.len() <= MOST_ROWS {
        return None;
    }
    // CPU is the total, not the average, so a short burst doesn't beat more work. Set-aside CPU
    // isn't evidence, so it doesn't count.
    let measures: [fn(&Workload) -> u64; 3] = [
        |row| row.cpu.ns,
        |row| row.memory.peak.unwrap_or(0),
        |row| row.found_cpu.credited_ns,
    ];
    let mut kept = HashSet::new();
    for amount in measures {
        let mut ranked = of_kind.clone();
        ranked.retain(|(_, row)| amount(row) > 0);
        // Replay has to keep the same ones, so ties can't depend on the order of the map.
        ranked.sort_unstable_by_key(|(group, row)| (Reverse(amount(row)), *group));
        let top = ranked.into_iter().take(BIGGEST_KEPT);
        kept.extend(top.map(|(group, _)| group.clone()));
    }
    Some(kept)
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
        self.windows = 1;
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

    /// Adds what the same workload used in a later window.
    fn add_later(&mut self, later: &Self) {
        self.windows += later.windows;
        self.most_processes = self.most_processes.max(later.most_processes);
        self.unconfirmed_exits += later.unconfirmed_exits;
        self.listed_scans += later.listed_scans;
        self.listed_ns += later.listed_ns;

        self.cpu.ns += later.cpu.ns;
        self.cpu.measured_ns += later.cpu.measured_ns;
        self.cpu.peak_cores = highest(self.cpu.peak_cores, later.cpu.peak_cores);
        self.cpu.readings.add_all(later.cpu.readings.clone());

        self.memory.sum += later.memory.sum;
        self.memory.measured_scans += later.memory.measured_scans;
        self.memory.peak = self.memory.peak.max(later.memory.peak);
        self.memory.readings.add_all(later.memory.readings.clone());

        self.found_cpu.add_all(&later.found_cpu);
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

    /// Puts workloads together, as if they had been one all along. `None` if there aren't any.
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

    /// How much of all cores was busy during a step. `None` if the samples don't cover about the
    /// same time.
    fn busy_share(&self, step_ns: u64, core_count: NonZeroU32) -> Option<f64> {
        let measured = self.cpu_measured_ns as f64;
        let covers = measured / step_ns as f64;
        (0.75..=1.25)
            .contains(&covers)
            .then(|| self.cpu_ns as f64 / measured / f64::from(core_count.get()))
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
        self.peak_cores = highest(self.peak_cores, later.peak_cores);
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

impl ContentionUse {
    fn add_step(&mut self, contention: Option<&Contention>, busy_share: Option<f64>) {
        let Some(contention) = contention else { return };
        self.total.add(contention);
        self.measured_steps += 1;
        self.highest_slowdown = highest(self.highest_slowdown, contention.slowdown());
        if let Some(contended) = contention.is_contended(busy_share) {
            self.judged_steps += 1;
            self.contended_steps += u32::from(contended);
        }
    }

    fn add_later(&mut self, later: &Self) {
        self.total.add(&later.total);
        self.measured_steps += later.measured_steps;
        self.highest_slowdown = highest(self.highest_slowdown, later.highest_slowdown);
        self.judged_steps += later.judged_steps;
        self.contended_steps += later.contended_steps;
    }
}

/// Adds up what's known. It only stays `None` if nothing is.
fn add_known(total: Option<u64>, amount: Option<u64>) -> Option<u64> {
    match (total, amount) {
        (Some(total), Some(amount)) => Some(total + amount),
        (total, amount) => total.or(amount),
    }
}

fn highest(a: Option<f64>, b: Option<f64>) -> Option<f64> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (a, b) => a.or(b),
    }
}

impl CpuUse {
    /// Average cores while it was measured, so longer steps count for more. `None` if it never
    /// was.
    ///
    /// This isn't its share of the whole window: 8 cores for 2 s out of 10 s is still 8 here.
    /// For that, compare `ns` with `Summary::covered_ns`, which only shows what we measured.
    pub fn average_cores(&self) -> Option<f64> {
        (self.measured_ns > 0).then_some(self.ns as f64 / self.measured_ns as f64)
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
            self.sources.sort_unstable();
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
    use crate::process::{LedgerCheck, Reading};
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
            scheduling: None,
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
            scheduling: None,
            ..process
        }
    }

    /// Another user's process, which only `ledger` can measure.
    fn hidden(path: &str, pid: i32, cpu_seconds: u64, footprint: u64) -> ProcessSample {
        let from_ledger = |value| {
            Some(Reading {
                value,
                source: Source::Ledger,
            })
        };
        ProcessSample {
            footprint: from_ledger(footprint),
            cpu_ns: from_ledger(cpu_seconds * SECOND),
            ..unreadable(process(path, pid, 0, 0))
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
            ledger: LedgerState::default(),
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

    fn named(name: &str, process: ProcessSample) -> ProcessSample {
        ProcessSample {
            name: name.to_string(),
            ..process
        }
    }

    #[test]
    fn names_outlive_the_ring() {
        // The ring only has room for a few scans, so it forgets the brief process long before the
        // minute ends.
        let mut history = History::with_limit(3_000, |bytes| bytes, |_| None);
        let mut finished = Vec::new();
        for turn in 0..31 {
            let mut processes = vec![process("/bin/zsh", 7, turn, GB)];
            if turn == 2 {
                let brief = named("brief", process("/opt/bin/brief", 12, 1, GB));
                processes.push(started_at(START + 3, brief));
            }
            let added = history.add_scan(scan(START + 2 * turn, processes)).unwrap();
            finished.push((added.summary, added.minute));
        }
        let stored = history.ring().scans().map(Result::unwrap);
        let ids: HashSet<_> = stored
            .flat_map(|stored| stored.scan.processes.into_iter().map(|p| p.id.pid))
            .collect();
        assert_eq!(ids, HashSet::from([7]));

        let window = finished[5].0.as_ref().unwrap();
        let minute = finished[30].1.as_ref().unwrap();
        for summary in [window, minute] {
            let name = |pid| {
                let id = ProcessId {
                    pid,
                    started_at_us: 1,
                };
                summary.names[&id].as_str()
            };
            assert_eq!((name(7), name(12)), ("test", "brief"));
            assert_eq!(summary.names.len(), 2);
        }
    }

    #[test]
    fn only_keeps_names_that_are_needed_and_safe() {
        let zombie = |process| ProcessSample {
            zombie: true,
            path: None,
            ..process
        };
        // PID 7 starts another program, 8 becomes a zombie with a shortened name, 9 ends up with
        // a name we can't use, 10 belongs to an app, and 11 is small.
        let scans = (0..6).map(|turn| {
            let big = |name, pid| named(name, process("/opt/bin/tool", pid, turn, GB));
            let processes = vec![
                big(if turn < 3 { "sh" } else { "node" }, 7),
                if turn < 5 {
                    big("a-name-longer-than-16", 8)
                } else {
                    zombie(big("a-name-longer-th", 8))
                },
                big(if turn < 3 { "good" } else { "/Users/me/tool" }, 9),
                named("compiler", process(BUILD, 10, turn, GB)),
                named("small", process("/opt/bin/small", 11, 0, 1)),
            ];
            scan(START + 2 * turn, processes)
        });
        let summary = only_summary(scans.collect());
        assert!(summary.other.is_some());
        let names = summary.names.iter();
        let names: BTreeMap<_, _> = names.map(|(id, name)| (id.pid, name.as_str())).collect();
        let expected = [(7, "node"), (8, "a-name-longer-than-16")];
        assert_eq!(names, BTreeMap::from(expected));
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
                    // Whichever comes first, the order is always the same.
                    let ours = process(BUILD, 11, turn, GB);
                    scan(START + 2 * turn, vec![hidden(BUILD, 10, turn, GB), ours])
                })
                .collect(),
        );
        let build = &summary.workloads[&build()];
        assert_eq!(
            build.cpu.readings.sources,
            [Source::PidRusage, Source::Ledger]
        );
        assert_eq!(
            build.memory.readings.sources,
            [Source::PidRusage, Source::Ledger]
        );
    }

    /// The summary of six scans, where `found` gives what was found for a PID in each step.
    fn summary_with(scans: Vec<Scan>, found: impl Fn(i32, usize) -> Option<FoundCpu>) -> Summary {
        let mut history = new_history();
        let mut summaries = Summaries::new();
        let mut summary = None;
        for (turn, scan) in scans.into_iter().enumerate() {
            let mut added = history.add_scan(scan.clone()).unwrap();
            if let Some(usage) = &mut added.usage {
                for (id, value) in &mut usage.found_cpu {
                    *value = found(id.pid, turn - 1);
                }
            }
            let ended = summaries.add_scan(&scan, &added.groups, added.usage.as_ref());
            summary = ended.window;
        }
        summary.unwrap()
    }

    fn credited(ns: u64, since_awake_ns: u64) -> Option<FoundCpu> {
        Some(FoundCpu::Credited { ns, since_awake_ns })
    }

    /// The same for a single process, where nothing was found for any others.
    fn summary_with_found(scans: Vec<Scan>, pid: i32, found: [Option<FoundCpu>; 5]) -> Summary {
        summary_with(scans, |other, step| match other == pid {
            true => found[step],
            false => credited(0, 1),
        })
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
            let ended = summaries.add_scan(&scan, &added.groups, added.usage.as_ref());
            summary = ended.window;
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
            let ended = summaries.add_scan(&scan, &added.groups, added.usage.as_ref());
            summary = ended.window;
        }
        assert!(!is_in_other(&summary.unwrap()));
    }

    #[test]
    fn other_shares_its_time_and_has_peaks_that_really_happened() {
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

    const MB: u64 = 1_000_000;
    const MS: u64 = 1_000_000;

    fn app(number: i32, footprint: u64) -> ProcessSample {
        let path = format!("/Applications/{number}.app/Contents/MacOS/x");
        process(&path, number, 0, footprint)
    }

    fn session(number: i32, footprint: u64) -> ProcessSample {
        process("/usr/local/bin/claude", number, 0, footprint)
    }

    /// Just too big for `other`, so that it needs a row.
    fn big_single(number: i32) -> ProcessSample {
        process("/bin/zsh", number, 0, 50 * MB)
    }

    fn with_cpu(ns: u64, mut process: ProcessSample) -> ProcessSample {
        process.cpu_ns = reading(ns);
        process
    }

    /// The same processes in six scans.
    fn unchanged(processes: &[ProcessSample]) -> Vec<Scan> {
        let scans = (0..6).map(|turn| scan(START + 2 * turn, processes.to_vec()));
        scans.collect()
    }

    /// The PIDs of the apps that kept their row, in order.
    fn apps_kept(summary: &Summary) -> Vec<i32> {
        let number = |group: &Group| match group {
            Group::App(AppId::Folder(path)) => {
                let name = path.strip_prefix("/Applications/")?;
                name.strip_suffix(".app")?.parse().ok()
            }
            _ => None,
        };
        let mut kept: Vec<_> = summary.workloads.keys().filter_map(number).collect();
        kept.sort_unstable();
        kept
    }

    #[test]
    fn every_kind_has_its_own_limit_and_never_pushes_out_another() {
        type Kind = (fn(i32) -> ProcessSample, [u32; 3]);
        let kinds: [Kind; 3] = [
            (|number| session(number, 50 * MB), [1, 0, 0]),
            (|number| app(number, 50 * MB), [0, 1, 0]),
            (big_single, [0, 0, 1]),
        ];
        for (make, kind) in kinds {
            // One of each other kind, and System, all but the single one doing nothing at all.
            let mut others = vec![process("/usr/libexec/helper", 40, 0, 0)];
            if kind[0] == 0 {
                others.push(session(50, 0));
            }
            if kind[1] == 0 {
                others.push(app(51, 0));
            }
            if kind[2] == 0 {
                others.push(big_single(52));
            }
            // More than 300 of these wouldn't fit in memory.
            for (count, kept) in [(150, 150), (151, 50), (300, 50)] {
                let many = (1_000..1_000 + count).map(make);
                let processes: Vec<_> = others.iter().cloned().chain(many).collect();
                let summary = only_summary(unchanged(&processes));
                assert_eq!(summary.workloads.len(), 3 + kept, "{count} of {kind:?}");
                for other in &others {
                    let is_other = |group: &Group| match group {
                        Group::Session(session) => session.root == other.id,
                        Group::Single(id) => *id == other.id,
                        Group::App(AppId::Folder(path)) => &**path == "/Applications/51.app",
                        Group::App(AppId::Bundle(_)) => false,
                        Group::System => other.id.pid == 40,
                    };
                    assert!(summary.workloads.keys().any(is_other), "{other:?}");
                }
                let lost = count as u32 - kept as u32;
                let rest = summary
                    .rest
                    .map(|rest| [rest.sessions, rest.apps, rest.singles]);
                let expected = (lost > 0).then(|| kind.map(|one| one * lost));
                assert_eq!(rest, expected, "{count} of {kind:?}");
            }
        }
    }

    #[test]
    fn the_biggest_by_each_measure_keep_their_row() {
        // 51 for each measure, and the higher the number, the bigger.
        let scans = (0..6).map(|turn| {
            let busy = (1_000..1_051).map(|n| with_cpu(turn * n as u64 * 10_000, app(n, 0)));
            // They only stand out in one scan. Those from 4,000 have more over all scans.
            let peak = if turn == 3 { 60 * MB } else { 0 };
            let large = (2_000..2_051).map(|n| app(n, peak + n as u64));
            let parents = (3_000..3_051).map(|n| app(n, 0));
            let steady = (4_000..4_060).map(|n| app(n, 20 * MB));
            let processes = busy.chain(large).chain(parents).chain(steady);
            scan(START + 2 * turn, processes.collect())
        });
        let summary = summary_with(scans.collect(), |pid, step| match (pid, step) {
            (3_000..3_051, 2) => credited(pid as u64, 1),
            // Far more, but it's not evidence.
            (4_000..4_060, 2) => Some(FoundCpu::SetAside { ns: SECOND }),
            _ => credited(0, 1),
        });
        let expected: Vec<_> = (1_001..1_051)
            .chain(2_001..2_051)
            .chain(3_001..3_051)
            .collect();
        assert_eq!(apps_kept(&summary), expected);
        let rest = summary.rest.unwrap();
        assert_eq!((rest.sessions, rest.apps, rest.singles), (0, 63, 0));
        assert_eq!(rest.totals.found_cpu.set_aside_ns, 60 * SECOND);
    }

    #[test]
    fn a_short_burst_does_not_outrank_more_cpu_in_total() {
        // 50 use 0.05 cores all along, or 0.5 s each. 101 use 0.2 cores for one step, or 0.4 s.
        let scans = (0..6).map(|turn| {
            let steady = (1_000..1_050).map(|n| with_cpu(turn * 100 * MS, app(n, 0)));
            let brief = (2_000..2_101).filter(|n| *n as u64 % 5 + 1 == turn);
            let brief = brief.map(|n| {
                let started = START + 2 * turn - 1;
                started_at(started, with_cpu(400 * MS, app(n, 0)))
            });
            scan(START + 2 * turn, steady.chain(brief).collect())
        });
        let summary = only_summary(scans.collect());
        assert_eq!(apps_kept(&summary), Vec::from_iter(1_000..1_050));
        let rest = summary.rest.unwrap();
        assert_eq!((rest.apps, rest.totals.cpu.ns), (101, 101 * 400 * MS));
    }

    #[test]
    fn zero_and_unmeasured_never_earn_a_row() {
        let mut processes: Vec<_> = (1_000..1_150).map(|n| app(n, 0)).collect();
        processes[7].footprint = reading(1);
        processes.push(unreadable(app(1_150, 0)));
        let summary = only_summary(unchanged(&processes));
        assert_eq!(apps_kept(&summary), [1_007]);
        assert_eq!(summary.rest.unwrap().apps, 150);
    }

    #[test]
    fn rest_adds_up_like_one_workload() {
        // MB and ms of CPU in each step for two apps that peak at different times. The second is
        // only there for two steps, and the steps aren't all the same length.
        let first = [(0, 0), (30, 40), (10, 20), (10, 20), (10, 20), (10, 20)];
        let second = [(0, 0), (0, 0), (30, 80), (35, 20), (0, 0), (0, 0)];
        let times = [0, 1, 3, 6, 8, 10];
        let (mut first_ns, mut second_ns) = (0, 0);
        let scans = (0..6).map(|turn| {
            // The first 50 apps are bigger than the rest in every way.
            let big = (1_000..1_050).map(|n| with_cpu(turn as u64 * 100 * MS, app(n, 40 * MB)));
            let mut processes: Vec<_> = big.collect();

            let ((mb, ms), (second_mb, second_ms)) = (first[turn], second[turn]);
            first_ns += ms * MS;
            second_ns += second_ms * MS;
            let mut first = with_cpu(first_ns, app(1_050, mb * MB));
            first.footprint.as_mut().unwrap().source = Source::Ledger;
            processes.push(first);
            if (2..4).contains(&turn) {
                let second = with_cpu(second_ns, app(1_051, second_mb * MB));
                processes.push(started_at(START + 2, second));
            }
            processes.push(unreadable(app(1_052, 0)));
            processes.extend((1_053..1_160).map(|n| app(n, 0)));
            processes.extend((2_000..2_151).map(|n| session(n, 0)));
            processes.extend((3_000..3_151).map(big_single));
            scan(START + times[turn], processes)
        });
        let summary = summary_with(scans.collect(), |pid, step| match (pid, step) {
            (1_000..1_050, 0) => credited(1_000, 1),
            (1_050, 0) => credited(5, 90),
            (1_050, 1) => credited(7, 80),
            (1_050, 2) => Some(FoundCpu::SetAside { ns: 11 }),
            (1_050, 3) | (1_052, _) => None,
            _ => credited(0, 1),
        });

        // 50 apps and 50 single processes. None of the sessions did anything.
        assert_eq!(summary.workloads.len(), 100);
        assert_eq!((&summary.other, &summary.unmeasured), (&None, &None));
        let rest = summary.rest.as_ref().unwrap();
        assert_eq!((rest.sessions, rest.apps, rest.singles), (151, 110, 101));

        let totals = &rest.totals;
        assert_eq!(totals.most_processes, 151 + 110 + 101);
        assert_eq!((totals.listed_scans, totals.listed_ns), (5, 10 * SECOND));
        assert_eq!(totals.unconfirmed_exits, 1);
        assert_eq!(
            (totals.cpu.ns, totals.cpu.measured_ns),
            (220 * MS, 10 * SECOND)
        );
        // 100 ms in 2 s, while both ran.
        assert_eq!(totals.cpu.peak_cores, Some(0.05));
        // The single processes have 5,050 MB in every scan.
        assert_eq!(
            (totals.memory.sum, totals.memory.measured_scans),
            ((135 + 5 * 5_050) * MB, 5)
        );
        assert_eq!(totals.memory.peak, Some((45 + 5_050) * MB));
        // One of them couldn't be read in any scan.
        for readings in [&totals.cpu.readings, &totals.memory.readings] {
            assert_eq!((readings.taken, readings.expected), (1_802, 1_807));
        }
        assert_eq!(totals.cpu.readings.sources, [Source::PidRusage]);
        assert_eq!(totals.memory.readings.sources.len(), 2);
        let expected = FoundTotals {
            credited_ns: 12,
            credited_since_awake_ns: Some(80),
            set_aside_ns: 11,
            unknown: 6,
        };
        assert_eq!(totals.found_cpu, expected);

        // Together with the rows that stayed, it's still everything.
        let rows = summary.workloads.values().chain([totals]);
        let cpu: u64 = rows.clone().map(|row| row.cpu.ns).sum();
        assert_eq!(cpu, 50 * 500 * MS + 220 * MS);
        // Nobody needs the single steps anymore.
        assert!(rows.map(|row| row.steps.capacity()).all(|room| room == 0));
    }

    fn minutes(scans: impl IntoIterator<Item = Scan>) -> Vec<Summary> {
        let mut history = new_history();
        let ended = |scan| history.add_scan(scan).unwrap().minute;
        scans.into_iter().filter_map(ended).collect()
    }

    /// Scans 2 s apart that make one minute, where `processes` gets the number of the scan and
    /// that of its window. The first scan is before the first window.
    fn one_minute(processes: impl Fn(u64, u64) -> Vec<ProcessSample>) -> Vec<Scan> {
        let window = |turn: u64| turn.saturating_sub(1) / 5;
        let scans = (0..31).map(|turn| scan(START + 2 * turn, processes(turn, window(turn))));
        scans.collect()
    }

    #[test]
    fn uneven_windows_are_not_averaged_evenly() {
        // 2 cores for 10 s, then 1 core for 14 s. Then the Mac sleeps.
        let mut scans = vec![
            scan(START, vec![process(BUILD, 10, 0, 9 * GB)]),
            scan(START + 5, vec![process(BUILD, 10, 10, GB)]),
            scan(START + 10, vec![process(BUILD, 10, 20, 2 * GB)]),
            scan(START + 24, vec![process(BUILD, 10, 34, 6 * GB)]),
            scan(START + 26, vec![process(BUILD, 10, 36, GB)]),
        ];
        scans[4].time.total_ns += 600 * SECOND;
        let [minute] = minutes(scans).try_into().unwrap();
        assert_eq!((minute.windows, minute.covered_ns()), (2, 24 * SECOND));
        assert_eq!((minute.steps, minute.continuous_steps), (3, 0));
        assert_eq!(minute.longest_step_ns, 14 * SECOND);

        let build = &minute.workloads[&build()];
        assert_eq!(build.cpu.average_cores(), Some(34.0 / 24.0));
        assert_eq!(build.cpu.peak_cores, Some(2.0));
        // Over three scans. The averages of the windows are 1.5 and 6 GB.
        assert_eq!(build.memory.average(), Some(3e9));
        assert_eq!(build.memory.peak, Some(6 * GB));
    }

    #[test]
    fn a_minute_can_have_more_or_fewer_than_six_windows() {
        // Seconds between scans, then the windows and the seconds they should give.
        for (step, windows, seconds) in [(2, 6, 60), (3, 7, 63), (4, 5, 60), (11, 5, 55)] {
            let scans = (0..=2 * seconds / step)
                .map(|turn| scan(START + step * turn, vec![process(BUILD, 10, turn, GB)]));
            let minutes = minutes(scans);
            assert_eq!(minutes.len(), 2, "{step} s");
            assert_eq!(minutes[0].start.awake_ns, START * SECOND);
            assert_eq!(minutes[0].end, minutes[1].start);
            for minute in minutes {
                assert_eq!(minute.windows, windows, "{step} s");
                assert_eq!(minute.covered_ns(), seconds * SECOND);
                assert_eq!(minute.interrupted_by, None);
                let row = &minute.workloads[&build()];
                assert_eq!((row.windows, row.listed_ns), (windows, seconds * SECOND));
                assert_eq!(row.cpu.ns, seconds / step * SECOND);
            }
        }
    }

    #[test]
    fn a_minute_equals_its_scans_added_up_directly() {
        let mut scans = one_minute(|turn, window| {
            // They peak at different times, in different windows.
            let first = if turn == 7 { 5 * GB } else { GB };
            let second = if turn == 18 { 4 * GB } else { GB };
            let mut flaky = process(BUILD, 11, turn * turn / 40, second);
            if turn % 7 == 3 {
                flaky.cpu_ns = None;
            }
            if turn % 11 == 4 {
                flaky.footprint = None;
            }
            let mut processes = vec![process(BUILD, 10, turn, first), flaky];
            processes.push(unreadable(process(BUILD, 12, 0, 0)));
            processes.push(process("/usr/libexec/helper", 40, turn, GB));
            // Only in the second and third window, and gone before the third one ends.
            if (1..3).contains(&window) && turn < 13 {
                processes.push(process("/bin/zsh", 7, turn, GB));
            }
            processes
        });
        scans[14].took = Duration::from_millis(300);
        // Long enough to show, without changing which scans are in which window.
        scans[23].time.awake_ns += SECOND;
        scans[23].time.total_ns += SECOND;

        let mut history = new_history();
        let mut summaries = Summaries::new();
        let mut direct = Summary::starting_at(&scans[0].time);
        let mut minute = None;
        for (turn, scan) in scans.iter().enumerate() {
            if turn == 9 {
                history.add_failed(None);
            }
            let listed_before = history.summaries().listed.clone();
            let mut added = history.add_scan(scan.clone()).unwrap();
            if let Some(usage) = &mut added.usage {
                let id = scan.processes[0].id;
                let found = match turn {
                    12 => credited(5, 90),
                    27 => credited(7, 80),
                    3 | 28 => Some(FoundCpu::SetAside { ns: 11 }),
                    16 => None,
                    _ => credited(0, 1),
                };
                usage.found_cpu.insert(id, found);
                let Gap::Awake { awake_ns } = usage.interval.gap else {
                    unreachable!()
                };
                direct.add_step(awake_ns, scan, &added.groups, usage, &listed_before);
                direct.contention.add_step(usage.contention.as_ref(), None);
            }
            assert_eq!(minute, None);
            let ended = summaries.add_scan(scan, &added.groups, added.usage.as_ref());
            minute = ended.minute;
        }

        direct.windows = 6;
        for (group, row) in &mut direct.workloads {
            row.steps.clear();
            row.windows = if *group == single(7) { 2 } else { 6 };
        }
        // So that this test can't pass by comparing nothing.
        let row = &direct.workloads[&build()];
        assert_eq!(row.memory.peak, Some(6 * GB));
        assert!(!row.cpu.readings.is_complete() && !row.memory.readings.is_complete());
        let expected = (12, Some(80), 22);
        let found = &row.found_cpu;
        assert_eq!(
            (
                found.credited_ns,
                found.credited_since_awake_ns,
                found.set_aside_ns
            ),
            expected
        );
        assert!(found.unknown > 1);
        assert_eq!(direct.workloads[&single(7)].unconfirmed_exits, 1);
        assert_eq!((direct.slow_scans, direct.missed.failed), (1, 1));
        assert_eq!(direct.longest_step_ns, 3 * SECOND);
        // One step had a missed scan.
        assert_eq!(direct.contention.measured_steps, 29);
        assert_eq!(minute, Some(direct));
    }

    #[test]
    fn sleep_ends_a_minute_even_between_windows() {
        // The Mac sleeps in the middle of the second window, or just as it ended.
        for (last, ends_window) in [(8, true), (10, false)] {
            let mut scans = quiet(0..last + 32);
            for scan in &mut scans[last as usize + 1..] {
                scan.time.total_ns += 600 * SECOND;
            }
            let times: Vec<_> = scans.iter().map(|scan| scan.time.clone()).collect();
            let mut history = new_history();
            let mut ended = Vec::new();
            for (turn, scan) in (0..).zip(scans) {
                let added = history.add_scan(scan).unwrap();
                if let Some(minute) = added.minute {
                    ended.push((turn, added.summary.is_some(), minute));
                }
            }
            let [first, second] = ended.try_into().unwrap();

            let (turn, with_window, minute) = first;
            assert_eq!((turn, with_window), (last + 1, ends_window));
            assert_eq!(
                (&minute.start, &minute.end),
                (&times[0], &times[last as usize])
            );
            assert_eq!(minute.windows, 2);
            assert!(matches!(
                minute.interrupted_by.unwrap().gap,
                Gap::Slept { .. }
            ));
            assert_eq!(minute.workloads[&single(7)].cpu.ns, last * SECOND);

            // The CPU from around the sleep is in neither.
            let (_, _, minute) = second;
            assert_eq!(minute.start, times[last as usize + 1]);
            assert_eq!((minute.windows, minute.interrupted_by), (6, None));
            assert_eq!(minute.workloads[&single(7)].cpu.ns, 30 * SECOND);
        }
    }

    #[test]
    fn other_interruptions_end_a_minute_once() {
        let mut scans = quiet(0..12);
        scans[4].core_count = NonZeroU32::new(4).unwrap();
        // Both steps around this one are broken, with nothing in between.
        scans[8].time.boot_id = None;
        let minutes = minutes(scans);
        let lengths: Vec<_> = minutes.iter().map(Summary::covered_ns).collect();
        // The core count changes back right away, which leaves a minute without any steps.
        assert_eq!(lengths, [6 * SECOND, 4 * SECOND]);
        let gaps = minutes.iter().map(|m| m.interrupted_by.unwrap().gap);
        let awake = Gap::Awake {
            awake_ns: 2 * SECOND,
        };
        assert_eq!(Vec::from_iter(gaps), [awake, Gap::UnknownBoot]);
    }

    #[test]
    fn a_minute_shows_in_how_many_windows_a_workload_had_its_row() {
        let scans = one_minute(|_, window| {
            // Big in two of the windows, and in `other` for the rest.
            let footprint = if window % 3 == 0 { GB } else { 10 * MB };
            let mut processes = vec![process("/bin/zsh", 7, 0, footprint)];
            if window < 2 {
                processes.push(process(BUILD, 10, 0, GB));
                processes.push(process(BUILD, 11, 0, GB));
            }
            if window == 4 {
                processes.push(process(BUILD, 12, 0, GB));
            }
            if window < 5 {
                processes.push(unreadable(process("/opt/secret", 8, 0, 0)));
            }
            processes
        });
        let [minute] = minutes(scans).try_into().unwrap();
        assert_eq!((minute.windows, minute.workloads.len()), (6, 2));

        let zsh = &minute.workloads[&single(7)];
        assert_eq!((zsh.windows, zsh.listed_scans), (2, 10));
        assert_eq!((zsh.memory.sum, zsh.memory.measured_scans), (10 * GB, 10));
        let other = minute.other.unwrap();
        assert_eq!((other.windows, other.listed_scans), (4, 20));
        assert_eq!(other.memory.sum, 20 * 10 * MB);
        assert_eq!(other.most_processes, 1);

        // Three different processes, but never more than two at once.
        let build = &minute.workloads[&build()];
        assert_eq!((build.windows, build.most_processes), (3, 2));
        assert_eq!(build.listed_ns, 30 * SECOND);

        let unmeasured = minute.unmeasured.unwrap();
        assert_eq!((unmeasured.windows, unmeasured.listed_scans), (5, 25));
        assert_eq!(unmeasured.cpu.readings.expected, 25);
        assert_eq!(unmeasured.memory.average(), None);
        assert_eq!(minute.rest, None);
    }

    #[test]
    fn a_minute_adds_up_rest_but_not_how_many_were_in_it() {
        let scans = one_minute(|_, window| match window {
            1 => {
                let apps = (1_000..1_160).map(|n| app(n, 20 * MB));
                apps.chain((3_000..3_152).map(big_single)).collect()
            }
            3 => {
                let apps = (1_000..1_151).map(|n| app(n, 30 * MB));
                apps.chain((2_000..2_151).map(|n| session(n, 0))).collect()
            }
            5 => {
                let sessions = (2_000..2_152).map(|n| session(n, 0));
                sessions.chain((3_000..3_151).map(big_single)).collect()
            }
            _ => Vec::new(),
        });
        let [minute] = minutes(scans).try_into().unwrap();
        let rest = minute.rest.unwrap();
        // The most in one window, each from whichever had more.
        assert_eq!((rest.sessions, rest.apps, rest.singles), (152, 110, 102));
        let totals = rest.totals;
        assert_eq!((totals.windows, totals.listed_scans), (3, 15));
        // 110 apps and 102 single processes, then 101 apps and 151 sessions, then 152 sessions and
        // 101 single processes.
        assert_eq!(totals.most_processes, 253);
        let (first, second, third) = (110 * 20 + 102 * 50, 101 * 30, 101 * 50);
        assert_eq!(totals.memory.sum, 5 * (first + second + third) * MB);
        assert_eq!(totals.memory.peak, Some(first * MB));
        assert_eq!(totals.memory.readings.taken, 5 * (212 + 252 + 253));

        // An app that kept its row in both windows isn't counted twice either.
        assert_eq!(minute.workloads.len(), 100);
        let kept = AppId::Folder("/Applications/1000.app".into());
        assert_eq!(minute.workloads[&Group::App(kept)].windows, 2);
    }

    #[test]
    fn replay_keeps_the_same_rows_when_they_tie() {
        // Listed backwards, so the order of the scan can't settle it either.
        let numbers = || (0..200).rev();
        let apps = numbers().map(|n| app(1_000 + n, 20 * MB));
        let sessions = numbers().map(|n| session(2_000 + n, 20 * MB));
        let singles = numbers().map(|n| big_single(3_000 + n));
        let processes: Vec<_> = apps.chain(sessions).chain(singles).collect();
        let mut history = new_history();
        let scans = one_minute(|_, _| processes.clone());
        let live: Vec<_> = scans
            .into_iter()
            .map(|scan| history.add_scan(scan).unwrap())
            .map(|added| (added.summary, added.minute))
            .collect();
        let minute = live[30].1.as_ref().unwrap();
        assert_eq!(minute.windows, 6);

        let mut pids: Vec<_> = minute
            .workloads
            .keys()
            .filter_map(|group| match group {
                Group::Session(session) => Some(session.root.pid),
                Group::Single(id) => Some(id.pid),
                Group::App(_) | Group::System => None,
            })
            .collect();
        pids.sort_unstable();
        assert_eq!(pids, Vec::from_iter((2_000..2_050).chain(3_000..3_050)));
        assert_eq!(apps_kept(minute), Vec::from_iter(1_000..1_050));

        let mut summaries = Summaries::new();
        let first = history.ring().scans().next().unwrap().unwrap();
        summaries.add_scan(&first.scan, &first.groups, None);
        let replayed = history.ring().replay().map(Result::unwrap);
        let again = replayed
            .map(|r| summaries.add_scan(&r.scan, &r.groups, Some(&r.usage)))
            .map(|ended| (ended.window, ended.minute));
        assert_eq!(Vec::from_iter(again), live[1..]);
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
    fn a_minute_adds_up_the_mac() {
        // One core is busy until 25 s, then both are. The sample at 30 s is the last for 7 s.
        let mut samples: Vec<_> = (0..=60)
            .filter(|s| !(31..37).contains(s))
            .map(|s| sample(10 * s, [s as u32, s.saturating_sub(25) as u32], s))
            .collect();
        samples[14].pressure = Some(Pressure::Critical);
        samples[20].pressure = None;
        let mut history = new_history();
        let mut samples = samples.into_iter().peekable();
        let mut minute = None;
        for scan in quiet(0..31) {
            let is_before = |s: &SystemSample| s.time.awake_ns <= scan.time.awake_ns;
            while let Some(sample) = samples.next_if(is_before) {
                history.add_system_sample(sample).unwrap();
            }
            minute = history.add_scan(scan).unwrap().minute;
        }
        let expected = MacUse {
            samples: 54,
            start_awake_ns: Some(START * SECOND),
            end_awake_ns: Some((START + 60) * SECOND),
            longest_gap_ns: 7 * SECOND,
            cpu_ns: 95 * SECOND,
            cpu_measured_ns: 60 * SECOND,
            peak_cores: Some(2.0),
            swapped_in: 60 * PAGE,
            swapped_out: 120 * PAGE,
            compressed: 180 * PAGE,
            decompressed: 240 * PAGE,
            memory_measured_ns: 60 * SECOND,
            worst_pressure: Some(Pressure::Critical),
            pressure_samples: 53,
            swap_used: Some(60),
        };
        assert_eq!(minute.unwrap().mac, expected);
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

    #[test]
    fn a_process_that_ledger_starts_or_stops_measuring_has_no_rate_in_between() {
        // Our own call and ledger's can't be subtracted either.
        let summary = only_summary(vec![
            scan(START, vec![unreadable(process(BUILD, 10, 0, 0))]),
            scan(START + 2, vec![hidden(BUILD, 10, 50, GB)]),
            scan(START + 4, vec![hidden(BUILD, 10, 52, GB)]),
            scan(START + 6, vec![unreadable(process(BUILD, 10, 0, 0))]),
            scan(START + 8, vec![hidden(BUILD, 10, 56, GB)]),
            scan(START + 10, vec![process(BUILD, 10, 90, GB)]),
        ]);
        let build = &summary.workloads[&build()];
        assert_eq!(
            (build.cpu.ns, build.cpu.measured_ns),
            (2 * SECOND, 2 * SECOND)
        );
        assert_eq!(
            (build.cpu.readings.taken, build.cpu.readings.expected),
            (1, 5)
        );
        assert_eq!(build.memory.readings.taken, 4);
    }

    #[test]
    fn the_ledger_check_goes_from_the_last_scan_into_every_summary() {
        let state = |memory, cpu| LedgerState { memory, cpu };
        let (unchecked, passed, failed) = (
            LedgerCheck::Unchecked,
            LedgerCheck::Passed,
            LedgerCheck::Failed,
        );
        let mut history = new_history();
        let (mut windows, mut minutes) = (Vec::new(), Vec::new());
        for turn in 0..=30 {
            let ledger = match turn {
                0..=4 => state(unchecked, unchecked),
                5..=28 => state(passed, unchecked),
                _ => state(passed, failed),
            };
            let scan = Scan {
                ledger,
                ..scan(START + 2 * turn, vec![process(BUILD, 10, turn, GB)])
            };
            let added = history.add_scan(scan).unwrap();
            windows.extend(added.summary);
            minutes.extend(added.minute);
        }
        let found: Vec<_> = windows.iter().map(|window| window.ledger).collect();
        assert_eq!(found[..5], [state(passed, unchecked); 5]);
        assert_eq!(found[5], state(passed, failed));
        assert_eq!(minutes[0].ledger, state(passed, failed));
        let stored = history.ring().scans().last().unwrap().unwrap();
        assert_eq!(stored.scan.ledger, state(passed, failed));
    }

    #[test]
    fn unaccounted_cpu_is_what_no_row_has() {
        // Two processes with their own row, and small ones that are put together. They use two
        // cores and a tenth, and the Mac was busy with 3.5.
        let mut summary = only_summary(
            (0..6)
                .map(|turn| {
                    let mut small = process("/usr/local/bin/small", 12, 0, 1);
                    small.cpu_ns = reading(turn * SECOND / 5);
                    let processes = vec![
                        process(BUILD, 10, 2 * turn, GB),
                        hidden("/usr/libexec/helper", 11, 2 * turn, GB),
                        small,
                    ];
                    scan(START + 2 * turn, processes)
                })
                .collect(),
        );
        // Nothing says how busy the Mac was.
        assert_eq!(summary.unaccounted_cores(), None);

        summary.mac.cpu_ns = 28 * SECOND;
        summary.mac.cpu_measured_ns = 8 * SECOND;
        let unaccounted = summary.unaccounted_cores().unwrap();
        assert!((unaccounted - 1.4).abs() < 1e-9, "{unaccounted}");

        // The two are measured differently, so the processes can come out higher.
        summary.mac.cpu_ns = 8 * SECOND;
        assert_eq!(summary.unaccounted_cores(), Some(0.0));

        // Too little of the time.
        summary.mac.cpu_measured_ns = 4 * SECOND;
        assert_eq!(summary.unaccounted_cores(), None);
    }

    /// One process that keeps a core busy, on a Mac with two. Its threads were ready to run for
    /// this long since the first scan.
    fn waiting(seconds: u64, runnable_seconds: u64) -> Scan {
        let mut process = process(BUILD, 10, seconds - START, GB);
        process.scheduling = Some(crate::process::Scheduling {
            runnable_ns: runnable_seconds * SECOND,
            low_priority_ns: 0,
        });
        Scan {
            core_count: NonZeroU32::new(2).unwrap(),
            ..scan(seconds, vec![process])
        }
    }

    #[test]
    fn contention_is_judged_step_by_step_and_carried_into_minutes() {
        let mut history = new_history();
        let (mut windows, mut minutes) = (Vec::new(), Vec::new());
        let mut busy = [0, 0];
        for turn in 0..=30 {
            // Both cores are full in the first three steps of every window. The process has to
            // wait in the third and fourth, so only the third counts.
            let step = (turn + 4) % 5;
            if turn > 0 && step < 3 {
                busy = busy.map(|busy| busy + 2);
            }
            // The last window has no samples to say how busy the Mac was.
            if turn <= 25 {
                let sample = sample(turn * 20, busy, 0);
                history.add_system_sample(sample).unwrap();
            }
            // 2 s in a normal step, and 10 s in those two.
            let waits = (1..=turn).filter(|turn| (turn + 4) % 5 == 2 || (turn + 4) % 5 == 3);
            let runnable = 2 * turn + 8 * waits.count() as u64;
            let scan = waiting(START + 2 * turn, runnable);
            let added = history.add_scan(scan).unwrap();
            windows.extend(added.summary);
            minutes.extend(added.minute);
        }

        assert_eq!(windows.len(), 6);
        for window in &windows[..5] {
            let contention = &window.contention;
            assert_eq!((contention.measured_steps, contention.judged_steps), (5, 5));
            assert_eq!(contention.contended_steps, 1);
            assert_eq!(contention.highest_slowdown, Some(5.0));
            assert_eq!(
                (contention.total.counted, contention.total.cpu_ns),
                (5, 10 * SECOND)
            );
            // The whole window's slowdown comes from its amounts.
            assert_eq!(contention.total.runnable_ns, 26 * SECOND);
            assert_eq!(contention.total.slowdown(), Some(2.6));
        }
        // The amounts are still there, but nobody can say whether the Mac was full.
        let last = &windows[5].contention;
        assert_eq!((last.measured_steps, last.judged_steps), (5, 0));
        assert_eq!(
            (last.contended_steps, last.highest_slowdown),
            (0, Some(5.0))
        );

        let [minute] = minutes.try_into().unwrap();
        let contention = &minute.contention;
        assert_eq!(
            (contention.measured_steps, contention.judged_steps),
            (30, 25)
        );
        assert_eq!(
            (contention.contended_steps, contention.total.counted),
            (5, 30)
        );
        assert_eq!(contention.total.runnable_ns, 6 * 26 * SECOND);

        // The ring kept each step's result, though not what it was made from.
        let replayed: Vec<_> = history.ring().replay().map(Result::unwrap).collect();
        let slowdowns = replayed.iter().take(5);
        let slowdowns = slowdowns.map(|r| r.usage.contention.unwrap().slowdown().unwrap());
        assert_eq!(slowdowns.collect::<Vec<_>>(), [1.0, 1.0, 5.0, 5.0, 1.0]);
        assert_eq!(replayed[0].scan.processes[0].scheduling, None);
    }

    #[test]
    fn a_step_with_a_missed_scan_has_no_contention() {
        let mut history = new_history();
        history.add_scan(waiting(START, 0)).unwrap();
        history.add_scan(waiting(START + 2, 2)).unwrap();
        history.add_failed(None);
        history.add_scan(waiting(START + 6, 20)).unwrap();
        for seconds in [8, 10] {
            history
                .add_scan(waiting(START + seconds, 20 + seconds))
                .unwrap();
        }
        let last = history.add_scan(waiting(START + 12, 40)).unwrap();
        let window = history.summaries().minute.clone().unwrap();
        assert!(last.usage.unwrap().contention.is_some());
        assert_eq!((window.steps, window.contention.measured_steps), (4, 3));
        // 2 to 6 s isn't in here.
        assert_eq!(window.contention.total.cpu_ns, 6 * SECOND);
    }
}
