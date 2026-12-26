//! These run against the real Mac, so they check what macOS actually reports.

mod common;

use common::Helper;
use culprit_core::process::{ProcessSample, Reading};
use culprit_macos::process::{limits, scan};
use std::collections::HashSet;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::symlink;
use std::os::unix::process::parent_id;
use std::panic::{self, AssertUnwindSafe};
use std::path::Path;
use std::process::{self, Command, Stdio};
use std::time::{Duration, Instant};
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

/// Turns a CPU reading into seconds.
fn seconds(cpu_ns: Option<Reading>) -> f64 {
    cpu_ns.expect("CPU time should be readable").value as f64 / 1e9
}

/// Seconds of CPU time a process has used, according to `ps`, which prints it as "0:01.21".
fn cpu_seconds_from_ps(pid: i32) -> f64 {
    let output = Command::new("ps")
        .args(["-o", "time=", "-p", &pid.to_string()])
        .output()
        .unwrap();
    let text = String::from_utf8(output.stdout).unwrap();
    let (minutes, seconds) = text.trim().split_once(':').unwrap();
    minutes.parse::<f64>().unwrap() * 60.0 + seconds.parse::<f64>().unwrap()
}

#[test]
fn finds_itself() {
    let own_pid = process::id() as i32;
    let first = scan().unwrap().processes;
    let second = scan().unwrap().processes;

    let me = find(&first, own_pid).expect("the test process should be in the scan");
    assert_eq!(me.parent_pid, parent_id() as i32);
    assert_eq!(me.user_id, number_from("id", &["-u"]));
    assert!(me.footprint.is_some_and(|footprint| footprint.value > 0));
    assert!(me.cpu_ns.is_some_and(|cpu| cpu.value > 0));
    assert_eq!(find(&second, own_pid).unwrap().id, me.id);
}

#[test]
fn records_the_core_count() {
    let expected = number_from("sysctl", &["-n", "hw.logicalcpu"]);
    assert_eq!(scan().unwrap().core_count.get(), expected);
}

/// Every process in `ps`, as its PID, parent, user and start time.
fn list_from_ps() -> HashSet<String> {
    let output = Command::new("ps")
        .args(["-axo", "pid=,ppid=,ruid=,lstart="])
        .output()
        .unwrap();
    let text = String::from_utf8(output.stdout).unwrap();
    text.lines().map(str::to_string).collect()
}

#[test]
fn lists_everything_ps_does() {
    let before = list_from_ps();
    let scan = scan().unwrap();
    let after = list_from_ps();

    // Anything in both was running during the scan, and kept the same parent.
    let steady: Vec<_> = before.intersection(&after).collect();
    assert!(steady.len() > 100, "only {} processes", steady.len());
    for line in steady {
        let mut fields = line.split_whitespace();
        let mut number = || fields.next().unwrap().parse::<i32>().unwrap();
        let (pid, parent, user) = (number(), number(), number());
        let found = find(&scan.processes, pid).unwrap_or_else(|| panic!("missed {line}"));
        assert_eq!(found.parent_pid, parent, "{line}");
        assert_eq!(found.user_id as i32, user, "{line}");
    }
    // `ps` leaves this one out.
    assert_eq!(find(&scan.processes, 0).unwrap().name, "kernel_task");

    let pids: HashSet<_> = scan.processes.iter().map(|p| p.id.pid).collect();
    assert_eq!(pids.len(), scan.processes.len(), "listed something twice");
}

// Child CPU depends on this: a parent read after its child could already include its CPU.
#[test]
fn reads_parents_before_their_children() {
    let samples = scan().unwrap().processes;

    let position = |pid| samples.iter().position(|sample| sample.id.pid == pid);
    let mut checked = 0;
    for (child, sample) in samples.iter().enumerate() {
        // kernel_task is its own parent.
        if let Some(parent) = position(sample.parent_pid)
            && sample.id.pid != 0
        {
            assert!(parent < child, "{sample:?} came before its parent");
            checked += 1;
        }
    }
    assert!(checked > 100, "only checked {checked}");
}

#[test]
fn measures_how_long_it_took() {
    let started = Instant::now();
    let scan = scan().unwrap();
    let elapsed = started.elapsed();
    assert!(scan.took <= elapsed);
    // The scan is nearly all we timed, so the two should be close.
    assert!(scan.took > elapsed / 2, "{:?} of {elapsed:?}", scan.took);
}

#[test]
fn child_has_us_as_parent() {
    let helper = Helper::start(Command::new("sleep").arg("10"));
    let samples = scan().unwrap().processes;

    let found = find(&samples, helper.child.id() as i32).expect("the child should be in the scan");
    assert_eq!(found.parent_pid, process::id() as i32);
    assert_eq!(found.name, "sleep");
}

// Apple silicon counts CPU time in ticks, so this catches a wrong conversion.
#[test]
fn cpu_time_matches_ps() {
    let busy = Helper::busy();
    let pid = busy.child.id() as i32;
    thread::sleep(Duration::from_millis(1200));

    // Pausing it keeps its CPU time still while we read it twice.
    let paused = Command::new("kill")
        .args(["-STOP", &pid.to_string()])
        .status()
        .unwrap();
    let samples = scan().unwrap().processes;
    let from_ps = cpu_seconds_from_ps(pid);
    drop(busy);

    assert!(paused.success());
    let from_scan = seconds(find(&samples, pid).unwrap().cpu_ns);
    assert!(
        from_ps > 0.5,
        "only used {from_ps} s, too little to compare"
    );
    assert!(
        (from_scan - from_ps).abs() < 0.05,
        "scan says {from_scan} s, ps says {from_ps} s"
    );
}

// The shell starts a busy child, then pauses it and reaps it when we send a line.
#[test]
fn childs_cpu_moves_to_its_parent_once_reaped() {
    let script = "ulimit -t 10; yes > /dev/null & read _; kill -STOP $!; echo paused; \
                  read _; kill -KILL $!; wait $!; echo reaped; read _";
    let mut helper = Helper::start(
        Command::new("sh")
            .args(["-c", script])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null()),
    );
    let shell = &mut helper.child;
    let pid = shell.id() as i32;
    let mut to_shell = shell.stdin.take().unwrap();
    let mut from_shell = BufReader::new(shell.stdout.take().unwrap()).lines();

    thread::sleep(Duration::from_millis(500));
    to_shell.write_all(b"\n").unwrap();
    assert_eq!(from_shell.next().unwrap().unwrap(), "paused");
    let before = scan().unwrap().processes;

    to_shell.write_all(b"\n").unwrap();
    assert_eq!(from_shell.next().unwrap().unwrap(), "reaped");
    let after = scan().unwrap().processes;

    let child = before
        .iter()
        .find(|sample| sample.parent_pid == pid && sample.name == "yes")
        .expect("the busy child should be in the scan");
    let used_by_child = seconds(child.cpu_ns);
    assert!(used_by_child > 0.1, "only used {used_by_child} s");
    assert_eq!(seconds(find(&before, pid).unwrap().children_cpu_ns), 0.0);

    let given_to_parent = seconds(find(&after, pid).unwrap().children_cpu_ns);
    assert!(
        (given_to_parent - used_by_child).abs() < 0.05,
        "the child used {used_by_child} s, its parent was given {given_to_parent} s"
    );
    let shells_own = seconds(find(&after, pid).unwrap().cpu_ns);
    assert!(shells_own < 0.1, "the shell itself used {shells_own} s");
}

// Claude Code's `claude` command is a symlink, so this is how it looks in a scan.
#[test]
fn path_is_the_real_file_behind_a_symlink() {
    let link = Path::new(env!("CARGO_TARGET_TMPDIR")).join("claude");
    let _ = fs::remove_file(&link);
    symlink("/bin/sleep", &link).unwrap();

    let helper = Helper::start(Command::new(&link).arg("10"));
    let samples = scan().unwrap().processes;

    let found = find(&samples, helper.child.id() as i32).expect("the child should be in the scan");
    assert_eq!(found.name, "sleep");
    assert_eq!(found.path.as_deref(), Some("/bin/sleep"));
}

// The daemon keeps them for every process, so spare room in them adds up.
#[test]
fn names_and_paths_take_no_extra_room() {
    let samples = scan().unwrap().processes;

    let paths = samples.iter().filter_map(|sample| sample.path.as_ref());
    assert!(paths.clone().count() > 100);
    for text in samples.iter().map(|sample| &sample.name).chain(paths) {
        assert!(text.capacity() < text.len() + 32, "{text:?}");
    }
}

#[test]
fn spots_a_zombie() {
    // `true` exits at once and stays a zombie until it's dropped.
    let helper = Helper::start(&mut Command::new("true"));
    let pid = helper.child.id() as i32;

    let mut seen_as_zombie = false;
    for _ in 0..50 {
        if find(&scan().unwrap().processes, pid).is_some_and(|sample| sample.zombie) {
            seen_as_zombie = true;
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }

    assert!(seen_as_zombie, "the exited child should be a zombie");
}

// Assumes the tests don't run as root, which can read every process.
#[test]
fn hides_root_usage_instead_of_reporting_zero() {
    let samples = scan().unwrap().processes;

    let launchd = find(&samples, 1).expect("launchd is always PID 1");
    assert_eq!(launchd.name, "launchd");
    assert_eq!(launchd.footprint, None);
    assert_eq!(launchd.cpu_ns, None);
    assert_eq!(launchd.children_cpu_ns, None);
}

#[test]
fn helpers_are_stopped_when_a_test_panics() {
    let mut pids = Vec::new();
    let result = panic::catch_unwind(AssertUnwindSafe(|| {
        let script = "ulimit -t 10; yes > /dev/null & wait";
        let helper = Helper::start(Command::new("sh").args(["-c", script]));
        let shell = helper.child.id() as i32;
        while pids.len() < 2 {
            let samples = scan().unwrap().processes;
            let family = samples
                .iter()
                .filter(|sample| sample.id.pid == shell || sample.parent_pid == shell);
            pids = family.map(|sample| sample.id).collect();
        }
        panic!("on purpose");
    }));
    assert!(result.is_err());

    // The shell's child is collected by launchd, which can take a moment.
    for _ in 0..50 {
        let samples = scan().unwrap().processes;
        if !samples.iter().any(|sample| pids.contains(&sample.id)) {
            return;
        }
        thread::sleep(Duration::from_millis(20));
    }
    panic!("some of {pids:?} are still running");
}

#[test]
fn limits_match_the_terminal() {
    let limits = limits().unwrap();

    let total = number_from("sysctl", &["-n", "kern.maxproc"]);
    let per_user = number_from("sysctl", &["-n", "kern.maxprocperuid"]);
    assert_eq!(limits.total, total);
    assert_eq!(limits.per_user, per_user);
}
