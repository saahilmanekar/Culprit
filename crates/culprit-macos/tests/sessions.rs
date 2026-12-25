//! Checks on real processes that sessions are remembered, stored and replayed.

mod common;

use common::Helper;
use culprit_core::groups::{Group, ProcessGroups};
use culprit_core::history::History;
use culprit_core::lineage::ProcessTree;
use culprit_core::process::{ProcessId, Scan};
use culprit_macos::allocation::allocated_size;
use culprit_macos::apps::bundle_id;
use culprit_macos::process::scan;
use std::process::{self, Command};
use std::time::Duration;
use std::{env, fs, thread};

/// Keeps starting short children, and stops by itself.
const SHELL: &str = "n=0; while [ $n -lt 100 ]; do sleep 0.2; n=$((n+1)); done";

#[test]
#[ignore = "only runs as the agent in the test below"]
fn stand_in_agent() {
    if env::var_os("STAND_IN_AGENT").is_some() {
        let _ = Command::new("sh").args(["-c", SHELL]).status();
    }
}

/// Only what started after the agent, because the tests may be running inside a real one.
fn scan_since(agent: i32) -> Scan {
    let mut scan = scan().unwrap();
    let agent = scan.processes.iter().find(|p| p.id.pid == agent).unwrap();
    let started_at_us = agent.id.started_at_us;
    scan.processes
        .retain(|p| p.id.started_at_us >= started_at_us);
    scan
}

/// The PID of the agent whose session a process is in.
fn session_root(groups: &ProcessGroups, process: ProcessId) -> Option<i32> {
    let Group::Session(session) = &groups[&process] else {
        return None;
    };
    assert_eq!(session.agent.name(), "claude");
    Some(session.root.pid)
}

#[test]
fn a_real_session_outlives_its_agent() {
    // Agents are recognised by their path, so this test program pretends to be one.
    let folder = env::temp_dir().join(format!("culprit-sessions-{}", process::id()));
    fs::create_dir_all(&folder).unwrap();
    let program = folder.join("claude");
    fs::copy(env::current_exe().unwrap(), &program).unwrap();
    let mut agent = Helper::start(
        Command::new(&program)
            .args(["--exact", "stand_in_agent", "--ignored"])
            .env("STAND_IN_AGENT", "1"),
    );
    let agent_pid = agent.child.id() as i32;

    let mut history = History::new(allocated_size, bundle_id);
    let mut live = Vec::new();
    let mut shell: Option<ProcessId> = None;
    for _ in 0..100 {
        thread::sleep(Duration::from_millis(50));
        let scan = scan_since(agent_pid);
        let found = history.add_scan(scan.clone()).unwrap().groups;
        live.push(found.clone());
        let child = scan.processes.iter().find(|p| p.parent_pid == agent_pid);
        shell = child.map(|p| p.id);
        if let Some(shell) = shell {
            assert_eq!(session_root(&found, shell), Some(agent_pid));
            break;
        }
    }
    let shell = shell.expect("the agent should have started a shell");

    // Not collected, so it stays a zombie and the helper can still stop its group.
    agent.child.kill().unwrap();
    let mut newer = 0;
    for minutes in 1..=10 {
        thread::sleep(Duration::from_millis(100));
        let mut scan = scan_since(agent_pid);
        // As if they were a minute apart, so every scan with the agent running gets too old.
        scan.time.awake_ns += minutes * 60_000_000_000;
        scan.time.total_ns += minutes * 60_000_000_000;
        let found = history.add_scan(scan.clone()).unwrap().groups;
        live.push(found.clone());
        let tree = ProcessTree::new(&scan.processes);
        let left = scan.processes.iter().find(|p| p.id == shell).unwrap();
        assert_ne!(left.parent_pid, agent_pid);
        assert_eq!(tree.session_root_of(left), None);
        assert_eq!(session_root(&found, shell), Some(agent_pid));
        for child in scan.processes.iter().filter(|p| p.parent_pid == shell.pid) {
            assert_eq!(session_root(&found, child.id), Some(agent_pid));
            newer += 1;
        }
    }
    fs::remove_dir_all(&folder).unwrap();
    assert!(newer > 0, "the shell should have started more children");

    let stored: Vec<_> = history.ring().scans().map(Result::unwrap).collect();
    let dropped = live.len() - stored.len();
    assert_eq!(stored.len(), 10, "only the ones after the agent exited");
    assert!(stored.iter().map(|s| &s.groups).eq(&live[dropped..]));
    let replayed = history.ring().replay().map(|r| r.unwrap().groups);
    assert!(replayed.eq(live[dropped + 1..].iter().cloned()));
}
