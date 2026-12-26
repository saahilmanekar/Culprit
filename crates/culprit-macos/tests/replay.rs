//! Checks that replaying real scans gives the same results as live did.

mod common;

use common::{Helper, as_stored};
use culprit_core::child_cpu::FoundCpu;
use culprit_core::history::History;
use culprit_core::replay::ReplayKind;
use culprit_macos::allocation::allocated_size;
use culprit_macos::apps::bundle_id;
use culprit_macos::process::scan;
use std::process::Command;
use std::thread;
use std::time::Duration;

/// Keeps starting short children in several generations, and stops by itself.
const FAMILY: &str = r#"
burn() { i=0; while [ $i -lt $1 ]; do i=$((i+1)); done; }
n=0
while [ $n -lt 200 ]; do
    (burn 3000; (burn 3000) & /usr/bin/true; wait)
    n=$((n+1))
done
"#;

#[test]
fn real_scans_replay_the_same_as_live() {
    let _family = Helper::start(Command::new("sh").args(["-c", FAMILY]));
    // Small enough that some scans get dropped along the way. It needs some room to spare,
    // because one more process can make the ring's lists take almost twice the memory.
    let one = {
        let mut history = History::new(allocated_size, bundle_id);
        history.add_scan(scan().unwrap()).unwrap();
        history.ring().retained_bytes()
    };
    let mut history = History::with_limit(one * 9 / 4, allocated_size, bundle_id);

    let mut live = Vec::new();
    for turn in 0..40 {
        thread::sleep(Duration::from_millis(40));
        let scan = scan().unwrap();
        if turn % 10 == 9 {
            history.add_skipped(&scan.time);
            continue;
        }
        let added = history.add_scan(scan.clone()).unwrap();
        live.push((as_stored(scan), added.groups, added.usage));
    }

    let replay = history.ring().replay();
    assert_eq!(replay.kind(), ReplayKind::Exact);
    let replayed: Vec<_> = replay
        .map(|result| result.map(|r| (r.scan, r.groups, Some(r.usage))).unwrap())
        .collect();
    let dropped = live.len() - replayed.len() - 1;
    println!(
        "{} scans replayed after {dropped} were dropped",
        replayed.len()
    );
    assert!(dropped >= 5 && replayed.len() >= 5);
    assert_eq!(replayed, live[dropped + 1..]);

    let results = replayed.iter().flat_map(|(_, _, usage)| usage);
    let mut found = results.flat_map(|usage| usage.found_cpu.values().flatten());
    assert!(
        found.any(|found| matches!(found, FoundCpu::Credited { ns, .. } if *ns > 0)),
        "the children should have been found"
    );
}
