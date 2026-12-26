//! Runs the real program, with a temporary home folder.

use culprit_core::gaps::{Reason, RecordingGap};
use culprit_core::store::Store;
use culprit_macos::process::user_id;
use std::collections::BTreeSet;
use std::fs::{self, Permissions};
use std::io::{BufRead, BufReader, Read};
use std::os::unix::fs::{FileExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, ChildStdout, Command, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant, SystemTime};
use std::{env, process};

/// Deleted at the end of the test.
struct Home(PathBuf);

impl Home {
    fn new(test: &str) -> Self {
        let home = env::temp_dir().join(format!("culprit-home-{test}-{}", process::id()));
        fs::create_dir_all(home.join("Library/Application Support")).unwrap();
        Self(home)
    }

    fn folder(&self) -> PathBuf {
        self.0.join("Library/Application Support/Culprit")
    }

    fn database(&self) -> PathBuf {
        self.folder().join("culprit.sqlite")
    }

    fn launch(&self) -> Daemon {
        let mut command = Command::new(env!("CARGO_BIN_EXE_culprit"));
        command
            .arg("daemon")
            .env("HOME", &self.0)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // Scripts often start programs with Ctrl+C turned off, and that's passed on to us.
        // SAFETY: `signal` is allowed between starting a process and running the program.
        unsafe {
            command.pre_exec(|| {
                libc::signal(libc::SIGINT, libc::SIG_DFL);
                Ok(())
            });
        }
        let mut child = command.spawn().unwrap();
        let output = BufReader::new(child.stdout.take().unwrap());
        Daemon { child, output }
    }

    /// Returns once it's recording.
    fn start(&self) -> Daemon {
        let mut daemon = self.launch();
        let mut line = String::new();
        daemon.output.read_line(&mut line).unwrap();
        assert!(line.starts_with("Recording"), "{line}");
        daemon
    }

    /// Only once nothing else has the database open.
    fn open(&self) -> Store {
        Store::open(&self.database(), user_id()).unwrap()
    }

    fn reasons(&self) -> Vec<BTreeSet<Reason>> {
        let gaps = self.open().gaps().unwrap();
        gaps.into_iter().map(|gap| gap.reasons).collect()
    }

    /// Returns whether it said that all went well, and everything it printed after it started.
    fn wait(&self, mut daemon: Daemon) -> (bool, String) {
        let before = Instant::now();
        let status = loop {
            if let Some(status) = daemon.child.try_wait().unwrap() {
                break status;
            }
            assert!(before.elapsed() < Duration::from_secs(20), "it didn't stop");
            sleep(Duration::from_millis(10));
        };
        let mut text = String::new();
        daemon.output.read_to_string(&mut text).unwrap();
        let mut errors = daemon.child.stderr.take().unwrap();
        errors.read_to_string(&mut text).unwrap();
        assert!(!text.contains("culprit-home"), "it printed a path: {text}");
        (status.success(), text)
    }

    fn stop(&self, daemon: Daemon, signal: i32) -> (bool, String) {
        daemon.send(signal);
        self.wait(daemon)
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Killed at the end of the test, if it's still running.
struct Daemon {
    child: Child,
    output: BufReader<ChildStdout>,
}

impl Daemon {
    fn send(&self, signal: i32) {
        // SAFETY: this only sends a signal. We haven't collected the process yet, so its PID
        // can't be anyone else's.
        assert_eq!(unsafe { libc::kill(self.child.id() as i32, signal) }, 0);
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn seconds(seconds: u64) {
    sleep(Duration::from_secs(seconds));
}

fn only(reason: Reason) -> BTreeSet<Reason> {
    BTreeSet::from([reason])
}

#[test]
fn records_until_its_told_to_stop_and_only_once_at_a_time() {
    let home = Home::new("records");
    let daemon = home.start();
    seconds(2);
    let (worked, text) = home.wait(home.launch());
    assert!(!worked);
    assert_eq!(text, "Culprit is already running.\n");
    seconds(12);
    let (worked, text) = home.stop(daemon, libc::SIGTERM);
    assert!(worked && text.contains("Everything was saved"), "{text}");
    assert!(text.contains("missed 0 of"), "{text}");

    let store = home.open();
    let windows = store
        .windows(SystemTime::UNIX_EPOCH..SystemTime::now())
        .unwrap();
    assert_eq!(windows.len(), 1);
    assert!((4..=6).contains(&windows[0].steps));
    assert_eq!(windows[0].steps, windows[0].continuous_steps);
    assert!(windows[0].workloads.len() > 5);
    let gaps = store.gaps().unwrap();
    let RecordingGap { reasons, start, .. } = &gaps[0];
    assert_eq!((gaps.len(), reasons), (1, &only(Reason::Stopped)));
    assert_eq!(start.as_ref(), Some(&windows[0].end));
}

#[test]
fn takes_the_lock_before_it_touches_the_database() {
    let home = Home::new("locked");
    fs::create_dir(home.folder()).unwrap();
    fs::set_permissions(home.folder(), Permissions::from_mode(0o700)).unwrap();
    let folder = fs::File::open(home.folder()).unwrap();
    folder.try_lock().unwrap();
    let (worked, text) = home.wait(home.launch());
    assert!(!worked && text.contains("already running"), "{text}");
    assert_eq!(fs::read_dir(home.folder()).unwrap().count(), 0);
}

#[test]
fn a_held_up_daemon_records_what_it_missed() {
    let home = Home::new("held-up");
    let daemon = home.start();
    seconds(3);
    daemon.send(libc::SIGSTOP);
    seconds(5);
    daemon.send(libc::SIGCONT);
    seconds(3);
    let (worked, text) = home.stop(daemon, libc::SIGINT);
    assert!(worked, "{text}");
    let gaps = home.open().gaps().unwrap();
    assert_eq!(gaps[0].reasons, only(Reason::MissedScans));
    assert!((1..=3).contains(&gaps[0].skipped_scans), "{gaps:?}");
    assert_eq!(gaps[0].failed_scans, 0);
    assert_eq!(gaps[1].reasons, only(Reason::Stopped));
    assert_eq!(gaps.len(), 2);
}

#[test]
fn the_next_start_knows_whether_it_was_stopped_or_killed() {
    let home = Home::new("killed");
    // Closing the terminal window counts as a normal stop.
    assert!(home.stop(home.start(), libc::SIGHUP).0);
    let daemon = home.start();
    seconds(1);
    assert!(!home.stop(daemon, libc::SIGKILL).0);
    // macOS has given the lock back.
    assert!(home.stop(home.start(), libc::SIGINT).0);
    let expected = [
        Reason::Stopped,
        Reason::NotRunning,
        Reason::Unexplained,
        Reason::Stopped,
    ];
    assert_eq!(home.reasons(), expected.map(only));
}

#[test]
fn never_says_that_everything_was_saved_if_it_wasnt() {
    let home = Home::new("not-saved");
    assert!(home.stop(home.start(), libc::SIGTERM).0);
    let daemon = home.start();
    // Nobody else can write until this is dropped.
    let other = rusqlite::Connection::open(home.database()).unwrap();
    other.busy_timeout(Duration::from_secs(5)).unwrap();
    other.execute_batch("BEGIN IMMEDIATE").unwrap();
    seconds(1);
    let before = Instant::now();
    let (worked, text) = home.stop(daemon, libc::SIGTERM);
    assert!(!worked);
    assert!(
        text.contains("couldn't be saved: SQLite reported DatabaseBusy"),
        "{text}"
    );
    assert!(!text.contains("Everything was saved"), "{text}");
    assert!(before.elapsed() < Duration::from_secs(8));
    drop(other);

    assert!(home.stop(home.start(), libc::SIGTERM).0);
    let expected = [
        Reason::Stopped,
        Reason::NotRunning,
        Reason::Unexplained,
        Reason::Stopped,
    ];
    assert_eq!(home.reasons(), expected.map(only));
}

#[test]
fn doesnt_start_if_the_database_isnt_safe_to_use() {
    let home = Home::new("unsafe");
    assert!(home.stop(home.start(), libc::SIGTERM).0);

    fs::set_permissions(home.folder(), Permissions::from_mode(0o755)).unwrap();
    let (worked, text) = home.wait(home.launch());
    assert!(!worked && text.contains("other users"), "{text}");
    fs::set_permissions(home.folder(), Permissions::from_mode(0o700)).unwrap();

    // Everything after the first page.
    let file = fs::OpenOptions::new()
        .write(true)
        .open(home.database())
        .unwrap();
    let size = file.metadata().unwrap().len();
    file.write_all_at(&vec![0xAA; size as usize - 4096], 4096)
        .unwrap();
    let damaged = fs::read(home.database()).unwrap();
    let (worked, text) = home.wait(home.launch());
    assert!(!worked && text.contains("damaged"), "{text}");
    assert!(fs::read(home.database()).unwrap() == damaged);
}
