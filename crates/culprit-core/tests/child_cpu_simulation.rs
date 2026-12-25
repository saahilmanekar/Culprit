//! Simulated, not measured: random families of processes, where we know exactly how much CPU
//! was really used. The real-Mac version is in culprit-macos/tests/child_cpu.rs.

use culprit_core::child_cpu::{ChildCpu, FoundCpu};
use culprit_core::clock::Timestamp;
use culprit_core::process::{ProcessId, ProcessSample, Reading, Scan, Source};
use std::collections::{BTreeMap, HashMap};
use std::num::NonZeroU32;
use std::time::{Duration, SystemTime};

const RUNS: u64 = 50;
const MS: u64 = 1_000_000;
const STEP_NS: u64 = 10 * MS;
const LAUNCHD: i32 = 1;
const ROOT: i32 = 2;

/// What can go wrong in a run. The numbers are chances from 0 to 100.
#[derive(Clone, Copy, Default)]
struct Trouble {
    skipped_scan: u64,
    sleep: u64,
    orphan: bool,
    unreadable_child: u64,
    failed_reading: u64,
    missed_process: u64,
}

/// A small random number generator, so every run can be repeated from its seed.
struct Random(u64);

impl Random {
    fn below(&mut self, limit: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % limit
    }

    fn chance(&mut self, percent: u64) -> bool {
        self.below(100) < percent
    }
}

struct Process {
    parent: i32,
    started_ns: u64,
    own_ns: u64,
    children_ns: u64,
    readable: bool,
    /// How many steps until its parent collects it, once it has exited.
    zombie_for: Option<u64>,
}

struct World {
    random: Random,
    trouble: Trouble,
    awake_ns: u64,
    asleep_ns: u64,
    next_pid: i32,
    processes: BTreeMap<i32, Process>,
    /// All CPU used so far, after each step.
    real_ns: Vec<(u64, u64)>,
    winding_down: bool,
    /// Nothing runs while the last scan reads it, so the totals can match exactly.
    frozen: bool,
}

impl World {
    fn new(seed: u64, trouble: Trouble) -> Self {
        let mut world = Self {
            random: Random(seed * 7_919 + 1),
            trouble,
            awake_ns: 1_000 * MS,
            asleep_ns: 0,
            next_pid: LAUNCHD,
            processes: BTreeMap::new(),
            real_ns: vec![(1_000 * MS, 0)],
            winding_down: false,
            frozen: false,
        };
        world.start(0, false);
        world.start(LAUNCHD, true);
        world
    }

    fn start(&mut self, parent: i32, readable: bool) {
        self.awake_ns += 1;
        let process = Process {
            parent,
            started_ns: self.awake_ns,
            own_ns: 0,
            children_ns: 0,
            readable,
            zombie_for: None,
        };
        self.processes.insert(self.next_pid, process);
        self.next_pid += 1;
    }

    fn used_by_now(&self) -> u64 {
        self.real_ns.last().unwrap().1
    }

    fn used_before(&self, awake_ns: u64) -> u64 {
        let steps = self.real_ns.partition_point(|(time, _)| *time <= awake_ns);
        self.real_ns[steps - 1].1
    }

    fn children_of(&self, pid: i32) -> Vec<i32> {
        let children = self.processes.iter().filter(|(_, p)| p.parent == pid);
        children.map(|(pid, _)| *pid).collect()
    }

    /// Removes a zombie and adds its CPU to its parent, as macOS does.
    fn collect(&mut self, pid: i32) {
        let gone = self.processes.remove(&pid).unwrap();
        let parent = self.processes.get_mut(&gone.parent).unwrap();
        parent.children_ns += gone.own_ns + gone.children_ns;
    }

    fn exit(&mut self, pid: i32) {
        for child in self.children_of(pid) {
            self.processes.get_mut(&child).unwrap().parent = LAUNCHD;
        }
        let delay = [0, 0, 0, 1, 10, 200][self.random.below(6) as usize];
        self.processes.get_mut(&pid).unwrap().zombie_for = Some(delay);
    }

    /// Lets everything run for 10 ms.
    fn step(&mut self) {
        let mut used_ns = self.used_by_now();
        let pids: Vec<_> = self.processes.keys().copied().collect();
        for pid in pids {
            if pid == LAUNCHD {
                continue;
            }
            let process = self.processes.get_mut(&pid).unwrap();
            if let Some(steps_left) = process.zombie_for {
                if steps_left == 0 || process.parent == LAUNCHD {
                    self.collect(pid);
                } else {
                    process.zombie_for = Some(steps_left - 1);
                }
                continue;
            }

            let cpu_ns = [0, 2 * MS, 10 * MS][self.random.below(3) as usize];
            process.own_ns += cpu_ns;
            used_ns += cpu_ns;

            let readable = process.readable;
            let (start_chance, exit_chance) = if self.winding_down { (0, 30) } else { (2, 2) };
            if self.processes.len() < 40 && self.random.chance(start_chance) {
                let hidden = self.random.chance(self.trouble.unreadable_child);
                self.start(pid, readable && !hidden);
            }
            if pid != ROOT
                && self.random.chance(exit_chance)
                && (self.trouble.orphan || self.children_of(pid).is_empty())
            {
                self.exit(pid);
            }
        }
        self.awake_ns += STEP_NS;
        self.real_ns.push((self.awake_ns, used_ns));
    }

    /// Lists every process, then reads them parents first while everything keeps running.
    fn scan(&mut self) -> Scan {
        let time = Timestamp {
            awake_ns: self.awake_ns,
            total_ns: self.awake_ns + self.asleep_ns,
            wall: SystemTime::UNIX_EPOCH,
            boot_id: Some("simulated".to_string()),
        };
        let mut listed = Vec::new();
        for (pid, process) in &self.processes {
            listed.push((*pid, process.parent, process.started_ns));
        }

        let mut processes = Vec::new();
        let mut exited_during = Vec::new();
        for (index, (pid, parent_pid, started_ns)) in listed.into_iter().enumerate() {
            if index % 8 == 7 && !self.frozen {
                self.step();
            }
            if pid > ROOT && self.random.chance(self.trouble.missed_process) {
                continue;
            }
            let id = ProcessId {
                pid,
                started_at_us: started_ns,
            };
            let Some(process) = self.processes.get(&pid) else {
                exited_during.push(id);
                continue;
            };
            let failed = self.random.chance(self.trouble.failed_reading);
            let reading = |value| {
                (process.readable && !failed).then_some(Reading {
                    value,
                    source: Source::PidRusage,
                })
            };
            processes.push(ProcessSample {
                id,
                started_awake_ns: process.readable.then_some(started_ns),
                parent_pid,
                user_id: 501,
                name: String::new(),
                path: None,
                zombie: process.zombie_for.is_some(),
                footprint: None,
                cpu_ns: reading(process.own_ns),
                children_cpu_ns: reading(process.children_ns),
            });
        }
        Scan {
            time,
            took: Duration::from_millis(5),
            core_count: NonZeroU32::new(1_000).unwrap(),
            processes,
            exited_during,
        }
    }
}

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
