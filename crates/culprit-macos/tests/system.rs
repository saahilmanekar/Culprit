//! These compare our numbers with Apple's own tools on the real Mac. Everything keeps
//! changing between readings, so each check allows for that.

mod common;

use common::Helper;
use culprit_core::system::{CoreTicks, Pressure, SystemSample};
use culprit_macos::process::scan;
use culprit_macos::{clock, system};
use std::process::{self, Command};
use std::thread;
use std::time::{Duration, Instant};

const MB: f64 = 1024.0 * 1024.0;

fn read() -> SystemSample {
    system::read().unwrap()
}

fn output_of(program: &str, args: &[&str]) -> String {
    let output = Command::new(program).args(args).output().unwrap();
    String::from_utf8(output.stdout).unwrap()
}

/// The number at the end of a `vm_stat` line, such as "Swapins:   7410750."
fn from_vm_stat(vm_stat: &str, label: &str) -> u64 {
    let line = vm_stat
        .lines()
        .find(|line| line.trim_matches('"').starts_with(label))
        .unwrap_or_else(|| panic!("vm_stat should list {label}"));
    let (_, number) = line.rsplit_once(' ').unwrap();
    number.trim_end_matches('.').parse().unwrap()
}

/// Whether `value` is within `slack` of the range between two readings.
fn is_near(value: f64, before: f64, after: f64, slack: f64) -> bool {
    value >= before.min(after) - slack && value <= before.max(after) + slack
}

fn busy_ticks(cores: &[CoreTicks]) -> u64 {
    cores
        .iter()
        .map(|core| u64::from(core.user) + u64::from(core.system) + u64::from(core.nice))
        .sum()
}

#[test]
fn time_is_when_it_was_read() {
    let before = clock::now().unwrap();
    let sample = read();
    let after = clock::now().unwrap();

    assert!((before.awake_ns..=after.awake_ns).contains(&sample.time.awake_ns));
    assert_eq!(sample.time.boot_id, before.boot_id);
}

#[test]
fn memory_matches_vm_stat() {
    let before = read().memory.unwrap();
    let vm_stat = output_of("vm_stat", &[]);
    // macOS can repeat memory statistics for up to a second, so wait for new ones.
    thread::sleep(Duration::from_millis(1200));
    let after = read().memory.unwrap();

    assert!(vm_stat.contains(&format!("page size of {} bytes", before.page_size)));

    let (old, new) = (before.counters, after.counters);
    for (label, before, after) in [
        ("Swapins", old.swap_ins, new.swap_ins),
        ("Swapouts", old.swap_outs, new.swap_outs),
        ("Compressions", old.compressions, new.compressions),
        ("Decompressions", old.decompressions, new.decompressions),
    ] {
        let theirs = from_vm_stat(&vm_stat, label);
        assert!(
            (before..=after).contains(&theirs),
            "{label}: vm_stat says {theirs}, we read {before} then {after}"
        );
    }

    let slack = 500.0 * MB / before.page_size as f64;
    let (old, new) = (before.gauges, after.gauges);
    for (label, before, after) in [
        ("Pages active", old.active, new.active),
        ("Pages inactive", old.inactive, new.inactive),
        ("Pages wired down", old.wired, new.wired),
        ("Anonymous pages", old.internal, new.internal),
        (
            "Pages occupied by compressor",
            old.compressor,
            new.compressor,
        ),
        (
            "Pages stored in compressor",
            old.compressed_from,
            new.compressed_from,
        ),
    ] {
        let theirs = from_vm_stat(&vm_stat, label);
        assert!(
            is_near(theirs as f64, before as f64, after as f64, slack),
            "{label}: vm_stat says {theirs}, we read {before} then {after}"
        );
    }
}

#[test]
fn swap_used_matches_sysctl() {
    let before = read().swap_used.unwrap();
    // Prints "total = 2048.00M  used = 1415.19M  free = 632.81M  (encrypted)".
    let text = output_of("sysctl", &["-n", "vm.swapusage"]);
    let after = read().swap_used.unwrap();

    let (_, used) = text.split_once("used = ").unwrap();
    let (used, _) = used.split_once('M').unwrap();
    let theirs: f64 = used.parse().unwrap();
    assert!(
        is_near(theirs, before as f64 / MB, after as f64 / MB, 100.0),
        "sysctl says {theirs} MB, we read {before} then {after} bytes"
    );
}

#[test]
fn pressure_matches_sysctl() {
    let before = read().pressure;
    let text = output_of("sysctl", &["-n", "kern.memorystatus_vm_pressure_level"]);
    let after = read().pressure;

    let theirs = match text.trim() {
        "1" => Pressure::Normal,
        "2" => Pressure::Warning,
        "4" => Pressure::Critical,
        other => panic!("unexpected pressure level {other}"),
    };
    assert!([before, after].contains(&Some(theirs)));
}

#[test]
fn load_average_matches_sysctl() {
    let before = read().load_average.unwrap();
    // Prints "{ 1.92 1.69 1.80 }", with the last minute first.
    let text = output_of("sysctl", &["-n", "vm.loadavg"]);
    let after = read().load_average.unwrap();

    let theirs: f64 = text.split_whitespace().nth(1).unwrap().parse().unwrap();
    assert!(
        is_near(theirs, before, after, 0.5),
        "sysctl says {theirs}, we read {before} then {after}"
    );
}

#[test]
fn core_ticks_follow_real_work() {
    let core_count: usize = output_of("sysctl", &["-n", "hw.logicalcpu"])
        .trim()
        .parse()
        .unwrap();

    let busy = Helper::busy();
    let started = Instant::now();
    let before = read().cores.unwrap();
    thread::sleep(Duration::from_millis(1500));
    let after = read().cores.unwrap();
    let seconds = started.elapsed().as_secs_f64();
    drop(busy);

    assert_eq!(before.len(), core_count);
    assert_eq!(after.len(), core_count);

    let busy_ticks = busy_ticks(&after) - busy_ticks(&before);
    let idle_ticks: u64 = before
        .iter()
        .zip(&after)
        .map(|(before, after)| u64::from(after.idle - before.idle))
        .sum();
    assert!(busy_ticks > 50, "only {busy_ticks} busy ticks");

    // Busy and idle together should be 100 ticks a second on every core.
    let expected = seconds * 100.0 * core_count as f64;
    let total = (busy_ticks + idle_ticks) as f64;
    assert!(
        is_near(total, expected, expected, expected * 0.1),
        "{total} ticks in {seconds:.2} s on {core_count} cores"
    );
}

#[test]
fn reading_over_and_over_does_not_leak() {
    let footprint = || {
        let own_pid = process::id() as i32;
        let samples = scan().unwrap().processes;
        let me = samples.iter().find(|sample| sample.id.pid == own_pid);
        me.unwrap().footprint.unwrap().value as f64 / MB
    };

    read();
    let before = footprint();
    for _ in 0..5_000 {
        read();
    }
    let grown = footprint() - before;
    assert!(grown < 10.0, "grew by {grown:.1} MB over 5,000 readings");
}
