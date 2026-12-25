//! Checks the ring's idea of its own size against what macOS really set aside. The scans are
//! made up, but the memory is real.
//!
//! What the ring keeps is exact. The extra memory for a moment is only an upper estimate: here,
//! growing a list always copies it, while macOS can often make it bigger without a copy.

use culprit_core::clock::Timestamp;
use culprit_core::process::{ProcessId, ProcessSample, Reading, Scan, Source};
use culprit_core::ring::Ring;
use culprit_core::sessions::{SessionRoots, Sessions};
use culprit_core::system::{CoreTicks, SystemSample};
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

/// Fills a ring with scans 2 s apart, where `new` processes replace old ones every time.
fn fill(name: &str, count: u64, new: u64, scans: u64, path: &str) {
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
        };
        let root = process(77_777, path).id;
        let sessions: SessionRoots = scan.processes.iter().map(|p| (p.id, root)).collect();
        let before = ALLOCATED.get();
        PEAK.set(before);
        ring.add_scan(&scan, &sessions).unwrap();
        most_extra = most_extra.max(PEAK.get() - before);
        drop((scan, sessions));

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
    fill("600 processes", 600, 0, 320, normal);
    fill("600, 100 new a second", 600, 200, 320, normal);
    fill("1,500, 25 new a second", 1_500, 50, 320, normal);
    fill("4,000, all replaced every scan", 4_000, 4_000, 40, normal);
    fill("4,000, all replaced, long paths", 4_000, 4_000, 20, &long);
}

#[test]
fn session_memory_is_counted_right() {
    let start = ALLOCATED.get();
    let mut sessions = Sessions::new();
    // Every scan replaces all the processes, and the number running goes up and down.
    for (turn, count) in (0..).zip([600, 600, 4_000, 600, 600, 50, 600]) {
        let first = turn * 10_000;
        let scan = Scan {
            time: time(100 + turn * 2),
            took: Duration::from_millis(5),
            core_count: NonZeroU32::new(10).unwrap(),
            processes: (first..first + count)
                .map(|n| process(n, "/usr/local/bin/claude"))
                .collect(),
            exited_during: Vec::new(),
        };
        sessions = sessions.advance(&scan).0;
        drop(scan);
        let counted = sessions.retained_bytes(allocated_size) - size_of::<Sessions>();
        let real = ALLOCATED.get() - start;
        assert!(
            counted.abs_diff(real) <= 100 + real / 200,
            "after {count} processes: counted {counted} bytes, really {real}"
        );
    }
}
