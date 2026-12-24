//! These measure real CPU work on the real Mac.

use culprit_core::clock::gap;
use culprit_core::cpu::{core_usage, process_rates};
use culprit_core::process::{ProcessId, Scan};
use culprit_macos::{clock, process, system};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::Duration;

fn scan() -> Scan {
    Scan {
        time: clock::now().unwrap(),
        processes: process::scan().unwrap(),
    }
}

fn id_of(scan: &Scan, pid: u32) -> ProcessId {
    let mut processes = scan.processes.iter();
    let process = processes.find(|process| process.id.pid == pid as i32);
    process.expect("the scan should include this process").id
}

/// Starts `yes`, which keeps one core busy until it's stopped.
fn start_busy_process() -> Child {
    Command::new("yes").stdout(Stdio::null()).spawn().unwrap()
}

/// Seconds of CPU a process has used, according to `ps`, which prints it as "0:01.21".
fn cpu_seconds_from_ps(pid: u32) -> f64 {
    let output = Command::new("ps")
        .args(["-o", "time=", "-p", &pid.to_string()])
        .output()
        .unwrap();
    let text = String::from_utf8(output.stdout).unwrap();
    let (minutes, seconds) = text.trim().split_once(':').unwrap();
    minutes.parse::<f64>().unwrap() * 60.0 + seconds.parse::<f64>().unwrap()
}

#[test]
fn rate_matches_ps() {
    let mut busy = start_busy_process();
    let pid = busy.id();

    // Ask `ps` on both sides of each scan. What we measure has to be in between.
    let outer_start = cpu_seconds_from_ps(pid);
    let before = scan();
    let cores_before = system::read().cores.unwrap();
    let inner_start = cpu_seconds_from_ps(pid);
    thread::sleep(Duration::from_millis(1500));
    let inner_end = cpu_seconds_from_ps(pid);
    let after = scan();
    let cores_after = system::read().cores.unwrap();
    let outer_end = cpu_seconds_from_ps(pid);
    busy.kill().unwrap();
    busy.wait().unwrap();

    let rate = process_rates(&before, &after)[&id_of(&after, pid)].unwrap();
    let seconds = (after.time.awake_ns - before.time.awake_ns) as f64 / 1e9;
    let used = rate * seconds;
    // `ps` rounds to a hundredth of a second.
    let least = inner_end - inner_start - 0.02;
    let most = outer_end - outer_start + 0.02;
    assert!(
        used >= least && used <= most,
        "measured {used:.3} s of CPU, but ps says {least:.3} to {most:.3}"
    );

    let gap = gap(&before.time, &after.time);
    let cores = core_usage(&cores_before, &cores_after, gap).unwrap();
    let busy_cores: f64 = cores.iter().sum();
    assert!(
        busy_cores > rate - 0.2,
        "{busy_cores:.2} cores were busy, but one process used {rate:.2}"
    );
}

#[test]
fn new_process_is_told_apart_from_a_missed_one() {
    let mut missed = start_busy_process();
    thread::sleep(Duration::from_millis(100));
    let mut before = scan();
    // Pretend this scan didn't see it.
    let missed_id = id_of(&before, missed.id());
    before.processes.retain(|process| process.id != missed_id);

    let mut new = start_busy_process();
    thread::sleep(Duration::from_millis(500));
    let after = scan();
    let new_id = id_of(&after, new.id());
    for process in [&mut missed, &mut new] {
        process.kill().unwrap();
        process.wait().unwrap();
    }

    let rates = process_rates(&before, &after);
    assert_eq!(rates[&missed_id], None);
    let new_rate = rates[&new_id].expect("a new process should have a rate");
    assert!(new_rate > 0.0);
}
