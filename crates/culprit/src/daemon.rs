mod report;
mod schedule;

use crate::writer::{Stopped, Writer};
use culprit_core::clock::Timestamp;
use culprit_core::gaps::RecordingGap;
use culprit_core::history::History;
use culprit_core::process::{LedgerCheck, LedgerState, Scan};
use culprit_core::store::{self, Store, StoreError};
use culprit_core::summaries::Finished;
use culprit_macos::allocation::allocated_size;
use culprit_macos::apps::bundle_id;
use culprit_macos::process::{self, Scanner};
use culprit_macos::{clock, signals, system};
use report::Report;
use schedule::Schedule;
use std::fs::{File, TryLockError};
use std::io::{self, Write};
use std::mem;
use std::path::Path;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::Instant;

/// Records until it's told to stop. Only `Ok` if everything was saved.
///
/// The error is a message for the user, and never has a path in it.
pub fn run(home: &Path) -> Result<(), String> {
    let cannot_start = |error: StoreError| format!("Culprit can't start: {error}.");

    let stop = signals::stop_requests().map_err(|error| cannot_start(error.into()))?;
    let folder = home.join("Library/Application Support/Culprit");
    let user_id = process::user_id();
    store::prepare_folder(&folder, user_id).map_err(cannot_start)?;
    // Before anything looks at the database.
    if !lock(&folder).map_err(|error| cannot_start(error.into()))? {
        return Err("Culprit is already running.".into());
    }
    let store = Store::open(&folder.join("culprit.sqlite"), user_id).map_err(cannot_start)?;
    let now = clock::now().ok_or("Culprit can't start: it couldn't read the clocks.")?;
    let (writer, _) = Writer::start(store, &now).map_err(cannot_start)?;

    say("Recording. Press Ctrl+C to stop.");
    let mut recorder = Recorder::new(writer, now);
    recorder.record(&stop);
    recorder.finish()
}

/// Returns `false` if another Culprit has the lock.
///
/// It's never given back, so macOS does that once this process has ended, however it ends. Any
/// sooner would be wrong, because a stuck writer can still be using the database when everything
/// else has stopped.
fn lock(folder: &Path) -> io::Result<bool> {
    let folder = File::open(folder)?;
    match folder.try_lock() {
        Ok(()) => {
            mem::forget(folder);
            Ok(true)
        }
        Err(TryLockError::WouldBlock) => Ok(false),
        Err(TryLockError::Error(error)) => Err(error),
    }
}

/// Unlike `println`, this doesn't crash if the terminal is gone.
fn say(text: &str) {
    let _ = writeln!(io::stdout(), "{text}");
}

/// Takes the samples and hands on what's finished. Saving happens on the writer's thread.
struct Recorder {
    scanner: Scanner,
    history: History,
    writer: Writer,
    /// The last one that was accepted.
    last_scan: Option<Timestamp>,
    /// When the newest sample or scan was taken, or when we started.
    newest: Timestamp,
    problem: Option<String>,
    report: Report,
    /// In the last scan. Starts as it would be without `ledger`.
    ledger: LedgerState,
}

impl Recorder {
    fn new(writer: Writer, now: Timestamp) -> Self {
        Self {
            scanner: Scanner::new(),
            history: History::new(allocated_size, bundle_id),
            writer,
            last_scan: None,
            newest: now,
            problem: None,
            report: Report::new(Instant::now()),
            ledger: LedgerState::default(),
        }
    }

    /// Goes on until there's a request to stop, or nothing can be saved any more.
    fn record(&mut self, stop: &Receiver<()>) {
        let mut schedule = Schedule::new(Instant::now());
        loop {
            let wait = schedule.next().saturating_duration_since(Instant::now());
            if stop.recv_timeout(wait) != Err(RecvTimeoutError::Timeout) {
                return;
            }
            let turn = schedule.take_turn(Instant::now());
            self.skip(turn.missed, turn.missed_scans);
            self.take_sample();
            if turn.with_scan {
                let scan = self.scanner.scan();
                self.add_scan(scan);
            }
            if !self.check_writer() {
                return;
            }
            if let Some(line) = self.report.finish_turn(Instant::now()) {
                say(&line);
            }
        }
    }

    fn skip(&mut self, turns: u64, scans: u64) {
        self.report.missed(turns);
        for _ in 0..scans {
            match clock::now() {
                Some(now) => self.history.add_skipped(&now),
                None => self.history.add_failed(None),
            }
        }
    }

    fn take_sample(&mut self) {
        let Some(sample) = system::read() else {
            self.report.failed();
            return;
        };
        self.writer.set_pressure(sample.pressure);
        let time = sample.time.clone();
        match self.history.add_system_sample(sample) {
            Ok(()) => self.newest = time,
            Err(_) => self.report.failed(),
        }
    }

    fn add_scan(&mut self, scan: io::Result<Scan>) {
        let Ok(scan) = scan else {
            self.history.add_failed(clock::now().as_ref());
            self.report.failed();
            return;
        };
        let (time, took) = (scan.time.clone(), scan.took);
        self.note_ledger(scan.ledger);
        // If it's turned away, the history has counted it as missed.
        let Ok(added) = self.history.add_scan(scan) else {
            self.report.failed();
            return;
        };
        self.report.scanned(took);

        let before = self.last_scan.as_ref().zip(added.usage.as_ref());
        let gap = before
            .and_then(|(last, usage)| RecordingGap::between_scans(last, &usage.interval, &time));
        let finished = Finished {
            window: added.summary,
            minute: added.minute,
        };
        self.writer.add(finished, gap);
        self.newest = time.clone();
        self.last_scan = Some(time);
    }

    /// Says so when other users' processes can't be measured, or no longer.
    fn note_ledger(&mut self, now: LedgerState) {
        let first = self.last_scan.is_none();
        for (what, before, now) in [
            ("memory", self.ledger.memory, now.memory),
            ("CPU", self.ledger.cpu, now.cpu),
        ] {
            if now == before && !first {
                continue;
            }
            match now {
                LedgerCheck::Unavailable => say(&format!(
                    "This macOS doesn't let us measure the {what} of other users' processes."
                )),
                LedgerCheck::Failed => say(&format!(
                    "The {what} of other users' processes came out wrong, so it's left out until \
                     Culprit restarts."
                )),
                LedgerCheck::Unchecked | LedgerCheck::Passed => {}
            }
        }
        self.ledger = now;
    }

    /// Says so when saving stops or starts working. Returns `false` if the writer has crashed,
    /// because then nothing we record would ever be saved.
    fn check_writer(&mut self) -> bool {
        let status = self.writer.status();
        let problem = status.save_problem.or(status.cleanup_problem);
        if problem != self.problem {
            match &problem {
                Some(problem) => say(&format!("Can't save right now, will try again: {problem}.")),
                None => say("Saving works again."),
            }
            self.problem = problem;
        }
        status.is_running
    }

    fn finish(self) -> Result<(), String> {
        // If the clocks can't be read, the newest sample is at most a few seconds old.
        let now = clock::now().unwrap_or(self.newest);
        let stopped = self.writer.stop(now);
        // Saving is part of what we used.
        say(&self.report.total(Instant::now()));
        match stopped {
            Stopped::Clean => {
                say("Stopped. Everything was saved.");
                Ok(())
            }
            Stopped::Failed(error) => Err(format!(
                "Stopped, but the newest data couldn't be saved: {error}."
            )),
            Stopped::StillWriting => {
                Err("Gave up waiting for the disk, so the newest data may be lost.".into())
            }
            Stopped::Died => {
                Err("Stopped, because saving crashed. The newest data is lost.".into())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::writer::tests::crashed_writer;
    use culprit_core::gaps::Reason;
    use std::sync::mpsc;
    use std::time::{Duration, SystemTime};
    use std::{env, fs, thread};

    #[test]
    fn stops_with_an_error_when_the_writer_has_crashed() {
        let now = clock::now().unwrap();
        let mut recorder = Recorder::new(crashed_writer(), now);
        let (sender, stop) = mpsc::channel();
        // Only so that the test ends if it doesn't notice.
        thread::spawn(move || {
            thread::sleep(Duration::from_secs(5));
            let _ = sender.send(());
        });
        let before = Instant::now();
        recorder.record(&stop);
        assert!(before.elapsed() < Duration::from_secs(4));
        assert!(recorder.finish().unwrap_err().contains("lost"));
    }

    #[test]
    fn failed_scans_and_the_windows_around_them_are_saved() {
        let root = env::temp_dir().join(format!("culprit-daemon-{}", std::process::id()));
        let path = root.join("culprit.sqlite");
        let begin = clock::now().unwrap();
        let store = Store::open(&path, process::user_id()).unwrap();
        let (writer, _) = Writer::start(store, &begin).unwrap();
        let mut recorder = Recorder::new(writer, begin.clone());
        let scan = process::scan().unwrap();
        let after = |seconds: u64| {
            let mut time = begin.clone();
            time.awake_ns += seconds * 1_000_000_000;
            time.total_ns += seconds * 1_000_000_000;
            time.wall += Duration::from_secs(seconds);
            time
        };
        // One window, and then a scan that fails in the middle of the next one.
        for seconds in [1, 3, 5, 7, 9, 11, 13, 15, 17, 19] {
            recorder.add_scan(match seconds {
                15 => Err(io::Error::other("on purpose")),
                _ => Ok(Scan {
                    time: after(seconds),
                    ..scan.clone()
                }),
            });
        }
        assert_eq!(recorder.newest, after(19));
        assert!(matches!(recorder.writer.stop(after(20)), Stopped::Clean));

        let store = Store::open(&path, process::user_id()).unwrap();
        let everything = SystemTime::UNIX_EPOCH..after(100).wall;
        let windows = store.windows(everything).unwrap();
        assert_eq!(
            (&windows[0].start, &windows[0].end),
            (&after(1), &after(11))
        );
        let gaps = store.gaps().unwrap();
        let missed = &gaps[0];
        assert!(missed.reasons.contains(&Reason::MissedScans));
        assert_eq!(
            (&missed.start, &missed.end),
            (&Some(after(13)), &Some(after(17)))
        );
        assert_eq!((missed.failed_scans, missed.skipped_scans), (1, 0));
        assert!(gaps.last().unwrap().reasons.contains(&Reason::Stopped));
        fs::remove_dir_all(&root).unwrap();
    }
}
