//! These run against the real Mac, so they check what macOS actually reports.

use culprit_core::process::ProcessSample;
use culprit_macos::process::{limits, scan};
use std::os::unix::fs::symlink;
use std::os::unix::process::parent_id;
use std::path::Path;
use std::process::{self, Command};
use std::time::Duration;
use std::{fs, thread};

fn find(samples: &[ProcessSample], pid: i32) -> Option<&ProcessSample> {
    samples.iter().find(|sample| sample.id.pid == pid)
}

/// Runs a terminal command that prints a single number.
fn number_from(program: &str, args: &[&str]) -> u32 {
    let output = Command::new(program).args(args).output().unwrap();
    let text = String::from_utf8(output.stdout).unwrap();
    text.trim().parse().unwrap()
}

#[test]
fn finds_itself() {
    let own_pid = process::id() as i32;
    let first = scan().unwrap();
    let second = scan().unwrap();

    let me = find(&first, own_pid).expect("the test process should be in the scan");
    assert_eq!(me.parent_pid, parent_id() as i32);
    assert_eq!(me.user_id, number_from("id", &["-u"]));
    assert!(me.footprint.is_some_and(|bytes| bytes > 0));
    assert!(me.cpu_ns.is_some_and(|ns| ns > 0));
    assert_eq!(find(&second, own_pid).unwrap().id, me.id);
}

#[test]
fn child_has_us_as_parent() {
    let mut child = Command::new("sleep").arg("10").spawn().unwrap();
    let samples = scan().unwrap();
    child.kill().unwrap();
    child.wait().unwrap();

    let found = find(&samples, child.id() as i32).expect("the child should be in the scan");
    assert_eq!(found.parent_pid, process::id() as i32);
    assert_eq!(found.name, "sleep");
}

// Claude Code's `claude` command is a symlink, so this is how it looks in a scan.
#[test]
fn path_is_the_real_file_behind_a_symlink() {
    let link = Path::new(env!("CARGO_TARGET_TMPDIR")).join("claude");
    let _ = fs::remove_file(&link);
    symlink("/bin/sleep", &link).unwrap();

    let mut child = Command::new(&link).arg("10").spawn().unwrap();
    let samples = scan().unwrap();
    child.kill().unwrap();
    child.wait().unwrap();

    let found = find(&samples, child.id() as i32).expect("the child should be in the scan");
    assert_eq!(found.name, "sleep");
    assert_eq!(found.path.as_deref(), Some("/bin/sleep"));
}

#[test]
fn spots_a_zombie() {
    // `true` exits at once and stays a zombie until we call wait().
    let mut child = Command::new("true").spawn().unwrap();
    let pid = child.id() as i32;

    let mut seen_as_zombie = false;
    for _ in 0..50 {
        if find(&scan().unwrap(), pid).is_some_and(|sample| sample.zombie) {
            seen_as_zombie = true;
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    child.wait().unwrap();

    assert!(seen_as_zombie, "the exited child should be a zombie");
}

// Assumes the tests don't run as root, which can read every process.
#[test]
fn hides_root_usage_instead_of_reporting_zero() {
    let samples = scan().unwrap();

    let launchd = find(&samples, 1).expect("launchd is always PID 1");
    assert_eq!(launchd.name, "launchd");
    assert_eq!(launchd.footprint, None);
    assert_eq!(launchd.cpu_ns, None);
}

#[test]
fn limits_match_the_terminal() {
    let limits = limits().unwrap();

    let total = number_from("sysctl", &["-n", "kern.maxproc"]);
    let per_user = number_from("sysctl", &["-n", "kern.maxprocperuid"]);
    assert_eq!(limits.total, total);
    assert_eq!(limits.per_user, per_user);
}
