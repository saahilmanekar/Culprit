//! Compares what we say about other users' processes with what `ps` and `top` say.

mod common;

use common::Helper;
use culprit_core::process::{LedgerCheck, LedgerState, Scan, Source};
use culprit_macos::process::{Scanner, scan};
use std::collections::HashMap;
use std::process::Command;
use std::time::Duration;
use std::{env, thread};

fn output(program: &str, args: &[&str]) -> String {
    let output = Command::new(program).args(args).output().unwrap();
    String::from_utf8(output.stdout).unwrap()
}

/// Seconds of CPU by PID. `ps` can see every process because it runs as root.
fn cpu_from_ps() -> HashMap<i32, f64> {
    let text = output("ps", &["-axo", "pid=,time="]);
    let lines = text.lines().filter_map(|line| {
        let (pid, time) = line.trim().split_once(char::is_whitespace)?;
        let (minutes, seconds) = time.trim().split_once(':')?;
        let minutes: f64 = minutes.parse().ok()?;
        Some((
            pid.parse().ok()?,
            minutes * 60.0 + seconds.parse::<f64>().ok()?,
        ))
    });
    lines.collect()
}

/// Bytes by PID, which `top` rounds to three digits or so.
fn memory_from_top() -> HashMap<i32, f64> {
    let text = output("top", &["-l", "1", "-stats", "pid,mem"]);
    let lines = text.lines().filter_map(|line| {
        let (pid, memory) = line.trim().split_once(char::is_whitespace)?;
        let memory = memory.trim().trim_end_matches(['+', '-']);
        let (number, unit) = memory.split_at(memory.len().checked_sub(1)?);
        let unit = match unit {
            "K" => 1024.0,
            "M" => 1024.0 * 1024.0,
            "G" => 1024.0 * 1024.0 * 1024.0,
            _ => return None,
        };
        Some((pid.parse().ok()?, number.parse::<f64>().ok()? * unit))
    });
    lines.collect()
}

fn hidden(scan: &Scan) -> impl Iterator<Item = &culprit_core::process::ProcessSample> {
    scan.processes
        .iter()
        .filter(|p| p.footprint.is_some_and(|f| f.source == Source::Ledger))
}

#[test]
fn hidden_processes_match_ps_and_top_once_checked() {
    // Enough CPU for a check, however quiet the Mac is.
    let _busy = [Helper::busy(), Helper::busy()];
    let mut scanner = Scanner::new();
    let first = scanner.scan().unwrap();
    let unchecked = LedgerState {
        memory: LedgerCheck::Unchecked,
        cpu: LedgerCheck::Unchecked,
    };
    assert_eq!(first.ledger, unchecked);
    assert_eq!(hidden(&first).count(), 0, "used before it was checked");

    thread::sleep(Duration::from_millis(10_100));
    let second = scanner.scan().unwrap();
    // A new Mac can have too few big processes to check memory, and GitHub's do.
    if second.ledger.memory == LedgerCheck::Unchecked && env::var_os("CI").is_some() {
        return;
    }
    let ps_before = cpu_from_ps();
    let before = scanner.scan().unwrap();
    let passed = LedgerState {
        memory: LedgerCheck::Passed,
        cpu: LedgerCheck::Passed,
    };
    assert_eq!(before.ledger, passed);

    let top = memory_from_top();
    thread::sleep(Duration::from_secs(4));
    let after = scanner.scan().unwrap();
    let ps_after = cpu_from_ps();

    let (mut compared, mut off) = (0, Vec::new());
    let (mut ours, mut from_ps) = (0.0, 0.0);
    let earlier: HashMap<_, _> = hidden(&before).map(|p| (p.id, p)).collect();
    for process in hidden(&after) {
        assert_eq!(process.children_cpu_ns, None);
        assert_eq!(process.scheduling, None);
        let Some(earlier) = earlier.get(&process.id) else {
            continue;
        };
        let pid = process.id.pid;
        if let (Some(before), Some(after)) = (ps_before.get(&pid), ps_after.get(&pid)) {
            ours += (process.cpu_ns.unwrap().value - earlier.cpu_ns.unwrap().value) as f64 / 1e9;
            from_ps += after - before;
        }
        if let Some(top) = top.get(&pid) {
            compared += 1;
            let footprint = earlier.footprint.unwrap().value as f64;
            if (footprint - top).abs() > (top * 0.05).max(10e6) {
                off.push((&process.name, footprint, top));
            }
        }
    }
    assert!(compared > 50, "only compared {compared}");
    assert!(
        off.len() <= compared / 20,
        "{} of {compared}: {off:?}",
        off.len()
    );
    // `ps` measured a bit longer, because running `top` and itself took time.
    assert!(
        (ours - from_ps).abs() < 0.5 + from_ps * 0.1,
        "{ours} s, ps says {from_ps} s"
    );
}

#[test]
fn everything_else_is_the_same_without_ledger() {
    let scan = scan().unwrap();
    assert_eq!(scan.ledger, LedgerState::default());
    assert_eq!(hidden(&scan).count(), 0);
    let own = scan.processes.iter().filter(|p| p.cpu_ns.is_some());
    assert!(own.count() > 5);
}
