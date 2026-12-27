use crate::clock::{Gap, Timestamp, gap};
use crate::cpu::started_after;
use crate::heap_size::HeapSize;
use crate::lineage::ProcessTree;
use crate::process::{ProcessId, ProcessSample, Scan};
use std::collections::{HashMap, HashSet};
use std::num::NonZeroU32;

/// Scans take a moment, so exited children can seem to use slightly more CPU than the Mac
/// has.
const CAPACITY_SLACK: f64 = 1.1;

/// CPU used by exited children that we hadn't counted while they were running.
///
/// It isn't current use: it was used some time in the past, so never add it to a rate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FoundCpu {
    /// All of it was used after `since_awake_ns`, on the same clock as `Timestamp::awake_ns`.
    ///
    /// It can still be too high if the parent ignores its children (SIGCHLD), because macOS
    /// then counts them twice.
    Credited { ns: u64, since_awake_ns: u64 },
    /// We can't tell how much of this is new, so it isn't evidence of anything. The real
    /// amount could be anywhere from zero to this.
    SetAside { ns: u64 },
}

/// Finds the CPU of children that exited between scans.
///
/// macOS adds a child's whole CPU time to its parent's counter once the parent collects it.
/// We already counted most of that while the child was running, so this remembers how much
/// and only reports the rest.
///
/// Known limits:
/// - If a scan misses a process that's still running, we can count too much.
/// - If a parent ignores its children, macOS counts them twice. We only notice when that's more
///   than the Mac could have done.
/// - When a parent exits before its child, the last of the child's CPU is lost.
/// - When a coding agent exits, the last of its CPU goes to whatever started it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChildCpu {
    last_scan: Option<Timestamp>,
    /// From the last scan.
    core_count: Option<NonZeroU32>,
    /// One for each process in the last scan, so this can't grow beyond the process list.
    tallies: HashMap<ProcessId, Tally>,
}

/// The CPU of one process that we've already dealt with.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Tally {
    parent: Option<ProcessId>,
    /// The part of the process's own counters we've dealt with. `None` until we can read it.
    counted: Option<Counters>,
    /// CPU of exited children that we already dealt with, but haven't yet matched with
    /// `children_ns`. `None` if a child's amount isn't known.
    waiting_ns: Option<u64>,
    /// CPU that shows up in `children_ns` next can't be older than this.
    since_awake_ns: u64,
    /// False if the last scan couldn't read the process.
    readable: bool,
    /// The last amount was uncertain, and more of the same CPU could show up in the next one.
    doubtful: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Counters {
    own_ns: u64,
    children_ns: u64,
}

impl Tally {
    fn new(parent: Option<ProcessId>) -> Self {
        Self {
            parent,
            counted: None,
            waiting_ns: Some(0),
            since_awake_ns: 0,
            readable: false,
            doubtful: false,
        }
    }

    /// How much of this process's CPU its parent's counter will repeat, if we know.
    fn total_ns(&self) -> Option<u64> {
        let counted = self.counted?;
        if !self.readable || self.doubtful {
            return None;
        }
        Some(counted.own_ns + counted.children_ns + self.waiting_ns?)
    }
}

impl ChildCpu {
    pub fn new() -> Self {
        Self::default()
    }

    /// Takes the next scan and returns the CPU each process's exited children used that we
    /// hadn't counted. `None` means we can't tell yet.
    pub fn update(&mut self, scan: &Scan) -> HashMap<ProcessId, Option<FoundCpu>> {
        let gap = self.last_scan.as_ref().map(|last| gap(last, &scan.time));
        // Counters pause during sleep like the awake clock does, so tallies stay correct.
        let comparable = matches!(gap, Some(Gap::Awake { .. } | Gap::Slept { .. }));
        // If the core count changed, we don't know when, so we can't tell how much CPU was
        // possible in between.
        if !comparable || self.core_count != Some(scan.core_count) {
            self.last_scan = None;
            self.tallies = HashMap::new();
        }

        self.hand_over_exited(scan);
        let unsettled = self.parents_of_unread(scan);

        let tree = ProcessTree::new(&scan.processes);
        let mut found = HashMap::new();
        for process in &scan.processes {
            let parent = tree.parent_of(process).map(|parent| parent.id);
            let wait = unsettled.contains(&process.id);
            found.insert(process.id, self.settle(process, parent, wait, scan));
        }
        self.last_scan = Some(scan.time.clone());
        self.core_count = Some(scan.core_count);
        found
    }

    /// When the last scan was taken.
    pub(crate) fn last_scan(&self) -> Option<&Timestamp> {
        self.last_scan.as_ref()
    }

    pub(crate) fn retained_bytes(&self, heap_size: HeapSize) -> usize {
        let boot_id = self.last_scan.as_ref().and_then(|t| t.boot_id.as_deref());
        heap_size.map::<ProcessId, Tally>(self.tallies.capacity())
            + heap_size.text(boot_id.unwrap_or(""))
    }

    /// The most this could keep right after taking in a scan.
    pub(crate) fn bytes_for(heap_size: HeapSize, scan: &Scan) -> usize {
        // Processes that exited during the scan can still have a tally.
        heap_size.map::<ProcessId, Tally>(scan.processes.len() + scan.exited_during.len())
            + heap_size.text(scan.time.boot_id.as_deref().unwrap_or(""))
    }

    /// Adds the tally of every process that's gone to the closest ancestor that's still here.
    ///
    /// A process that's missing from the list was already collected by its parent, so its
    /// CPU is in the parent's counter by the time we read it.
    fn hand_over_exited(&mut self, scan: &Scan) {
        let mut present: HashSet<_> = scan.processes.iter().map(|p| p.id).collect();
        present.extend(&scan.exited_during);

        let gone: Vec<_> = self.tallies.keys().copied().collect();
        let gone: Vec<_> = gone
            .into_iter()
            .filter(|id| !present.contains(id))
            .collect();
        for id in &gone {
            let exited = &self.tallies[id];
            let (total_ns, since_awake_ns) = (exited.total_ns(), exited.since_awake_ns);
            let Some(ancestor) = self.closest_ancestor(*id, &present) else {
                continue;
            };
            let tally = self
                .tallies
                .get_mut(&ancestor)
                .expect("ancestors have tallies");
            tally.waiting_ns = tally.waiting_ns.zip(total_ns).map(|(a, b)| a + b);
            tally.since_awake_ns = tally.since_awake_ns.min(since_awake_ns);
        }
        if !gone.is_empty() {
            // Removing them would leave the map with room it doesn't report, and its memory
            // counts toward the ring's limit. A new one is exactly as big as it says.
            let tallies = std::mem::take(&mut self.tallies).into_iter();
            let kept: Vec<_> = tallies.filter(|(id, _)| present.contains(id)).collect();
            self.tallies = kept.into_iter().collect();
        }
    }

    /// Processes with a child that exited during this scan. We can't tell if its CPU reached
    /// their counter before or after we read it, so they wait for the next scan.
    fn parents_of_unread(&self, scan: &Scan) -> HashSet<ProcessId> {
        let present = scan.processes.iter().map(|p| p.id).collect();
        let exited = scan.exited_during.iter();
        exited
            .filter_map(|id| self.closest_ancestor(*id, &present))
            .collect()
    }

    fn closest_ancestor(&self, id: ProcessId, present: &HashSet<ProcessId>) -> Option<ProcessId> {
        let mut ancestor = self.tallies.get(&id)?.parent?;
        while !present.contains(&ancestor) {
            ancestor = self.tallies.get(&ancestor)?.parent?;
        }
        self.tallies.contains_key(&ancestor).then_some(ancestor)
    }

    /// Compares one process's children counter with what was waiting for it.
    fn settle(
        &mut self,
        process: &ProcessSample,
        parent: Option<ProcessId>,
        wait: bool,
        scan: &Scan,
    ) -> Option<FoundCpu> {
        let first_time = !self.tallies.contains_key(&process.id);
        let tally = self.tallies.entry(process.id).or_insert(Tally::new(parent));
        tally.parent = parent;

        let now = counters_of(process);
        tally.readable = now.is_some();
        let now = now?;

        let is_new = |last| started_after(process, last);
        if first_time && self.last_scan.as_ref().is_some_and(is_new) {
            // Everything its children used is new.
            tally.since_awake_ns = process.started_awake_ns?;
            tally.counted = Some(Counters {
                own_ns: 0,
                children_ns: 0,
            });
        }

        let previous = tally.counted;
        let since_awake_ns = tally.since_awake_ns;
        if let Some(counted) = &mut tally.counted {
            counted.own_ns = now.own_ns;
            if wait {
                return None;
            }
        }
        tally.counted = Some(now);
        let waiting_ns = tally.waiting_ns.replace(0);
        let was_doubtful = std::mem::take(&mut tally.doubtful);

        // A child that exited during this scan may have been running since the one before.
        match &self.last_scan {
            _ if scan.exited_during.is_empty() => tally.since_awake_ns = scan.time.awake_ns,
            Some(last) => tally.since_awake_ns = last.awake_ns,
            // There's no scan before, so it could be any age.
            None => tally.doubtful = true,
        }

        let Some(previous) = previous else {
            // With nothing to compare with, this is only a starting point.
            tally.doubtful |= wait;
            return None;
        };
        let Some(rise) = now.children_ns.checked_sub(previous.children_ns) else {
            tally.doubtful = true;
            return None;
        };
        let Some(waiting_ns) = waiting_ns else {
            tally.doubtful = true;
            return Some(FoundCpu::SetAside { ns: rise });
        };
        let Some(ns) = rise.checked_sub(waiting_ns) else {
            // A child's CPU never arrived, so something else happened to it. It might have
            // been orphaned, or be on its way.
            tally.doubtful = true;
            return Some(FoundCpu::SetAside { ns: rise });
        };

        let elapsed_ns = scan.time.awake_ns.saturating_sub(since_awake_ns);
        let most_possible = elapsed_ns as f64 * f64::from(scan.core_count.get()) * CAPACITY_SLACK;
        if was_doubtful || ns as f64 > most_possible {
            return Some(FoundCpu::SetAside { ns });
        }
        Some(FoundCpu::Credited { ns, since_awake_ns })
    }
}

/// Both counters, if we have them and they came from the same macOS call.
fn counters_of(process: &ProcessSample) -> Option<Counters> {
    let own = process.cpu_ns?;
    let children = process.children_cpu_ns?;
    (own.source == children.source).then_some(Counters {
        own_ns: own.value,
        children_ns: children.value,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::process::LedgerState;
    use crate::process::{Reading, Source};
    use std::time::{Duration, SystemTime};

    const MS: u64 = 1_000_000;
    const SECOND: u64 = 1_000 * MS;

    const LAUNCHD: i32 = 1;
    const CLAUDE: i32 = 10;
    const SHELL: i32 = 20;
    const COMPILER: i32 = 30;

    fn reading(value: u64) -> Option<Reading> {
        Some(Reading {
            value,
            source: Source::PidRusage,
        })
    }

    /// A process that started `pid` seconds after the Mac did, so parents need lower PIDs.
    fn process(pid: i32, parent_pid: i32, own_ns: u64, children_ns: u64) -> ProcessSample {
        ProcessSample {
            id: ProcessId {
                pid,
                started_at_us: 1_800_000_000_000_000 + pid as u64 * 1_000_000,
            },
            started_awake_ns: Some(pid as u64 * SECOND),
            parent_pid,
            user_id: 501,
            name: "test".to_string(),
            path: None,
            zombie: false,
            footprint: None,
            cpu_ns: reading(own_ns),
            children_cpu_ns: reading(children_ns),
            scheduling: None,
        }
    }

    fn hidden(pid: i32, parent_pid: i32) -> ProcessSample {
        ProcessSample {
            cpu_ns: None,
            children_cpu_ns: None,
            scheduling: None,
            ..process(pid, parent_pid, 0, 0)
        }
    }

    /// Like real scans, every one includes launchd, which we can't read.
    fn scan(seconds: u64, processes: &[ProcessSample]) -> Scan {
        let mut all = vec![hidden(LAUNCHD, 0)];
        all.extend_from_slice(processes);
        Scan {
            time: Timestamp {
                awake_ns: seconds * SECOND,
                total_ns: seconds * SECOND,
                wall: SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000 + seconds),
                boot_id: Some("this boot".to_string()),
            },
            took: Duration::from_millis(5),
            core_count: NonZeroU32::new(8).unwrap(),
            processes: all,
            exited_during: Vec::new(),
            ledger: LedgerState::default(),
        }
    }

    fn credited(ns: u64, since_seconds: u64) -> Option<FoundCpu> {
        Some(FoundCpu::Credited {
            ns,
            since_awake_ns: since_seconds * SECOND,
        })
    }

    fn set_aside(ns: u64) -> Option<FoundCpu> {
        Some(FoundCpu::SetAside { ns })
    }

    /// Feeds in scans one at a time and keeps what was found for Claude in the last one.
    struct Session {
        tracker: ChildCpu,
    }

    impl Session {
        fn new(first: &Scan) -> Self {
            let mut tracker = ChildCpu::new();
            tracker.update(first);
            Self { tracker }
        }

        fn next(&mut self, scan: &Scan) -> Option<FoundCpu> {
            self.tracker.update(scan)[&process(CLAUDE, LAUNCHD, 0, 0).id]
        }
    }

    #[test]
    fn child_we_watched_is_only_counted_once() {
        let mut session = Session::new(&scan(100, &[process(CLAUDE, LAUNCHD, 0, 0)]));
        for (seconds, own) in [(102, 1), (104, 2), (106, 3)] {
            let child = process(COMPILER, CLAUDE, own * SECOND, 0);
            let now = scan(seconds, &[process(CLAUDE, LAUNCHD, 0, 0), child]);
            assert_eq!(session.next(&now), credited(0, seconds - 2));
        }

        // It used another 0.2 s before it exited.
        let done = scan(108, &[process(CLAUDE, LAUNCHD, 0, 3_200 * MS)]);
        assert_eq!(session.next(&done), credited(200 * MS, 106));
    }

    #[test]
    fn children_too_short_to_see_are_found() {
        let mut session = Session::new(&scan(100, &[process(CLAUDE, LAUNCHD, 0, SECOND)]));
        // 200 children of 20 ms each, on top of what was there before we started.
        let after = scan(102, &[process(CLAUDE, LAUNCHD, 0, 5 * SECOND)]);
        assert_eq!(session.next(&after), credited(4 * SECOND, 100));
    }

    #[test]
    fn seen_and_unseen_children_mix() {
        let child = process(COMPILER, CLAUDE, 2 * SECOND, 0);
        let mut session = Session::new(&scan(100, &[process(CLAUDE, LAUNCHD, 0, 0), child]));
        // The compiler's 2 s, plus 0.7 s from children that came and went.
        let after = scan(102, &[process(CLAUDE, LAUNCHD, 0, 2_700 * MS)]);
        assert_eq!(session.next(&after), credited(700 * MS, 100));
    }

    #[test]
    fn zombie_collected_late_is_not_new_cpu() {
        let mut zombie = process(COMPILER, CLAUDE, 3 * SECOND, 0);
        zombie.zombie = true;
        let waiting = [process(CLAUDE, LAUNCHD, 0, 0), zombie];
        let mut session = Session::new(&scan(100, &waiting));
        for seconds in (102..=130).step_by(2) {
            let found = session.next(&scan(seconds, &waiting));
            assert_eq!(found, credited(0, seconds - 2));
        }

        let collected = scan(132, &[process(CLAUDE, LAUNCHD, 0, 3 * SECOND)]);
        assert_eq!(session.next(&collected), credited(0, 130));
    }

    #[test]
    fn generations_that_exit_together_are_counted_once() {
        // The shell already collected 4 s from an earlier compiler.
        let family = [
            process(CLAUDE, LAUNCHD, 0, 0),
            process(SHELL, CLAUDE, SECOND, 4 * SECOND),
            process(COMPILER, SHELL, 2 * SECOND, 0),
        ];
        let mut session = Session::new(&scan(100, &family));
        let after = scan(102, &[process(CLAUDE, LAUNCHD, 0, 7_300 * MS)]);
        assert_eq!(session.next(&after), credited(300 * MS, 100));
    }

    #[test]
    fn waits_for_the_parents_next_good_reading() {
        let child = process(COMPILER, CLAUDE, 2 * SECOND, 0);
        let mut session = Session::new(&scan(100, &[process(CLAUDE, LAUNCHD, 0, 0), child]));
        for seconds in [102, 104, 106] {
            let unread = scan(seconds, &[hidden(CLAUDE, LAUNCHD)]);
            assert_eq!(session.next(&unread), None);
        }

        // The extra CPU could be from any time since the last good reading.
        let after = scan(108, &[process(CLAUDE, LAUNCHD, 0, 2_500 * MS)]);
        assert_eq!(session.next(&after), credited(500 * MS, 100));
    }

    #[test]
    fn child_that_exits_during_a_scan_waits_for_the_next_one() {
        let claude = |children_ns| process(CLAUDE, LAUNCHD, 0, children_ns);
        let child = process(COMPILER, CLAUDE, 2 * SECOND, 0);
        let child_id = child.id;

        // Its CPU may or may not have reached Claude's counter when we read it.
        for counter_during in [0, 2_100 * MS] {
            let mut session = Session::new(&scan(100, &[claude(0), child.clone()]));
            let mut during = scan(102, &[claude(counter_during)]);
            during.exited_during = vec![child_id];
            assert_eq!(session.next(&during), None);

            let after = scan(104, &[claude(2_100 * MS)]);
            assert_eq!(session.next(&after), credited(100 * MS, 100));
        }
    }

    #[test]
    fn window_covers_children_that_were_themselves_waiting() {
        let shell = |children_ns| process(SHELL, CLAUDE, 0, children_ns);
        let claude = process(CLAUDE, LAUNCHD, 0, 0);
        let first = [claude.clone(), shell(0), process(COMPILER, SHELL, 0, 0)];
        let mut session = Session::new(&scan(100, &first));

        // For two scans, the shell has a child that exits before we can read it.
        let mut during = scan(102, &[claude.clone(), shell(0), process(40, SHELL, 0, 0)]);
        during.exited_during = vec![first[2].id];
        session.next(&during);
        let mut during = scan(104, &[claude, shell(SECOND)]);
        during.exited_during = vec![process(40, SHELL, 0, 0).id];
        session.next(&during);

        // The shell's 1 s was never settled, and it could be from right after the first scan.
        let after = scan(106, &[process(CLAUDE, LAUNCHD, 0, SECOND)]);
        assert_eq!(session.next(&after), credited(SECOND, 100));
    }

    #[test]
    fn sleep_keeps_tallies_but_a_restart_drops_them() {
        let child = process(COMPILER, CLAUDE, 2 * SECOND, 0);
        let before = scan(100, &[process(CLAUDE, LAUNCHD, 0, 0), child]);
        let mut after = scan(102, &[process(CLAUDE, LAUNCHD, 0, 2_100 * MS)]);

        after.time.total_ns += 600 * SECOND;
        assert_eq!(Session::new(&before).next(&after), credited(100 * MS, 100));

        for boot_id in [Some("next boot".to_string()), None] {
            after.time.boot_id = boot_id;
            assert_eq!(Session::new(&before).next(&after), None);
        }
    }

    #[test]
    fn cpu_of_an_unreadable_child_is_never_credited() {
        let family = [
            process(CLAUDE, LAUNCHD, 0, 0),
            process(SHELL, CLAUDE, 0, 0),
            hidden(COMPILER, SHELL),
        ];
        let mut session = Session::new(&scan(100, &family));
        let shell = process(SHELL, CLAUDE, 0, 5 * SECOND);
        let found = session
            .tracker
            .update(&scan(102, &[process(CLAUDE, LAUNCHD, 0, 0), shell.clone()]));
        assert_eq!(found[&shell.id], set_aside(5 * SECOND));

        // When the shell exits, the same 5 s must not come back as new.
        let after = scan(104, &[process(CLAUDE, LAUNCHD, 0, 5 * SECOND)]);
        assert_eq!(session.next(&after), set_aside(5 * SECOND));
    }

    #[test]
    fn child_that_became_unreadable_is_set_aside() {
        let claude = |children_ns| process(CLAUDE, LAUNCHD, 0, children_ns);
        let child = process(COMPILER, CLAUDE, SECOND, 0);
        let mut session = Session::new(&scan(100, &[claude(0), child]));
        session.next(&scan(102, &[claude(0), hidden(COMPILER, CLAUDE)]));
        let after = scan(104, &[claude(9 * SECOND)]);
        assert_eq!(session.next(&after), set_aside(9 * SECOND));
    }

    #[test]
    fn missing_child_cpu_makes_two_readings_uncertain() {
        let child = process(COMPILER, CLAUDE, 3 * SECOND, 0);
        let claude = |children_ns| process(CLAUDE, LAUNCHD, 0, children_ns);
        let mut session = Session::new(&scan(100, &[claude(0), child]));

        // The compiler is gone, but its 3 s haven't shown up.
        assert_eq!(session.next(&scan(102, &[claude(0)])), set_aside(0));
        // If they show up late, they aren't new.
        let late = scan(104, &[claude(3 * SECOND)]);
        assert_eq!(session.next(&late), set_aside(3 * SECOND));
        let normal = scan(106, &[claude(4 * SECOND)]);
        assert_eq!(session.next(&normal), credited(SECOND, 104));
    }

    #[test]
    fn more_cpu_than_the_mac_has_is_set_aside() {
        let claude = |children_ns| process(CLAUDE, LAUNCHD, 0, children_ns);
        // 8 cores can do 16 s of work in 2 s.
        for (ns, expected) in [
            (16 * SECOND, credited(16 * SECOND, 100)),
            (18 * SECOND, set_aside(18 * SECOND)),
        ] {
            let mut session = Session::new(&scan(100, &[claude(0)]));
            assert_eq!(session.next(&scan(102, &[claude(ns)])), expected);
        }
    }

    #[test]
    fn a_new_core_count_starts_over() {
        let child = process(COMPILER, CLAUDE, 2 * SECOND, 0);
        let mut session = Session::new(&scan(100, &[process(CLAUDE, LAUNCHD, 0, 0), child]));
        let mut next = |seconds, children_ns| {
            let mut now = scan(seconds, &[process(CLAUDE, LAUNCHD, 0, children_ns)]);
            now.core_count = NonZeroU32::new(4).unwrap();
            session.next(&now)
        };

        assert_eq!(next(102, 3 * SECOND), None);
        assert_eq!(next(104, 4 * SECOND), credited(SECOND, 102));
        // 4 cores can do 8 s of work in 2 s, where 8 could have done 16.
        assert_eq!(next(106, 14 * SECOND), set_aside(10 * SECOND));

        let mut new = process(CLAUDE, LAUNCHD, 0, SECOND);
        new.started_awake_ns = Some(101 * SECOND);
        let mut after = scan(102, &[new]);
        after.core_count = NonZeroU32::new(4).unwrap();
        assert_eq!(Session::new(&scan(100, &[])).next(&after), None);
    }

    #[test]
    fn reused_pid_is_not_the_child_that_exited() {
        let child = process(COMPILER, CLAUDE, 2 * SECOND, 0);
        let mut session = Session::new(&scan(100, &[process(CLAUDE, LAUNCHD, 0, 0), child]));

        let mut reused = process(COMPILER, CLAUDE, 0, 0);
        reused.id.started_at_us += 71 * 1_000_000;
        reused.started_awake_ns = Some(101 * SECOND);
        let after = scan(102, &[process(CLAUDE, LAUNCHD, 0, 2 * SECOND), reused]);
        assert_eq!(session.next(&after), credited(0, 100));
    }

    #[test]
    fn new_process_starts_from_zero_but_a_missed_one_does_not() {
        let mut new = process(COMPILER, CLAUDE, 0, SECOND);
        new.started_awake_ns = Some(101 * SECOND);
        let missed = process(SHELL, CLAUDE, 0, 3_600 * SECOND);
        let claude = process(CLAUDE, LAUNCHD, 0, 0);

        let mut session = Session::new(&scan(100, std::slice::from_ref(&claude)));
        let after = scan(102, &[claude, new.clone(), missed.clone()]);
        let found = session.tracker.update(&after);
        assert_eq!(found[&new.id], credited(SECOND, 101));
        assert_eq!(found[&missed.id], None);
    }

    #[test]
    fn readings_that_cannot_be_compared_give_nothing() {
        let claude = |children_ns| process(CLAUDE, LAUNCHD, 0, children_ns);
        let mut session = Session::new(&scan(100, &[claude(5 * SECOND)]));
        assert_eq!(session.next(&scan(102, &[claude(4 * SECOND)])), None);

        let mut mixed = claude(6 * SECOND);
        mixed.cpu_ns = Some(Reading {
            value: 0,
            source: Source::Ledger,
        });
        let mut session = Session::new(&scan(100, &[claude(5 * SECOND)]));
        assert_eq!(session.next(&scan(102, &[mixed])), None);
    }

    #[test]
    fn exited_children_do_not_pile_up() {
        let mut session = Session::new(&scan(100, &[process(CLAUDE, LAUNCHD, 0, 0)]));
        // Claude can't be read again, while a new child exits after every scan.
        for number in 0..5_000 {
            let child = process(COMPILER + number, CLAUDE, SECOND, 0);
            let now = scan(102 + number as u64, &[hidden(CLAUDE, LAUNCHD), child]);
            session.next(&now);
            // launchd, Claude and the current child.
            assert_eq!(session.tracker.tallies.len(), 3);
        }
    }
}
