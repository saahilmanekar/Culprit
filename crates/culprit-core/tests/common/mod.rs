//! Simulated, not measured: random families of processes, where we know exactly how much CPU
//! was really used.

use culprit_core::clock::Timestamp;
use culprit_core::process::{LedgerState, ProcessId, ProcessSample, Reading, Scan, Source};
use std::collections::BTreeMap;
use std::num::NonZeroU32;
use std::time::{Duration, SystemTime};

pub const MS: u64 = 1_000_000;
const STEP_NS: u64 = 10 * MS;
const LAUNCHD: i32 = 1;
const ROOT: i32 = 2;

/// What can go wrong in a run. The numbers are chances from 0 to 100.
#[derive(Clone, Copy, Default)]
pub struct Trouble {
    pub skipped_scan: u64,
    pub sleep: u64,
    pub orphan: bool,
    pub unreadable_child: u64,
    pub failed_reading: u64,
    pub missed_process: u64,
}

/// A small random number generator, so every run can be repeated from its seed.
pub struct Random(u64);

impl Random {
    pub fn below(&mut self, limit: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % limit
    }

    pub fn chance(&mut self, percent: u64) -> bool {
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

pub struct World {
    pub random: Random,
    pub trouble: Trouble,
    pub awake_ns: u64,
    pub asleep_ns: u64,
    next_pid: i32,
    processes: BTreeMap<i32, Process>,
    /// All CPU used so far, after each step.
    real_ns: Vec<(u64, u64)>,
    pub winding_down: bool,
    /// Nothing runs while the last scan reads it, so the totals can match exactly.
    pub frozen: bool,
}

impl World {
    pub fn new(seed: u64, trouble: Trouble) -> Self {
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

    pub fn used_by_now(&self) -> u64 {
        self.real_ns.last().unwrap().1
    }

    #[allow(dead_code, reason = "not every test file needs it")]
    pub fn used_before(&self, awake_ns: u64) -> u64 {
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
    pub fn step(&mut self) {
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
    pub fn scan(&mut self) -> Scan {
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
            // `ledger` measures half of the others, but not their children.
            let from_ledger = |value| {
                (!process.readable && pid % 2 == 0 && !failed).then_some(Reading {
                    value,
                    source: Source::Ledger,
                })
            };
            processes.push(ProcessSample {
                id,
                started_awake_ns: process.readable.then_some(started_ns),
                parent_pid,
                user_id: 501,
                name: String::new(),
                // Some of them are agents or apps, wherever they are in the family.
                path: process.zombie_for.is_none().then(|| match pid % 7 {
                    3 => "/usr/local/bin/claude".to_string(),
                    4 => "/Applications/Some.app/Contents/MacOS/Some".to_string(),
                    5 => format!("/Users/me/{pid}.app/Contents/MacOS/No ID"),
                    6 => "/usr/libexec/helper".to_string(),
                    _ => "/bin/zsh".to_string(),
                }),
                zombie: process.zombie_for.is_some(),
                // Any number that changes will do.
                footprint: reading(process.own_ns / 10 + 1)
                    .or(from_ledger(process.own_ns / 10 + 1)),
                cpu_ns: reading(process.own_ns).or(from_ledger(process.own_ns)),
                children_cpu_ns: reading(process.children_ns),
                scheduling: None,
            });
        }
        Scan {
            time,
            took: Duration::from_millis(5),
            core_count: NonZeroU32::new(1_000).unwrap(),
            processes,
            exited_during,
            ledger: LedgerState::default(),
        }
    }
}
