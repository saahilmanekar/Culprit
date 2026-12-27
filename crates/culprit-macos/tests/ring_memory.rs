//! Checks the ring's idea of its own size against what macOS really set aside. The scans are
//! made up, but the memory is real.
//!
//! What the ring keeps is exact. The extra memory for a moment is only an upper estimate: here,
//! growing a list always copies it, while macOS can often make it bigger without a copy.

use culprit_core::agents::agent_of;
use culprit_core::child_cpu::FoundCpu;
use culprit_core::clock::{Gap, Timestamp};
use culprit_core::groups::{AppId, Group, Groups, ProcessGroups};
use culprit_core::process::{LedgerState, ProcessId, ProcessSample, Reading, Scan, Source};
use culprit_core::ring::{Missed, Ring};
use culprit_core::sessions::{Session, Sessions};
use culprit_core::summaries::{Finished, Summaries};
use culprit_core::system::{CoreTicks, SystemSample};
use culprit_core::usage::{Interval, Usage};
use culprit_macos::allocation::allocated_size;
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::num::NonZeroU32;
use std::time::{Duration, SystemTime};

const LIMIT: usize = 16_000_000;

// Each thread has its own, so the test runner's memory isn't mixed in.
thread_local! {
    /// Bytes macOS has set aside for this thread right now.
    static ALLOCATED: Cell<usize> = const { Cell::new(0) };
    /// The most there has been since this was last reset.
    static PEAK: Cell<usize> = const { Cell::new(0) };
}

struct Counting;

#[global_allocator]
static COUNTING: Counting = Counting;

// SAFETY: it passes everything on to the normal allocator, and only counts.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: the caller follows the same rules.
        let memory = unsafe { System.alloc(layout) };
        // SAFETY: we just got it from the normal allocator.
        let size = unsafe { libc::malloc_size(memory.cast()) };
        let now = ALLOCATED.get().wrapping_add(size);
        ALLOCATED.set(now);
        PEAK.set(PEAK.get().max(now));
        memory
    }

    unsafe fn dealloc(&self, memory: *mut u8, layout: Layout) {
        // SAFETY: it came from `alloc` and hasn't been freed yet.
        let size = unsafe { libc::malloc_size(memory.cast()) };
        // The thread may not be the one that allocated it.
        ALLOCATED.set(ALLOCATED.get().wrapping_sub(size));
        // SAFETY: the caller follows the same rules.
        unsafe { System.dealloc(memory, layout) };
    }
}

fn time(seconds: u64) -> Timestamp {
    Timestamp {
        awake_ns: seconds * 1_000_000_000,
        total_ns: seconds * 1_000_000_000,
        wall: SystemTime::UNIX_EPOCH,
        boot_id: Some("00000000-0000-0000-0000-000000000000".to_string()),
    }
}

fn process(number: u64, path: &str) -> ProcessSample {
    let reading = Some(Reading {
        value: number,
        source: Source::PidRusage,
    });
    ProcessSample {
        id: ProcessId {
            pid: (number % 99_999) as i32,
            started_at_us: number,
        },
        started_awake_ns: Some(number),
        parent_pid: 1,
        user_id: 501,
        name: "rustc".to_string(),
        path: Some(path.to_string()),
        zombie: false,
        footprint: reading,
        cpu_ns: reading,
        children_cpu_ns: reading,
        scheduling: None,
    }
}

fn system_sample(seconds: u64) -> SystemSample {
    let core = CoreTicks {
        user: 0,
        system: 0,
        idle: 0,
        nice: 0,
    };
    SystemSample {
        time: time(seconds),
        cores: Some(vec![core; 10]),
        memory: None,
        swap_used: None,
        pressure: None,
        load_average: None,
    }
}

fn session() -> Group {
    let root = process(77_777, "/usr/local/bin/claude");
    let agent = agent_of(&root).unwrap();
    Group::Session(Session {
        root: root.id,
        agent,
    })
}

fn app(id: &str) -> Group {
    Group::App(AppId::Bundle(id.into()))
}

/// Fills a ring with scans 2 s apart, where `new` processes replace old ones every time.
fn fill(name: &str, count: u64, new: u64, scans: u64, path: &str, group: &Group) {
    let start = ALLOCATED.get();
    let mut ring = Ring::new(allocated_size);
    let (mut most_counted, mut most_real, mut most_extra) = (0, 0, 0);
    for turn in 0..scans {
        let seconds = 100 + turn * 2;
        for seconds in [seconds, seconds + 1] {
            ring.add_system_sample(system_sample(seconds)).unwrap();
        }
        let first = turn * new;
        let scan = Scan {
            time: time(seconds),
            took: Duration::from_millis(5),
            core_count: NonZeroU32::new(10).unwrap(),
            processes: (first..first + count).map(|n| process(n, path)).collect(),
            exited_during: vec![process(first, path).id; 3],
            ledger: LedgerState::default(),
        };
        let ids = scan.processes.iter().map(|p| p.id);
        let groups: ProcessGroups = ids.map(|id| (id, group.clone())).collect();
        let before = ALLOCATED.get();
        PEAK.set(before);
        ring.add_scan(&scan, &groups, None).unwrap();
        most_extra = most_extra.max(PEAK.get() - before);
        drop((scan, groups));

        // The ring's own fields aren't allocated here, so leave them out.
        let counted = ring.retained_bytes() - size_of::<Ring>();
        let real = ALLOCATED.get() - start;
        assert!(real <= LIMIT, "{name}: really using {real} bytes");
        assert!(
            real.abs_diff(counted) <= 1_000 + real / 200,
            "{name}: counted {counted} bytes, really {real}"
        );
        most_counted = most_counted.max(counted);
        most_real = most_real.max(real);
    }
    let minutes = ring.covers().as_secs_f64() / 60.0;
    drop(ring);
    assert_eq!(ALLOCATED.get(), start, "{name}: something leaked");

    println!(
        "{name}: {:.1} min kept. Counted at most {:.2} MB, really {:.2} MB. Adding a scan \
         needed up to {:.2} MB more for a moment",
        minutes,
        most_counted as f64 / 1e6,
        most_real as f64 / 1e6,
        most_extra as f64 / 1e6
    );
}

#[test]
fn stays_within_16_mb_of_real_memory() {
    // `malloc_good_size` has to predict what macOS really does.
    for bytes in (1..40_000)
        .step_by(7)
        .chain((40_000..2_000_000).step_by(9_973))
    {
        let memory = Vec::<u8>::with_capacity(bytes);
        // SAFETY: the list is still holding on to this memory.
        let real = unsafe { libc::malloc_size(memory.as_ptr().cast()) };
        assert_eq!(allocated_size(bytes), real, "asked for {bytes} bytes");
    }

    let normal = "/Applications/Some App.app/Contents/MacOS/Some App Helper (Renderer)";
    let long = "/x".repeat(512);
    let app = app("com.example.some-app.helper");
    fill("600 processes", 600, 0, 320, normal, &app);
    fill("600, 100 new a second", 600, 200, 320, normal, &session());
    fill(
        "600, 100 new a second, in apps",
        600,
        200,
        320,
        normal,
        &app,
    );
    fill("1,500, 25 new a second", 1_500, 50, 320, normal, &app);
    fill(
        "4,000, all replaced every scan",
        4_000,
        4_000,
        40,
        normal,
        &app,
    );
    let folder = Group::App(AppId::Folder(long.as_str().into()));
    fill(
        "4,000, all replaced, long paths",
        4_000,
        4_000,
        20,
        &long,
        &folder,
    );
}

#[test]
fn session_and_group_memory_is_counted_right() {
    let start = ALLOCATED.get();
    let (mut sessions, mut groups) = (Sessions::new(), Groups::new());
    // Long enough that counting one twice, or not at all, can't pass for rounding.
    let folder = "/long".repeat(60);
    // Every scan replaces all the processes, and the number running goes up and down.
    for (turn, count) in (0..).zip([600, 600, 4_000, 600, 600, 50, 600]) {
        let first = turn * 10_000;
        let scan = Scan {
            time: time(100 + turn * 2),
            took: Duration::from_millis(5),
            core_count: NonZeroU32::new(10).unwrap(),
            processes: (first..first + count)
                .map(|n| match n % 4 {
                    0 => process(n, "/usr/local/bin/claude"),
                    // Many apps, and only some of them have a bundle ID.
                    _ => process(n, &format!("{folder}/{}.app/Contents/MacOS/x", n % 100)),
                })
                .collect(),
            exited_during: Vec::new(),
            ledger: LedgerState::default(),
        };
        sessions = sessions.advance(&scan);
        let counted_sessions = sessions.retained_bytes(allocated_size) - size_of::<Sessions>();
        let (next, found) = groups.advance(&scan, &sessions, &|folder| {
            let has_id = !folder.contains('3');
            has_id.then(|| format!("com.example.{}", folder.replace('/', "-")))
        });
        groups = next;
        drop((scan, found));
        let counted_groups = groups.retained_bytes(allocated_size) - size_of::<Groups>();
        let counted = counted_sessions + counted_groups;
        let real = ALLOCATED.get() - start;
        assert!(
            counted.abs_diff(real) <= 100 + real / 200,
            "after {count} processes: counted {counted} bytes, really {real}"
        );
    }
}

/// Runs summaries for a while, where `new` processes replace old ones in every scan.
/// `small` decides whether the ones standing alone get put together at the end.
fn summarize(name: &str, count: u64, new: u64, folder: &str, small: bool) {
    let cores = if small { 0.01 } else { 0.1 };
    let start = ALLOCATED.get();
    let mut summaries = Summaries::new();
    let (mut most_kept, mut most_extra, mut most_rows, mut windows) = (0, 0, 0, 0);
    let mut most_returned = 0;
    let (mut minutes, mut after_first) = (0, 0);
    for turn in 0..151 {
        let first = turn * new;
        let scan = Scan {
            time: time(100 + turn * 2),
            took: Duration::from_millis(5),
            core_count: NonZeroU32::new(10).unwrap(),
            processes: (first..first + count).map(|n| process(n, "")).collect(),
            exited_during: Vec::new(),
            ledger: LedgerState::default(),
        };
        // Half stand alone, which takes the most rows, and the rest are in ever new apps.
        let groups: ProcessGroups = (first..first + count)
            .map(|n| {
                let id = process(n, "").id;
                let group = match n % 2 {
                    0 => Group::Single(id),
                    _ => Group::App(AppId::Folder(format!("{folder}/{n}.app").into())),
                };
                (id, group)
            })
            .collect();
        let usage = (turn > 0).then(|| Usage {
            interval: Interval {
                gap: Gap::Awake {
                    awake_ns: 2_000_000_000,
                },
                missed: Missed::default(),
            },
            average_cores: groups.keys().map(|id| (*id, Some(cores))).collect(),
            found_cpu: groups
                .keys()
                .map(|id| (*id, Some(FoundCpu::SetAside { ns: 1 })))
                .collect(),
            contention: None,
        });
        let before = ALLOCATED.get();
        PEAK.set(before);
        summaries.add_system_sample(system_sample(100 + turn * 2));
        let Finished { window, minute } = summaries.add_scan(&scan, &groups, usage.as_ref());
        most_extra = most_extra.max(PEAK.get() - before);
        drop((scan, groups, usage));
        if let Some(minute) = minute {
            // At most 50 single processes and 50 apps by each measure, in six windows.
            assert!(minute.workloads.len() <= 6 * 300, "{name}");
            minutes += 1;
        }
        if let Some(summary) = window {
            assert_eq!((summary.other.is_some(), summary.mac.samples), (small, 5));
            let rows = summary.workloads.len();
            // Without a limit, there would be one for each of these.
            let seen = count + 4 * new;
            let lost = summary.rest.as_ref().map_or(0, |rest| {
                assert_eq!(rest.sessions, 0);
                rest.apps + rest.singles
            });
            let small = if small { seen / 2 } else { 0 };
            assert_eq!(rows as u64 + u64::from(lost) + small, seen, "{name}");
            assert!(rows <= 300, "{name}: {rows} rows");
            most_rows = most_rows.max(rows);
            windows += 1;

            let before = ALLOCATED.get();
            drop(summary);
            most_returned = most_returned.max(before - ALLOCATED.get());
        }

        // With everything else gone, only the summaries still hold on to app names.
        let counted = summaries.retained_bytes(allocated_size) - size_of::<Summaries>();
        let real = ALLOCATED.get() - start;
        assert!(
            counted.abs_diff(real) <= 100 + real / 200,
            "{name}: counted {counted} bytes, really {real}"
        );
        most_kept = most_kept.max(real);
        if minutes == 1 && after_first == 0 {
            after_first = most_kept;
        }
    }
    assert_eq!((windows, minutes), (30, 5));
    // It starts over with every minute, so later ones don't need more than the first.
    assert!(
        most_kept <= after_first + after_first / 50,
        "{name}: it keeps growing"
    );
    // The rows, and 1 KB of text for each of up to 150 apps.
    assert!(
        most_returned < 500_000,
        "{name}: {most_returned} bytes returned"
    );
    drop(summaries);
    assert_eq!(ALLOCATED.get(), start, "{name}: something leaked");
    println!(
        "{name}: summaries kept at most {:.2} MB, needed up to {:.2} MB more for a moment, \
         and returned up to {most_rows} rows in {:.2} MB",
        most_kept as f64 / 1e6,
        most_extra as f64 / 1e6,
        most_returned as f64 / 1e6
    );
}

#[test]
fn summary_memory_is_counted_right_and_stays_bounded() {
    summarize("600 processes", 600, 0, "/Applications", true);
    summarize("600, 100 new a second", 600, 200, "/Applications", true);
    summarize("4,000, all replaced", 4_000, 4_000, "/Applications", false);
    let name = "4,000, all replaced, half of them small";
    summarize(name, 4_000, 4_000, "/Applications", true);
    let long = "/x".repeat(512);
    summarize(
        "4,000, all replaced, long folders",
        4_000,
        4_000,
        &long,
        false,
    );
}
