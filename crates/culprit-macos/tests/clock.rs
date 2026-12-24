//! These read the real clocks. Real sleep needs the lid closed, so that's tested by hand.

use culprit_core::clock::{Gap, gap};
use culprit_macos::clock::now;
use mach2::mach_time::{
    mach_absolute_time, mach_continuous_time, mach_timebase_info, mach_timebase_info_data_t,
};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

#[test]
fn awake_time_moves_at_the_right_speed() {
    // Time how long passes both inside and outside our two readings. The real gap has to be
    // in between, however busy the Mac is.
    let outer = Instant::now();
    let before = now().unwrap();
    let inner = Instant::now();
    thread::sleep(Duration::from_millis(500));
    let shortest = inner.elapsed();
    let after = now().unwrap();
    let longest = outer.elapsed();

    let Gap::Awake { awake_ns } = gap(&before, &after) else {
        panic!("expected a normal gap between {before:?} and {after:?}");
    };
    let measured = Duration::from_nanos(awake_ns);
    assert!(
        measured >= shortest && measured <= longest,
        "measured {measured:?}, but it was between {shortest:?} and {longest:?}"
    );
}

/// macOS's older time calls count in ticks. This turns them into nanoseconds.
fn ticks_to_ns(ticks: u64) -> u64 {
    let mut timebase = mach_timebase_info_data_t { numer: 0, denom: 0 };
    // SAFETY: macOS writes the timebase into `timebase`, which outlives the call.
    unsafe { mach_timebase_info(&mut timebase) };
    (u128::from(ticks) * u128::from(timebase.numer) / u128::from(timebase.denom)) as u64
}

#[test]
fn awake_and_total_match_the_older_clocks() {
    // SAFETY: these only return a number.
    let read_older = || unsafe { (mach_absolute_time(), mach_continuous_time()) };

    let (awake_before, total_before) = read_older();
    let time = now().unwrap();
    let (awake_after, total_after) = read_older();

    // The two kinds of clock can round differently, by up to a microsecond.
    let awake = ticks_to_ns(awake_before) - 1_000..=ticks_to_ns(awake_after) + 1_000;
    let total = ticks_to_ns(total_before) - 1_000..=ticks_to_ns(total_after) + 1_000;
    assert!(awake.contains(&time.awake_ns), "{time:?} not in {awake:?}");
    assert!(total.contains(&time.total_ns), "{time:?} not in {total:?}");
}

#[test]
fn boot_id_matches_sysctl() {
    let output = Command::new("sysctl")
        .args(["-n", "kern.bootsessionuuid"])
        .output()
        .unwrap();
    let theirs = String::from_utf8(output.stdout).unwrap();
    assert_eq!(now().unwrap().boot_id.as_deref(), Some(theirs.trim()));
}
