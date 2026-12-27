//! Puts real scans in the ring and checks they come back the same, even when a process changes
//! in between.

mod common;

use common::{Helper, as_stored};
use culprit_core::history::History;
use culprit_core::process::{ProcessSample, Scan};
use culprit_macos::allocation::allocated_size;
use culprit_macos::apps::bundle_id;
use culprit_macos::process::scan;
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

fn find(scan: &Scan, pid: i32) -> &ProcessSample {
    let mut processes = scan.processes.iter();
    processes.find(|p| p.id.pid == pid).unwrap()
}

/// Runs a script that prints the PID to watch and changes it once it gets a line. Returns the
/// process before and after, once the ring has given both scans back unchanged.
fn watch_change(
    script: &str,
    changed: impl Fn(&ProcessSample) -> bool,
) -> (ProcessSample, ProcessSample) {
    let mut helper = Helper::start(
        Command::new("sh")
            .args(["-c", script])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped()),
    );
    let mut output = BufReader::new(helper.child.stdout.take().unwrap());
    let mut line = String::new();
    output.read_line(&mut line).unwrap();
    let pid = line.trim().parse().unwrap();

    let before = scan().unwrap();
    let mut input = helper.child.stdin.take().unwrap();
    input.write_all(b"go\n").unwrap();
    let started = Instant::now();
    let after = loop {
        let now = scan().unwrap();
        if changed(find(&now, pid)) {
            break now;
        }
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "it never changed"
        );
        thread::sleep(Duration::from_millis(20));
    };
    let (old, new) = (find(&before, pid).clone(), find(&after, pid).clone());
    assert_eq!(old.id, new.id);

    let mut history = History::new(allocated_size, bundle_id);
    history.add_scan(before.clone()).unwrap();
    let usage = history.add_scan(after.clone()).unwrap().usage.unwrap();
    // It's still the same process, so its CPU carries on.
    assert!(usage.average_cores[&old.id].is_some());

    let stored: Vec<_> = history.ring().scans().map(|s| s.unwrap().scan).collect();
    // This also compares the order of the processes.
    assert_eq!(stored, [before, after].map(as_stored));
    let replayed: Vec<_> = history.ring().replay().map(|r| r.unwrap().usage).collect();
    assert_eq!(replayed, [usage]);
    (old, new)
}

#[test]
fn real_scans_survive_a_program_change() {
    let script = "echo $$; read line; exec sleep 10";
    let (old, new) = watch_change(script, |process| process.name == "sleep");
    assert_ne!(old.name, new.name);
    assert_ne!(old.path, new.path);
}

#[test]
fn real_scans_survive_a_parent_change() {
    // Once the outer shell exits, macOS gives the inner one to launchd. The inner one prints its
    // own PID, so it has finished starting by then.
    let script = "sh -c 'echo $$; sleep 10; exit' & read line";
    let (old, new) = watch_change(script, |process| process.parent_pid == 1);
    assert!(old.parent_pid > 1);
    assert_eq!(old.name, new.name);
}
