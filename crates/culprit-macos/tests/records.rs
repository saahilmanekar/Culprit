//! Packs real scans into records and checks they come back the same.

mod common;

use common::Helper;
use culprit_core::process::{ProcessSample, Scan};
use culprit_core::records::IdentityTable;
use culprit_macos::process::scan;
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

fn find(scan: &Scan, pid: u32) -> &ProcessSample {
    let mut processes = scan.processes.iter();
    processes.find(|p| p.id.pid == pid as i32).unwrap()
}

#[test]
fn real_scans_survive_a_program_change() {
    // It says when it's ready, then turns into `sleep` once we send it a line.
    let mut helper = Helper::start(
        Command::new("sh")
            .args(["-c", "echo ready; read line; exec sleep 10"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped()),
    );
    let pid = helper.child.id();
    let mut output = BufReader::new(helper.child.stdout.take().unwrap());
    output.read_line(&mut String::new()).unwrap();

    let mut table = IdentityTable::default();
    let before = scan().unwrap();
    let before_records = table.pack(&before.processes).unwrap();

    let mut input = helper.child.stdin.take().unwrap();
    input.write_all(b"go\n").unwrap();
    let started = Instant::now();
    let after = loop {
        let now = scan().unwrap();
        if find(&now, pid).name == "sleep" {
            break now;
        }
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "it never changed"
        );
        thread::sleep(Duration::from_millis(20));
    };
    let after_records = table.pack(&after.processes).unwrap();

    let (old, new) = (find(&before, pid), find(&after, pid));
    assert_eq!(old.id, new.id);
    assert_ne!(old.name, new.name);
    assert_ne!(old.path, new.path);

    // Comparing the lists also compares their order.
    assert_eq!(table.unpack(&before_records).unwrap(), before.processes);
    assert_eq!(table.unpack(&after_records).unwrap(), after.processes);
}
