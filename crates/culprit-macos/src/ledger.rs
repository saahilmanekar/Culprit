//! `ledger` is the only macOS call we know that measures other users' processes without root.
//! Apple doesn't document it, so any update could change or remove it. That's why it's only used
//! after it gave the same as `proc_pid_rusage` on the user's own processes, and everything else
//! works without it.

use crate::process::timebase;
use culprit_core::process::{LedgerCheck, LedgerState, ProcessId};
use std::collections::HashMap;
use std::ffi::c_int;
use std::time::{Duration, Instant};

/// The number macOS has for `ledger`.
pub const CALL: c_int = 373;
const READ_PROCESS: c_int = 1;
const LIST_NAMES: c_int = 2;

/// macOS 15 has 66 entries for each process.
const MOST_ENTRIES: usize = 256;
/// How much bigger entries can get before macOS would write past the end of our room.
const SPARE: usize = 4;

const CHECK_EVERY: Duration = Duration::from_secs(10 * 60);
/// How long to wait before looking again if a check isn't finished.
const LOOK_AGAIN: Duration = Duration::from_secs(10);

/// What a check needs before it says anything. On a quiet Mac, `ledger` was up to 0.05 s behind,
/// which is a lot of a short burst but little of this.
const ENOUGH_CPU_NS: u64 = 3_000_000_000;
const ENOUGH_PROCESSES: usize = 20;
/// Smaller ones say little, because being off by a lot is still not much memory.
const BIG_ENOUGH: u64 = 10_000_000;
/// In 10 s checks, all differences together were at most 2.1% of the CPU, and no footprint was
/// off at all.
const MOST_WRONG: f64 = 0.05;
/// How many processes have to be right. A few can change between the two calls.
const MOST_MUST_MATCH: f64 = 0.95;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Entry {
    balance: i64,
    _other: [u64; 5],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Name {
    name: [u8; 32],
    _group: [u8; 32],
    _units: [u8; 32],
}

/// What one call says about a process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Amounts {
    /// Bytes.
    pub footprint: u64,
    pub cpu_ns: u64,
}

pub struct Ledger {
    call: c_int,
    /// `None` if we can't use it.
    places: Option<Places>,
    room: Vec<Entry>,
    check: Check,
    is_checking: bool,
}

/// Where to look in the entries of a process.
struct Places {
    count: usize,
    footprint: usize,
    cpu: usize,
}

impl Ledger {
    /// `call` is always `CALL`, except in tests.
    pub fn open(call: c_int) -> Self {
        // Without this, macOS ends the whole program if it doesn't have the call.
        // SAFETY: ignoring a signal runs no code of ours.
        unsafe { libc::signal(libc::SIGSYS, libc::SIG_IGN) };

        let mut ledger = Self::unavailable();
        ledger.call = call;
        ledger.places = find_places(call);
        if ledger.places.is_some() {
            ledger.room = vec![Entry::default(); MOST_ENTRIES * SPARE];
            ledger.check.state = LedgerState {
                memory: LedgerCheck::Unchecked,
                cpu: LedgerCheck::Unchecked,
            };
        }
        ledger
    }

    pub fn unavailable() -> Self {
        Self {
            call: CALL,
            places: None,
            room: Vec::new(),
            check: Check::default(),
            is_checking: false,
        }
    }

    pub fn state(&self) -> LedgerState {
        self.check.state
    }

    /// The footprint and CPU of another user's process, but only what passed its check.
    pub fn trusted(&mut self, pid: i32) -> (Option<u64>, Option<u64>) {
        let LedgerState { memory, cpu } = self.state();
        if memory != LedgerCheck::Passed && cpu != LedgerCheck::Passed {
            return (None, None);
        }
        let Some(found) = self.read(pid) else {
            return (None, None);
        };
        (
            (memory == LedgerCheck::Passed).then_some(found.footprint),
            (cpu == LedgerCheck::Passed).then_some(found.cpu_ns),
        )
    }

    pub fn start_scan(&mut self, now: Instant) {
        self.is_checking = self.places.is_some() && self.check.is_due(now);
    }

    /// Takes what `proc_pid_rusage` just said about one of the user's own processes.
    pub fn compare(&mut self, id: ProcessId, usual: Amounts) {
        if self.is_checking
            && let Some(ledger) = self.read(id.pid)
        {
            self.check.pairs.insert(id, Pair { usual, ledger });
        }
    }

    pub fn finish_scan(&mut self, now: Instant) {
        if self.is_checking {
            self.check.finish(now);
        }
    }

    fn read(&mut self, pid: i32) -> Option<Amounts> {
        let places = self.places.as_ref()?;
        let mut count = MOST_ENTRIES as i64;
        // SAFETY: macOS writes at most `count` entries, and there's room for four times as much.
        // It also writes how many there were into `count`.
        let result = unsafe {
            libc::syscall(
                self.call,
                READ_PROCESS,
                libc::c_long::from(pid),
                self.room.as_mut_ptr(),
                &raw mut count,
            )
        };
        if result != 0 || count != places.count as i64 {
            return None;
        }
        // The CPU is in clock ticks, although macOS calls them nanoseconds.
        let timebase = timebase();
        let ticks = u64::try_from(self.room[places.cpu].balance).ok()?;
        let cpu_ns = u128::from(ticks) * u128::from(timebase.numer) / u128::from(timebase.denom);
        Some(Amounts {
            footprint: u64::try_from(self.room[places.footprint].balance).ok()?,
            cpu_ns: u64::try_from(cpu_ns).ok()?,
        })
    }
}

/// Asks macOS which entries there are. `None` if it can't say, or the ones we need aren't there.
fn find_places(call: c_int) -> Option<Places> {
    let empty = Name {
        name: [0; 32],
        _group: [0; 32],
        _units: [0; 32],
    };
    let mut names = vec![empty; MOST_ENTRIES * SPARE];
    let mut count = MOST_ENTRIES as i64;
    // SAFETY: the same as in `read`, but with names.
    let result = unsafe {
        libc::syscall(
            call,
            LIST_NAMES,
            names.as_mut_ptr(),
            &raw mut count,
            std::ptr::null_mut::<libc::c_void>(),
        )
    };
    let count = usize::try_from(count).ok()?;
    if result != 0 || count >= MOST_ENTRIES {
        return None;
    }
    let place_of = |wanted: &str| {
        names[..count].iter().position(|entry| {
            let name = entry.name.split(|byte| *byte == 0).next();
            name == Some(wanted.as_bytes())
        })
    };
    Some(Places {
        count,
        footprint: place_of("phys_footprint")?,
        cpu: place_of("cpu_time")?,
    })
}

/// Compares `ledger` with `proc_pid_rusage`, on processes both can read.
///
/// For CPU, it compares what was used since the check began. `ledger`'s totals since a process
/// started can be far too low, but the differences are right.
#[derive(Default)]
struct Check {
    state: LedgerState,
    /// From this scan.
    pairs: HashMap<ProcessId, Pair>,
    /// From the scan this check began with.
    first: Option<HashMap<ProcessId, Pair>>,
    /// `None` means right away.
    due: Option<Instant>,
}

#[derive(Debug, Clone, Copy)]
struct Pair {
    usual: Amounts,
    ledger: Amounts,
}

impl Check {
    fn is_due(&self, now: Instant) -> bool {
        self.due.is_none_or(|due| now >= due)
    }

    fn finish(&mut self, now: Instant) {
        let pairs = std::mem::take(&mut self.pairs);
        let memory = memory_matches(&pairs);
        note(&mut self.state.memory, memory);

        // Until there's enough CPU to compare, the first scan stays, so it adds up.
        let cpu = self.first.as_ref().and_then(|f| cpu_matches(f, &pairs));
        note(&mut self.state.cpu, cpu);
        if cpu.is_some() {
            self.first = None;
        } else {
            self.first.get_or_insert(pairs);
        }
        let is_done = memory.is_some() && cpu.is_some();
        self.due = Some(now + if is_done { CHECK_EVERY } else { LOOK_AGAIN });
    }
}

/// `None` if we couldn't tell, which changes nothing. It isn't a pass.
fn note(state: &mut LedgerCheck, matches: Option<bool>) {
    match matches {
        Some(false) => *state = LedgerCheck::Failed,
        Some(true) if *state == LedgerCheck::Unchecked => *state = LedgerCheck::Passed,
        _ => {}
    }
}

fn memory_matches(pairs: &HashMap<ProcessId, Pair>) -> Option<bool> {
    let big = pairs.values().filter(|p| p.usual.footprint >= BIG_ENOUGH);
    let (mut compared, mut right) = (0, 0);
    for Pair { usual, ledger } in big {
        compared += 1;
        let difference = usual.footprint.abs_diff(ledger.footprint) as f64;
        right += usize::from(difference <= usual.footprint as f64 * MOST_WRONG);
    }
    let is_enough = compared >= ENOUGH_PROCESSES;
    is_enough.then_some(right as f64 >= compared as f64 * MOST_MUST_MATCH)
}

fn cpu_matches(first: &HashMap<ProcessId, Pair>, now: &HashMap<ProcessId, Pair>) -> Option<bool> {
    let (mut used_ns, mut wrong_ns) = (0, 0.0);
    for (id, now) in now {
        let Some(first) = first.get(id) else { continue };
        let Some(usual) = now.usual.cpu_ns.checked_sub(first.usual.cpu_ns) else {
            continue;
        };
        used_ns += usual;
        // Added up for each process, so too much for one can't make up for too little for
        // another. Going backward is always wrong.
        let ledger = now.ledger.cpu_ns.checked_sub(first.ledger.cpu_ns);
        wrong_ns += ledger.map_or(f64::INFINITY, |ledger| ledger.abs_diff(usual) as f64);
    }
    (used_ns >= ENOUGH_CPU_NS).then_some(wrong_ns <= used_ns as f64 * MOST_WRONG)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::process::own_usage;

    const MS: u64 = 1_000_000;
    /// macOS has far fewer calls than this.
    const MISSING: c_int = 900;

    /// 30 processes, which used this much CPU each and have this footprint.
    fn pairs(usual: (u64, u64), ledger: (u64, u64)) -> HashMap<ProcessId, Pair> {
        let amounts = |(cpu_ms, footprint)| Amounts {
            footprint,
            cpu_ns: cpu_ms * MS,
        };
        let pair = Pair {
            usual: amounts(usual),
            ledger: amounts(ledger),
        };
        let id = |pid| ProcessId {
            pid,
            started_at_us: 1,
        };
        (0..30).map(|pid| (id(pid), pair)).collect()
    }

    /// Feeds it one scan after another, each this many seconds after the first.
    fn check_with(scans: &[(u64, HashMap<ProcessId, Pair>)]) -> (Check, Instant) {
        let mut check = Check {
            state: LedgerState {
                memory: LedgerCheck::Unchecked,
                cpu: LedgerCheck::Unchecked,
            },
            ..Check::default()
        };
        let start = Instant::now();
        for (seconds, pairs) in scans {
            let now = start + Duration::from_secs(*seconds);
            assert!(check.is_due(now));
            check.pairs = pairs.clone();
            check.finish(now);
        }
        (check, start)
    }

    fn states(check: &Check) -> (LedgerCheck, LedgerCheck) {
        (check.state.memory, check.state.cpu)
    }

    const MB: u64 = 1_000_000;

    #[test]
    fn passes_when_both_calls_agree() {
        // The totals since the processes started don't match, but what they used since does.
        let first = pairs((9_000, 50 * MB), (7_000, 50 * MB));
        let (check, _) = check_with(&[(0, first.clone())]);
        assert_eq!(
            states(&check),
            (LedgerCheck::Passed, LedgerCheck::Unchecked)
        );

        let later = pairs((9_200, 50 * MB), (7_196, 50 * MB));
        let (check, start) = check_with(&[(0, first), (10, later)]);
        assert_eq!(states(&check), (LedgerCheck::Passed, LedgerCheck::Passed));
        assert!(!check.is_due(start + Duration::from_secs(10 + 599)));
        assert!(check.is_due(start + Duration::from_secs(10 + 600)));
    }

    #[test]
    fn memory_and_cpu_fail_apart_and_stay_failed() {
        let first = pairs((1_000, 50 * MB), (1_000, 50 * MB));
        let slow_cpu = pairs((1_200, 50 * MB), (1_180, 50 * MB));
        let (mut check, start) = check_with(&[(0, first.clone()), (10, slow_cpu)]);
        assert_eq!(states(&check), (LedgerCheck::Passed, LedgerCheck::Failed));

        // Later checks that match don't bring it back, but memory can still fail.
        for (seconds, cpu_ms) in [(700, 2_000), (1_400, 3_000)] {
            check.pairs = pairs((cpu_ms, 50 * MB), (cpu_ms, 50 * MB));
            check.finish(start + Duration::from_secs(seconds));
            assert_eq!(states(&check), (LedgerCheck::Passed, LedgerCheck::Failed));
        }
        check.pairs = pairs((4_000, 50 * MB), (4_000, 40 * MB));
        check.finish(start + Duration::from_secs(2_100));
        assert_eq!(states(&check), (LedgerCheck::Failed, LedgerCheck::Failed));

        let small = pairs((1_000, 50 * MB), (1_000, 0));
        let (check, _) = check_with(&[(0, small), (10, pairs((1_200, 0), (1_200, 0)))]);
        assert_eq!(states(&check), (LedgerCheck::Failed, LedgerCheck::Passed));
    }

    #[test]
    fn too_little_to_compare_is_not_a_pass() {
        // 1.5 s of CPU, and nothing over 10 MB. Both would match, or be far off.
        for ledger in [(1_050, 9 * MB), (1_000, 0)] {
            let first = pairs((1_000, 9 * MB), (1_000, 9 * MB));
            let (check, start) = check_with(&[(0, first), (10, pairs((1_050, 9 * MB), ledger))]);
            let unchecked = (LedgerCheck::Unchecked, LedgerCheck::Unchecked);
            assert_eq!(states(&check), unchecked);
            assert!(!check.is_due(start + Duration::from_secs(19)));
            assert!(check.is_due(start + Duration::from_secs(20)));
        }
        assert_eq!(memory_matches(&HashMap::new()), None);
        assert_eq!(cpu_matches(&HashMap::new(), &HashMap::new()), None);

        // It starts from the same scan each time, so slow use adds up to enough.
        let used = |ms| pairs((ms, 50 * MB), (ms, 50 * MB));
        let (check, _) = check_with(&[
            (0, used(0)),
            (10, used(40)),
            (20, used(80)),
            (30, used(120)),
        ]);
        assert_eq!(states(&check), (LedgerCheck::Passed, LedgerCheck::Passed));

        // Once passed, too little to compare doesn't change that either.
        let mut state = LedgerCheck::Passed;
        note(&mut state, None);
        assert_eq!(state, LedgerCheck::Passed);
    }

    #[test]
    fn wrong_cpu_for_two_processes_does_not_cancel_out() {
        let first = pairs((0, 0), (0, 0));
        let mut now = pairs((1_000, 0), (1_000, 0));
        for (pid, wrong) in [(1, 0), (2, 2_000)] {
            let id = ProcessId {
                pid,
                started_at_us: 1,
            };
            now.get_mut(&id).unwrap().ledger.cpu_ns = wrong * MS;
        }
        assert_eq!(cpu_matches(&first, &now), Some(false));

        // Nor does a counter that goes backward.
        let first = pairs((0, 0), (5_000, 0));
        assert_eq!(
            cpu_matches(&first, &pairs((1_000, 0), (1_000, 0))),
            Some(false)
        );
    }

    // Without the safeguard, macOS would end this whole test run.
    #[test]
    fn a_missing_call_only_means_it_is_unavailable() {
        let mut ledger = Ledger::open(MISSING);
        assert_eq!(ledger.state(), LedgerState::default());

        // Also if it was there at first.
        ledger.places = Some(Places {
            count: 66,
            footprint: 1,
            cpu: 0,
        });
        ledger.room = vec![Entry::default(); MOST_ENTRIES * SPARE];
        assert_eq!(ledger.read(std::process::id() as i32), None);
        ledger.check.state.memory = LedgerCheck::Passed;
        assert_eq!(ledger.trusted(1), (None, None));
    }

    #[test]
    fn unchecked_readings_are_never_given_out() {
        let mut ledger = Ledger::open(CALL);
        for (memory, cpu) in [
            (LedgerCheck::Unchecked, LedgerCheck::Failed),
            (LedgerCheck::Passed, LedgerCheck::Unchecked),
            (LedgerCheck::Failed, LedgerCheck::Passed),
        ] {
            ledger.check.state = LedgerState { memory, cpu };
            let (footprint, cpu_ns) = ledger.trusted(1);
            assert_eq!(footprint.is_some(), memory == LedgerCheck::Passed);
            assert_eq!(cpu_ns.is_some(), cpu == LedgerCheck::Passed);
        }
    }

    // It's undocumented, so this is where a macOS update that changes it shows up.
    #[test]
    fn reads_what_the_usual_call_does() {
        let mut ledger = Ledger::open(CALL);
        let pid = std::process::id() as i32;
        let before = own_usage().unwrap();
        let first = ledger.read(pid).unwrap();
        let start = Instant::now();
        while start.elapsed() < Duration::from_millis(300) {
            std::hint::spin_loop();
        }
        let after = own_usage().unwrap();
        let last = ledger.read(pid).unwrap();

        let usual = (after.cpu - before.cpu).as_secs_f64();
        let found = (last.cpu_ns - first.cpu_ns) as f64 / 1e9;
        assert!(usual > 0.2, "only used {usual} s");
        assert!((found - usual).abs() < 0.05, "{found} s, not {usual} s");
        let footprint = after.footprint as f64;
        assert!((last.footprint as f64 / footprint - 1.0).abs() < 0.2);
    }
}
