mod queue;

use culprit_core::clock::Timestamp;
use culprit_core::gaps::{Reason, RecordingGap};
use culprit_core::store::{Store, StoreError};
use culprit_core::summaries::{Finished, Summary};
use culprit_core::system::Pressure;
use queue::{Batch, Queue};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const SAVE_EVERY: Duration = Duration::from_secs(60);
/// While memory pressure is critical, because the Mac may not last much longer.
const SAVE_EVERY_WHEN_CRITICAL: Duration = Duration::from_secs(10);
const CLEAN_UP_EVERY: Duration = Duration::from_secs(6 * 60 * 60);
/// How long `stop` waits. The disk can take longer, and nothing can interrupt that.
const LONGEST_STOP: Duration = Duration::from_secs(5);
/// Between tries while stopping.
const PAUSE: Duration = Duration::from_millis(100);

/// Saves summaries and gaps on its own thread, so a slow disk never holds up the next sample.
///
/// What's waiting is only in memory. If Culprit crashes, it's lost, and the next start records
/// the time since the last save as `Reason::Unexplained`.
#[derive(Debug)]
pub struct Writer {
    shared: Arc<Shared>,
    thread: JoinHandle<()>,
    result: Receiver<Result<(), StoreError>>,
}

/// How saving is going.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    /// If not, nothing gets saved any more, and what's added is dropped once the queue is full.
    pub is_running: bool,
    /// Rows that aren't saved yet, plus one for each summary.
    pub waiting_rows: usize,
    pub waiting_gaps: usize,
    /// Why the last save failed, without any paths. `None` once one works.
    pub save_problem: Option<String>,
    /// The same for the last cleanup.
    pub cleanup_problem: Option<String>,
}

/// How stopping went. Unless it's `Clean`, expect the next start to record an `Unexplained` gap.
#[derive(Debug)]
pub enum Stopped {
    /// Everything was saved, and the database is closed.
    Clean,
    /// Something couldn't be saved. The database is closed.
    Failed(StoreError),
    /// We gave up waiting, but the writer can still be using the database. No other program may
    /// open it until this process has ended. If it finishes before that, it still records the stop.
    StillWriting,
    /// The writer had already crashed.
    Died,
}

#[derive(Debug, Default)]
struct Shared {
    /// Never hold this while using the database.
    state: Mutex<State>,
    /// For a stop, or if the next save may be due sooner.
    changed: Condvar,
}

#[derive(Debug, Default)]
struct State {
    queue: Queue,
    critical: bool,
    stop: Option<Stop>,
    save_problem: Option<String>,
    cleanup_problem: Option<String>,
}

#[derive(Debug, Clone)]
struct Stop {
    time: Timestamp,
    /// When to stop trying again.
    deadline: Instant,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        // Sampling goes on, even if the writer crashed.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Writer {
    /// Records the start and then starts the thread, so call it before the first sample. Also
    /// returns the gap since the last run, if there is one.
    pub fn start(
        mut store: Store,
        now: &Timestamp,
    ) -> Result<(Self, Option<RecordingGap>), StoreError> {
        let gap = store.record_start(now)?;
        Ok((Self::with(store, Instant::now())?, gap))
    }

    fn with(database: impl Database, last_save: Instant) -> Result<Self, StoreError> {
        let shared = Arc::new(Shared::default());
        let (sender, result) = mpsc::channel();
        let worker = Worker::new(database, Arc::clone(&shared), last_save);
        let thread = thread::Builder::new()
            .name("writer".into())
            .spawn(move || {
                // Nobody listens any more if `stop` gave up.
                let _ = sender.send(worker.run());
            })?;
        Ok(Self {
            shared,
            thread,
            result,
        })
    }

    /// Takes what one scan finished, and what `RecordingGap::between_scans` says about the time
    /// before that scan. Call it in the order of the scans. It never waits for the disk.
    pub fn add(&self, finished: Finished, gap: Option<RecordingGap>) {
        self.shared.lock().queue.add(finished, gap);
    }

    /// Takes the memory pressure from each system sample. If one couldn't read it, the last
    /// reading still counts.
    pub fn set_pressure(&self, pressure: Option<Pressure>) {
        let Some(pressure) = pressure else { return };
        let critical = pressure == Pressure::Critical;
        let mut state = self.shared.lock();
        if state.critical != critical {
            state.critical = critical;
            self.shared.changed.notify_one();
        }
    }

    pub fn status(&self) -> Status {
        let state = self.shared.lock();
        Status {
            is_running: !self.thread.is_finished(),
            waiting_rows: state.queue.rows(),
            waiting_gaps: state.queue.gaps(),
            save_problem: state.save_problem.clone(),
            cleanup_problem: state.cleanup_problem.clone(),
        }
    }

    /// Saves everything that's waiting, records the stop and closes the database. Waits at most
    /// 5 s for that.
    pub fn stop(self, now: Timestamp) -> Stopped {
        self.stop_within(now, LONGEST_STOP)
    }

    fn stop_within(self, now: Timestamp, longest: Duration) -> Stopped {
        self.shared.lock().stop = Some(Stop {
            time: now,
            // The last try starts before this and can take more than a second, so this is early
            // enough to still hear what went wrong.
            deadline: Instant::now() + longest * 3 / 5,
        });
        self.shared.changed.notify_one();
        match self.result.recv_timeout(longest) {
            Ok(Ok(())) => Stopped::Clean,
            Ok(Err(error)) => Stopped::Failed(error),
            Err(RecvTimeoutError::Timeout) => Stopped::StillWriting,
            Err(RecvTimeoutError::Disconnected) => Stopped::Died,
        }
    }
}

/// What the writer needs from `Store`. Tests use one that gets stuck or fails.
trait Database: Send + 'static {
    fn save(
        &mut self,
        windows: &[Summary],
        minutes: &[Summary],
        gaps: &[RecordingGap],
    ) -> Result<(), StoreError>;
    fn record_stop(
        &mut self,
        now: &Timestamp,
        unfinished: &[RecordingGap],
    ) -> Result<(), StoreError>;
    fn remove_unused(&mut self) -> Result<bool, StoreError>;
    fn force_writes(&mut self, on: bool) -> Result<(), StoreError>;
    fn close(self) -> Result<(), StoreError>;
}

impl Database for Store {
    fn save(
        &mut self,
        windows: &[Summary],
        minutes: &[Summary],
        gaps: &[RecordingGap],
    ) -> Result<(), StoreError> {
        self.save_with_gaps(windows, minutes, gaps)
    }

    fn record_stop(
        &mut self,
        now: &Timestamp,
        unfinished: &[RecordingGap],
    ) -> Result<(), StoreError> {
        self.record_stop(now, unfinished)
    }

    fn remove_unused(&mut self) -> Result<bool, StoreError> {
        self.remove_unused()
    }

    fn force_writes(&mut self, on: bool) -> Result<(), StoreError> {
        self.force_writes(on)
    }

    fn close(self) -> Result<(), StoreError> {
        self.close()
    }
}

/// The part that runs on the thread, and the only one that uses the database.
struct Worker<D> {
    database: D,
    shared: Arc<Shared>,
    last_save: Instant,
    next_cleanup: Instant,
    /// In the middle of a save that takes more than one batch.
    saving: bool,
    /// How many of the next items to save one at a time, to find the one that can't be saved.
    alone: usize,
    forced: bool,
}

impl<D: Database> Worker<D> {
    fn new(database: D, shared: Arc<Shared>, now: Instant) -> Self {
        Self {
            database,
            shared,
            last_save: now,
            next_cleanup: now,
            saving: false,
            alone: 0,
            forced: false,
        }
    }

    fn run(mut self) -> Result<(), StoreError> {
        loop {
            let stop = self.shared.lock().stop.clone();
            if let Some(stop) = stop {
                return self.finish(&stop);
            }
            if !self.turn(Instant::now()) {
                self.wait();
            }
        }
    }

    /// Saves one batch or does one step of a cleanup, so a stop never has to wait for more than
    /// that. Returns whether there was anything to do.
    fn turn(&mut self, now: Instant) -> bool {
        let critical = self.shared.lock().critical;
        if self.saving || now >= self.next_save(critical) {
            if !self.saving {
                self.last_save = now;
            }
            // After an error, the rest waits for the next save.
            self.saving = self.save_some().unwrap_or(false);
            return true;
        }
        if now >= self.next_cleanup {
            let more = self.clean_up_some(critical);
            self.next_cleanup = match &more {
                Ok(true) => now,
                Ok(false) => now + CLEAN_UP_EVERY,
                Err(_) => now + SAVE_EVERY,
            };
            self.shared.lock().cleanup_problem = more.err().map(|error| error.to_string());
            return true;
        }
        false
    }

    fn next_save(&self, critical: bool) -> Instant {
        let every = if critical {
            SAVE_EVERY_WHEN_CRITICAL
        } else {
            SAVE_EVERY
        };
        self.last_save + every
    }

    /// Until there's something to do.
    fn wait(&self) {
        let state = self.shared.lock();
        if state.stop.is_some() {
            return;
        }
        let next = self.next_save(state.critical).min(self.next_cleanup);
        let wait = next.saturating_duration_since(Instant::now());
        // It doesn't matter why it woke up, because everything is checked again.
        drop(self.shared.changed.wait_timeout(state, wait));
    }

    /// Saves one batch, and returns whether there's more. After an error, nothing is lost: the
    /// batch goes back to where it was.
    fn save_some(&mut self) -> Result<bool, StoreError> {
        let most = if self.alone > 0 { 1 } else { usize::MAX };
        let (mut batch, critical) = {
            let mut state = self.shared.lock();
            (state.queue.take(most), state.critical)
        };
        if batch.is_empty() {
            return Ok(false);
        }

        let saved = self.save(&batch, critical);
        let mut state = self.shared.lock();
        let error = match saved {
            Ok(()) => {
                self.alone = self.alone.saturating_sub(1);
                state.save_problem = None;
                state.queue.saved();
                return Ok(!state.queue.is_empty());
            }
            Err(error) => error,
        };
        let refused = match error {
            StoreError::Stale => Some(Reason::Stale),
            StoreError::NotSavable(_) => Some(Reason::NotSavable),
            _ => None,
        };
        if let Some(reason) = refused {
            if let Some(gap) = batch.refused(reason) {
                state.queue.put_back(gap);
                return Ok(true);
            }
            if batch.len() > 1 {
                self.alone = batch.len();
                state.queue.put_back(batch);
                return Ok(true);
            }
        }
        state.save_problem = Some(error.to_string());
        state.queue.put_back(batch);
        Err(error)
    }

    fn save(&mut self, batch: &Batch, critical: bool) -> Result<(), StoreError> {
        self.force_writes(critical)?;
        self.database
            .save(&batch.windows, &batch.minutes, &batch.gaps)
    }

    fn clean_up_some(&mut self, critical: bool) -> Result<bool, StoreError> {
        self.force_writes(critical)?;
        self.database.remove_unused()
    }

    fn force_writes(&mut self, on: bool) -> Result<(), StoreError> {
        if self.forced != on {
            self.database.force_writes(on)?;
            self.forced = on;
        }
        Ok(())
    }

    /// Without the stop at the end, the next start takes this for a crash. So it's only recorded
    /// once everything else is saved.
    fn finish(mut self, stop: &Stop) -> Result<(), StoreError> {
        loop {
            let error = match self.save_some() {
                Ok(true) => continue,
                Ok(false) => {
                    let unfinished = self.shared.lock().queue.held().to_vec();
                    match self.database.record_stop(&stop.time, &unfinished) {
                        Ok(()) => return self.database.close(),
                        Err(error) => error,
                    }
                }
                Err(error) => error,
            };
            if Instant::now() + PAUSE >= stop.deadline {
                return Err(error);
            }
            thread::sleep(PAUSE);
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::queue::tests::{at, gap, summary, window};
    use super::queue::{MOST_ROWS, MOST_SUMMARIES};
    use super::*;
    use culprit_core::clock::Timestamp;
    use culprit_core::groups::{AppId, Group};
    use culprit_core::history::History;
    use culprit_core::process::{LedgerState, Scan};
    use culprit_core::store::MOST_GAPS;
    use culprit_core::summaries::Workload;
    use std::collections::{BTreeSet, HashSet};
    use std::os::unix::fs::MetadataExt;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};
    use std::time::SystemTime;
    use std::{env, fs, io};

    /// A folder that's deleted at the end of the test, with a database in it.
    struct Place(PathBuf);

    impl Place {
        fn new(test: &str) -> Self {
            let name = format!("culprit-writer-{test}-{}", std::process::id());
            let root = env::temp_dir().join(name);
            let _ = fs::remove_dir_all(&root);
            fs::create_dir(&root).unwrap();
            Self(root)
        }

        fn open(&self) -> Store {
            open(&self.0)
        }
    }

    impl Drop for Place {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn open(root: &Path) -> Store {
        let user_id = fs::metadata(root).unwrap().uid();
        Store::open(&root.join("data/culprit.sqlite"), user_id).unwrap()
    }

    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Call {
        Save {
            windows: usize,
            minutes: usize,
            gaps: usize,
        },
        Stop,
        CleanUp,
        Force(bool),
        Close,
    }

    /// Of a single window.
    const SAVE: Call = Call::Save {
        windows: 1,
        minutes: 0,
        gaps: 0,
    };

    /// What to do instead of a call that works.
    enum Fault {
        Fails(StoreError),
        /// It was saved, but the answer says otherwise.
        FailsAfterwards(StoreError),
        /// Only for cleanups.
        HasMore,
    }

    type Faults = Box<dyn FnMut(Call) -> Option<Fault> + Send>;

    /// A real database that misbehaves when it's told to.
    struct Pretend {
        store: Option<Store>,
        shared: Arc<Shared>,
        calls: Arc<Mutex<Vec<Call>>>,
        faults: Faults,
    }

    impl Pretend {
        fn call(
            &mut self,
            call: Call,
            real: impl FnOnce(&mut Store) -> Result<(), StoreError>,
        ) -> Result<bool, StoreError> {
            // Or a slow disk would hold up sampling.
            let free = self.shared.state.try_lock().is_ok();
            assert!(free, "{call:?} while holding the lock");
            self.calls.lock().unwrap().push(call);
            let fault = (self.faults)(call);
            if let Some(Fault::Fails(error)) = fault {
                return Err(error);
            }
            if let Some(store) = &mut self.store {
                real(store)?;
            }
            match fault {
                Some(Fault::FailsAfterwards(error)) => Err(error),
                other => Ok(other.is_some()),
            }
        }
    }

    impl Database for Pretend {
        fn save(
            &mut self,
            windows: &[Summary],
            minutes: &[Summary],
            gaps: &[RecordingGap],
        ) -> Result<(), StoreError> {
            let call = Call::Save {
                windows: windows.len(),
                minutes: minutes.len(),
                gaps: gaps.len(),
            };
            let real = |store: &mut Store| store.save_with_gaps(windows, minutes, gaps);
            self.call(call, real).map(|_| ())
        }

        fn record_stop(
            &mut self,
            now: &Timestamp,
            unfinished: &[RecordingGap],
        ) -> Result<(), StoreError> {
            let real = |store: &mut Store| store.record_stop(now, unfinished);
            self.call(Call::Stop, real).map(|_| ())
        }

        fn remove_unused(&mut self) -> Result<bool, StoreError> {
            self.call(Call::CleanUp, |store| store.remove_unused().map(|_| ()))
        }

        fn force_writes(&mut self, on: bool) -> Result<(), StoreError> {
            let real = |store: &mut Store| store.force_writes(on);
            self.call(Call::Force(on), real).map(|_| ())
        }

        fn close(mut self) -> Result<(), StoreError> {
            self.call(Call::Close, |_| Ok(()))?;
            self.store.map_or(Ok(()), Store::close)
        }
    }

    /// A worker without a thread, so the test decides when it does something and what time it is.
    struct Bench {
        worker: Worker<Pretend>,
        shared: Arc<Shared>,
        calls: Arc<Mutex<Vec<Call>>>,
        start: Instant,
    }

    impl Bench {
        fn new(
            store: Option<Store>,
            faults: impl FnMut(Call) -> Option<Fault> + Send + 'static,
        ) -> Self {
            let shared = Arc::new(Shared::default());
            let calls = Arc::default();
            let database = Pretend {
                store,
                shared: Arc::clone(&shared),
                calls: Arc::clone(&calls),
                faults: Box::new(faults),
            };
            let start = Instant::now();
            Self {
                worker: Worker::new(database, Arc::clone(&shared), start),
                shared,
                calls,
                start,
            }
        }

        fn add(&self, finished: Finished, gap: Option<RecordingGap>) {
            self.shared.lock().queue.add(finished, gap);
        }

        /// Does everything there is to do at this time, and returns the calls it took.
        fn run_at(&mut self, second: u64) -> Vec<Call> {
            let now = self.start + Duration::from_secs(second);
            for _ in 0..1_000 {
                if !self.worker.turn(now) {
                    return std::mem::take(&mut self.calls.lock().unwrap());
                }
            }
            panic!("it never gets done");
        }
    }

    fn disk_full() -> StoreError {
        let full = rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_FULL);
        StoreError::Sqlite(rusqlite::Error::SqliteFailure(full, None))
    }

    fn missing_disk() -> StoreError {
        StoreError::Io(io::Error::other("the disk is gone"))
    }

    fn windows(store: &Store) -> Vec<(Timestamp, Timestamp)> {
        let windows = store.windows(SystemTime::UNIX_EPOCH..at(1_000_000_000).wall);
        let times = windows.unwrap().into_iter();
        times.map(|window| (window.start, window.end)).collect()
    }

    /// Lets the test hold up every call, and then let them all go on.
    fn stuck() -> (
        impl FnMut(Call) -> Option<Fault>,
        Receiver<Call>,
        mpsc::Sender<()>,
    ) {
        let (reached, calls) = mpsc::channel();
        let (go_on, wait) = mpsc::channel::<()>();
        let faults = move |call| {
            let _ = reached.send(call);
            // Fails right away once the sender is gone.
            let _ = wait.recv();
            None
        };
        (faults, calls, go_on)
    }

    #[test]
    fn a_stuck_disk_never_blocks_sampling() {
        let (faults, calls, go_on) = stuck();
        let mut bench = Bench::new(None, faults);
        bench.add(window(0, 500), None);
        let shared = Arc::clone(&bench.shared);
        let worker = thread::spawn(move || {
            bench.run_at(60);
            bench
        });
        assert_eq!(calls.recv().unwrap(), SAVE);
        // It's in the middle of a save now. Eleven hours of windows, every tenth after a gap.
        for n in 1..4_000 {
            let start = n * 10;
            let slept = (n % 10 == 0).then(|| gap(Reason::Slept, start, start + 1));
            // `add` waits for the lock, so this only gets past here if nobody keeps it.
            let mut state = shared.state.try_lock().unwrap();
            state.queue.add(window(start + 1, 100), slept);
            assert!(state.queue.rows() <= MOST_ROWS);
            assert!(state.queue.summaries() <= MOST_SUMMARIES);
            assert!(state.queue.gaps() <= MOST_GAPS);
        }
        assert!(!worker.is_finished());
        drop(go_on);
        let bench = worker.join().unwrap();
        let state = bench.shared.lock();
        assert_eq!((state.queue.rows(), state.queue.gaps()), (0, 0));
    }

    #[test]
    fn what_cannot_be_saved_becomes_a_gap_and_the_rest_is_saved() {
        let place = Place::new("refused");
        let mut store = place.open();
        store
            .save(&[summary(100, 110, 1)], &[summary(90, 100, 1)])
            .unwrap();
        let mut bench = Bench::new(Some(store), |_| None);
        // From before the newest ones that are saved.
        let mut old = window(50, 1);
        old.minute = Some(summary(40, 60, 1));
        bench.add(old, None);
        bench.add(window(110, 1), None);
        let mut unknown_boot = window(120, 1);
        unknown_boot.window.as_mut().unwrap().start.boot_id = None;
        let mut start = at(120);
        start.boot_id = None;
        bench.add(unknown_boot, Some(gap(Reason::Slept, 130, 140)));
        let mut last = window(140, 1);
        last.minute = Some(summary(100, 150, 1));
        bench.add(last, None);

        // All of it at once, then the same seven one by one, with a gap for three of them.
        let saves = bench.run_at(60);
        let saves = saves
            .iter()
            .filter(|call| matches!(call, Call::Save { .. }));
        assert_eq!(saves.count(), 1 + 7 + 3);
        assert_eq!(bench.run_at(120), []);
        assert_eq!(bench.shared.lock().save_problem, None);
        // Later ones go together again.
        bench.add(window(150, 1), None);
        bench.add(window(160, 1), None);
        let both = Call::Save {
            windows: 2,
            minutes: 0,
            gaps: 0,
        };
        assert_eq!(bench.run_at(180), [both]);

        let store = bench.worker.database.store.take().unwrap();
        let expected = [100, 110, 140, 150, 160].map(|start| (at(start), at(start + 10)));
        assert_eq!(windows(&store), expected);
        let lost = |reason, start, end| RecordingGap {
            windows: 1,
            ..RecordingGap::new(reason, Some(start), Some(end))
        };
        let expected = [
            lost(Reason::Stale, at(50), at(60)),
            RecordingGap {
                minutes: 1,
                ..gap(Reason::Stale, 40, 60)
            },
            lost(Reason::NotSavable, start, at(130)),
            gap(Reason::Slept, 130, 140),
        ];
        assert_eq!(store.gaps().unwrap(), expected);
    }

    #[test]
    fn errors_that_can_pass_are_tried_again_without_saving_twice() {
        let place = Place::new("retry");
        let mut tries = 0;
        let faults = move |call| {
            if !matches!(call, Call::Save { .. }) {
                return None;
            }
            tries += 1;
            match tries {
                1 => Some(Fault::Fails(disk_full())),
                2 => Some(Fault::Fails(StoreError::Full)),
                3 => Some(Fault::Fails(missing_disk())),
                4 => Some(Fault::FailsAfterwards(missing_disk())),
                _ => None,
            }
        };
        let mut bench = Bench::new(Some(place.open()), faults);
        for start in [0, 10, 20] {
            bench.add(window(start, 1), None);
        }
        bench.add(Finished::default(), Some(gap(Reason::Slept, 30, 40)));
        let all = |windows| Call::Save {
            windows,
            minutes: 0,
            gaps: 1,
        };
        assert_eq!(bench.run_at(60), [all(3), Call::CleanUp]);
        for problem in ["DiskFull", "another program", "macOS", "macOS"] {
            let state = bench.shared.lock();
            assert!(state.save_problem.as_ref().unwrap().contains(problem));
            assert_eq!((state.queue.rows(), state.queue.gaps()), (6, 1));
            drop(state);
            // It doesn't keep trying in between.
            let last_try = bench.worker.last_save.duration_since(bench.start).as_secs();
            assert_eq!(bench.run_at(last_try + 59), []);
            assert_eq!(bench.run_at(last_try + 60), [all(3)]);
        }
        assert_eq!(bench.shared.lock().save_problem, None);
        assert_eq!(bench.run_at(1_000), []);

        let store = bench.worker.database.store.take().unwrap();
        let expected = [0, 10, 20].map(|start| (at(start), at(start + 10)));
        assert_eq!(windows(&store), expected);
        assert_eq!(store.gaps().unwrap(), [gap(Reason::Slept, 30, 40)]);
    }

    #[test]
    fn saves_more_often_and_forces_it_only_while_critical() {
        let mut bench = Bench::new(None, |_| None);
        let writer_sees = |bench: &Bench, critical| bench.shared.lock().critical = critical;
        assert_eq!(bench.run_at(0), [Call::CleanUp]);
        bench.add(window(0, 1), None);
        assert_eq!(bench.run_at(59), []);
        assert_eq!(bench.run_at(60), [SAVE]);
        // Nothing new, so nothing to save. That still counts as a turn.
        assert_eq!(bench.run_at(120), []);
        bench.add(window(10, 1), None);
        assert_eq!(bench.run_at(179), []);
        assert_eq!(bench.run_at(180), [SAVE]);

        writer_sees(&bench, true);
        bench.add(window(20, 1), None);
        assert_eq!(bench.run_at(189), []);
        assert_eq!(bench.run_at(190), [Call::Force(true), SAVE]);
        bench.add(window(30, 1), None);
        assert_eq!(bench.run_at(199), []);
        assert_eq!(bench.run_at(200), [SAVE]);

        writer_sees(&bench, false);
        bench.add(window(40, 1), None);
        assert_eq!(bench.run_at(259), []);
        assert_eq!(bench.run_at(260), [Call::Force(false), SAVE]);
        // It has been a while since the last save, so it's due as soon as it's critical.
        bench.add(window(50, 1), None);
        assert_eq!(bench.run_at(300), []);
        writer_sees(&bench, true);
        assert_eq!(bench.run_at(301), [Call::Force(true), SAVE]);

        // The next cleanup isn't critical, so it isn't forced either.
        writer_sees(&bench, false);
        assert_eq!(bench.run_at(6 * 3_600 - 1), []);
        assert_eq!(bench.run_at(6 * 3_600), [Call::Force(false), Call::CleanUp]);
    }

    #[test]
    fn a_failed_setting_is_tried_again_before_the_next_save() {
        let mut fail = true;
        let faults = move |call| {
            let fails = call == Call::Force(true) && std::mem::take(&mut fail);
            fails.then(|| Fault::Fails(missing_disk()))
        };
        let mut bench = Bench::new(None, faults);
        bench.run_at(0);
        bench.shared.lock().critical = true;
        bench.add(window(0, 1), None);
        // Saving it anyway would look safer than it is.
        assert_eq!(bench.run_at(10), [Call::Force(true)]);
        assert_eq!(bench.run_at(20), [Call::Force(true), SAVE]);
    }

    #[test]
    fn saves_go_in_between_the_steps_of_a_cleanup() {
        let mut steps = 0;
        let faults = move |call| {
            steps += u32::from(call == Call::CleanUp);
            match steps {
                1 | 2 if call == Call::CleanUp => Some(Fault::HasMore),
                4 if call == Call::CleanUp => Some(Fault::Fails(missing_disk())),
                _ => None,
            }
        };
        let mut bench = Bench::new(None, faults);
        let mut turn = |second| {
            let now = bench.start + Duration::from_secs(second);
            let worked = bench.worker.turn(now);
            let calls = std::mem::take(&mut *bench.calls.lock().unwrap());
            assert_eq!(worked, !calls.is_empty());
            calls
        };
        assert_eq!(turn(0), [Call::CleanUp]);
        let shared = Arc::clone(&bench.shared);
        shared.lock().queue.add(window(0, 1), None);
        assert_eq!(turn(60), [SAVE]);
        assert_eq!(turn(60), [Call::CleanUp]);
        assert_eq!(turn(60), [Call::CleanUp]);
        assert_eq!(turn(61), []);
        // The fourth fails, and is tried again a minute later.
        let next = 60 + 6 * 3_600;
        shared.lock().queue.add(window(10, 1), None);
        assert_eq!(turn(next), [SAVE]);
        assert_eq!(turn(next), [Call::CleanUp]);
        assert!(shared.lock().cleanup_problem.is_some());
        assert_eq!(turn(next + 59), []);
        shared.lock().queue.add(window(20, 1), None);
        assert_eq!(turn(next + 60), [SAVE]);
        assert_eq!(turn(next + 60), [Call::CleanUp]);
        assert_eq!(shared.lock().cleanup_problem, None);
    }

    /// A real writer with its thread, on a database that misbehaves.
    fn writer(
        store: Option<Store>,
        faults: impl FnMut(Call) -> Option<Fault> + Send + 'static,
    ) -> Writer {
        let database = Pretend {
            store,
            // Nobody uses this one, because the writer makes its own.
            shared: Arc::default(),
            calls: Arc::default(),
            faults: Box::new(faults),
        };
        // Critical pressure makes the next save due in a second.
        Writer::with(database, Instant::now() - Duration::from_secs(9)).unwrap()
    }

    #[test]
    fn a_stop_saves_everything_first() {
        let place = Place::new("stop");
        let (writer, gap) = Writer::start(place.open(), &at(0)).unwrap();
        // Nothing was ever saved before.
        assert_eq!(gap, None);
        for n in 0..40 {
            writer.add(window(n * 10, 3), None);
        }
        // Scans were missed in the window that's still open.
        let missed = super::queue::tests::gap(Reason::MissedScans, 404, 408);
        writer.add(Finished::default(), Some(missed.clone()));
        let status = writer.status();
        assert!(status.is_running);
        assert_eq!((status.waiting_rows, status.waiting_gaps), (160, 1));
        // By now it's asleep, and nothing else would wake it for a minute.
        thread::sleep(Duration::from_millis(300));
        assert!(matches!(writer.stop(at(409)), Stopped::Clean));

        let store = place.open();
        assert_eq!(windows(&store).len(), 40);
        let stopped = super::queue::tests::gap(Reason::Stopped, 400, 409);
        assert_eq!(store.gaps().unwrap(), [missed, stopped]);
        let (writer, gap) = Writer::start(store, &at(500)).unwrap();
        let expected = super::queue::tests::gap(Reason::NotRunning, 409, 500);
        assert_eq!(gap, Some(expected));
        assert!(matches!(writer.stop(at(501)), Stopped::Clean));
    }

    #[test]
    fn a_stop_only_waits_for_one_step_of_a_cleanup() {
        // It would go on for a minute.
        let mut left = 600;
        let writer = writer(None, move |call| {
            if call != Call::CleanUp {
                return None;
            }
            thread::sleep(Duration::from_millis(100));
            left -= 1;
            (left > 0).then_some(Fault::HasMore)
        });
        thread::sleep(Duration::from_millis(150));
        let before = Instant::now();
        assert!(matches!(writer.stop(at(0)), Stopped::Clean));
        assert!(before.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn a_stuck_writer_is_given_up_and_never_looks_like_a_clean_stop() {
        let place = Place::new("stuck");
        let mut store = place.open();
        store.save(&[summary(0, 10, 1)], &[]).unwrap();
        let (faults, calls, go_on) = stuck();
        let writer = writer(Some(store), faults);
        assert_eq!(calls.recv().unwrap(), Call::CleanUp);
        writer.add(window(10, 1), None);
        let before = Instant::now();
        let longest = Duration::from_millis(300);
        let stopped = writer.stop_within(at(20), longest);
        assert!(matches!(stopped, Stopped::StillWriting));
        assert!(before.elapsed() >= longest);
        assert!(before.elapsed() < Duration::from_secs(3));

        // What the next start would find if the process ended now.
        let gap = place.open().record_start(&at(100)).unwrap().unwrap();
        assert_eq!(gap, super::queue::tests::gap(Reason::Unexplained, 10, 100));
        drop(go_on);
        while calls.recv().is_ok() {}
    }

    #[test]
    fn a_stop_that_fails_is_tried_again_until_time_is_up() {
        // Passes after a moment.
        let place = Place::new("stop-retry");
        let mut tries = 0;
        let stopping = writer(Some(place.open()), move |call| {
            tries += u32::from(matches!(call, Call::Save { .. } | Call::Stop));
            (tries < 3 || tries == 4).then(|| Fault::Fails(disk_full()))
        });
        stopping.add(window(0, 1), None);
        assert!(matches!(stopping.stop(at(20)), Stopped::Clean));
        let store = place.open();
        assert_eq!(windows(&store).len(), 1);
        assert_eq!(store.gaps().unwrap(), [gap(Reason::Stopped, 10, 20)]);

        // Never passes, so it doesn't say that it stopped. Without a real database, because
        // closing one can take longer than the time that's left.
        let failing = writer(None, |_| Some(Fault::Fails(disk_full())));
        failing.add(window(20, 1), None);
        let stopped = failing.stop_within(at(40), Duration::from_secs(2));
        let failed = matches!(stopped, Stopped::Failed(StoreError::Sqlite(_)));
        assert!(failed, "{stopped:?}");
    }

    // Each try waits about a second for another program, and longer on a slow Mac.
    #[test]
    fn a_stop_still_says_what_went_wrong_when_every_try_is_slow() {
        let stops = [1_000, 1_100, 1_200, 1_300, 1_400, 1_500].map(|ms| {
            thread::spawn(move || {
                let slow = writer(None, move |call| {
                    if !matches!(call, Call::Save { .. } | Call::Stop) {
                        return None;
                    }
                    thread::sleep(Duration::from_millis(ms));
                    Some(Fault::Fails(disk_full()))
                });
                slow.add(window(0, 1), None);
                (ms, slow.stop(at(20)))
            })
        });
        for stop in stops {
            let (ms, stopped) = stop.join().unwrap();
            assert!(
                matches!(stopped, Stopped::Failed(_)),
                "{ms} ms: {stopped:?}"
            );
        }
    }

    pub(crate) fn crashed_writer() -> Writer {
        let writer = writer(None, |_| panic!("on purpose"));
        while writer.status().is_running {
            thread::sleep(Duration::from_millis(1));
        }
        writer
    }

    #[test]
    fn a_crashed_writer_never_holds_up_sampling() {
        let writer = crashed_writer();
        for n in 0..3_000 {
            writer.add(window(n * 10, 9), None);
        }
        let status = writer.status();
        assert!(status.waiting_rows <= MOST_ROWS);
        assert_eq!(status.waiting_gaps, 1);
        assert!(matches!(writer.stop(at(30_000)), Stopped::Died));
    }

    #[test]
    fn pressure_wakes_the_writer() {
        let (sender, calls) = mpsc::channel();
        let writer = writer(None, move |call| {
            let _ = sender.send(call);
            None
        });
        assert_eq!(calls.recv().unwrap(), Call::CleanUp);
        for (pressure, critical) in [
            (Some(Pressure::Warning), false),
            (Some(Pressure::Critical), true),
            // It couldn't be read, so we still go by the last one.
            (None, true),
            (Some(Pressure::Normal), false),
        ] {
            writer.set_pressure(pressure);
            assert_eq!(writer.shared.lock().critical, critical);
        }
        writer.set_pressure(Some(Pressure::Critical));
        writer.add(window(0, 1), None);
        // Without waking up, it would sleep for a minute.
        let wait = Duration::from_secs(20);
        assert_eq!(calls.recv_timeout(wait).unwrap(), Call::Force(true));
        assert_eq!(calls.recv_timeout(wait).unwrap(), SAVE);
        assert!(matches!(writer.stop(at(10)), Stopped::Clean));
    }

    fn spans(times: impl IntoIterator<Item = (Timestamp, Timestamp)>) -> Vec<(u64, u64)> {
        let times = times.into_iter();
        times
            .map(|(start, end)| (start.total_ns, end.total_ns))
            .collect()
    }

    fn gap_spans(store: &Store) -> Vec<(u64, u64)> {
        let gaps = store.gaps().unwrap().into_iter();
        spans(gaps.map(|gap| (gap.start.unwrap(), gap.end.unwrap())))
    }

    /// The parts of the first one that aren't in any of the others.
    fn uncovered((mut from, to): (u64, u64), mut covered: Vec<(u64, u64)>) -> Vec<(u64, u64)> {
        covered.sort();
        covered.push((to, to));
        let mut holes = Vec::new();
        for (start, end) in covered {
            if from < start.min(to) {
                holes.push((from, start.min(to)));
            }
            from = from.max(end);
        }
        holes
    }

    /// The same for everything from the start of the recording, with windows and gaps.
    fn unexplained(store: &Store, now: &Timestamp) -> Vec<(u64, u64)> {
        let known = [spans(windows(store)), gap_spans(store)].concat();
        uncovered((at(0).total_ns, now.total_ns), known)
    }

    const KILLED: &str = "CULPRIT_TEST_KILLED";

    /// Saves as fast as it can until it's killed. Started by the test below.
    fn save_until_killed(root: &Path, first: u64) -> ! {
        let (faults, first) = (|_| None, first * 10);
        let mut store = open(root);
        store.record_start(&at(first)).unwrap();
        let mut bench = Bench::new(Some(store), faults);
        // Stops by itself if the test that started it is gone.
        let mut n = 0;
        while bench.start.elapsed() < Duration::from_secs(10) {
            let mut finished = window(first + n * 10, 40);
            if n % 6 == 5 {
                let start = first + (n - 5) * 10;
                finished.minute = Some(summary(start, start + 60, 60));
            }
            bench.add(finished, None);
            n += 1;
            if n % 6 == 0 {
                bench.run_at(n * 10);
            }
        }
        std::process::exit(1);
    }

    #[test]
    fn a_killed_process_leaves_whole_saves_and_the_next_start_says_so() {
        if let Some(root) = env::var_os(KILLED) {
            let (root, first) = root.to_str().unwrap().rsplit_once('+').unwrap();
            save_until_killed(Path::new(root), first.parse().unwrap());
        }
        let place = Place::new("killed");
        let mut first = 0;
        for round in 0..8 {
            let mut child = Command::new(env::current_exe().unwrap())
                .args(["--exact", "--test-threads=1"])
                .arg(
                    "writer::tests::a_killed_process_leaves_whole_saves_and_the_next_start_says_so",
                )
                .env(KILLED, format!("{}+{first}", place.0.display()))
                .stdout(Stdio::null())
                .spawn()
                .unwrap();
            let saved = place.0.join("data/culprit.sqlite-wal");
            let before = Instant::now();
            // Until it has saved something this time, and then a bit longer each round.
            while fs::metadata(&saved).map_or(0, |file| file.len()) < 200_000 {
                assert_eq!(child.try_wait().unwrap(), None, "it stopped by itself");
                assert!(before.elapsed() < Duration::from_secs(8));
                thread::sleep(Duration::from_millis(1));
            }
            thread::sleep(Duration::from_millis(7 * round));
            child.kill().unwrap();
            child.wait().unwrap();

            let mut store = place.open();
            let everything = SystemTime::UNIX_EPOCH..at(1_000_000_000).wall;
            let windows = store.windows(everything.clone()).unwrap();
            let minutes = store.minutes(everything).unwrap();
            // A save is always six windows and their minute.
            assert_eq!(windows.len(), 6 * minutes.len());
            assert!(windows.iter().all(|window| window.workloads.len() == 40));
            assert!(minutes.iter().all(|minute| minute.workloads.len() == 60));

            let last = windows.last().unwrap().end.clone();
            first = last.awake_ns / 10_000_000_000 - 100 + 50;
            let now = at(first * 10);
            let gap = store.record_start(&now).unwrap().unwrap();
            assert_eq!(gap.reasons, BTreeSet::from([Reason::Unexplained]));
            assert_eq!((gap.start, gap.end), (Some(last), Some(now.clone())));
            assert_eq!(unexplained(&store, &now), []);
            store.close().unwrap();
        }
    }

    struct Rng(u64);

    impl Rng {
        fn below(&mut self, limit: u64) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0 % limit
        }
    }

    fn scan(time: &Timestamp) -> Scan {
        Scan {
            time: time.clone(),
            took: Duration::from_millis(5),
            core_count: 8.try_into().unwrap(),
            processes: Vec::new(),
            exited_during: Vec::new(),
            ledger: LedgerState::default(),
        }
    }

    #[test]
    fn everything_is_saved_or_inside_a_gap() {
        let runs = thread::scope(|threads| {
            let runs: Vec<_> = (1..=60)
                .map(|run| threads.spawn(move || random_run(run)))
                .collect();
            let runs = runs.into_iter().map(|run| run.join().unwrap());
            runs.collect::<Vec<_>>()
        });
        let crashes: u32 = runs.iter().map(|(crashes, _)| crashes).sum();
        let dropped: u32 = runs.iter().map(|(_, dropped)| dropped).sum();
        // Otherwise this proves less than it says.
        assert!(crashes > 40 && dropped > 500, "{crashes} and {dropped}");
    }

    /// Returns how often it crashed, and how many windows it lost.
    ///
    /// Scans come from the real `History`, so windows and gaps end where they really would.
    fn random_run(run: u64) -> (u32, u32) {
        let mut crashes = 0;
        let place = Place::new(&format!("random-{run}"));
        let mut random = Rng(run * 7_919);
        let mut now = at(0);
        let mut added = HashSet::new();
        let mut added_minutes = 0;
        place.open().save(&[summary(0, 1, 1)], &[]).unwrap();
        now.awake_ns += 1_000_000_000;
        now.total_ns += 1_000_000_000;
        now.wall += Duration::from_secs(1);

        for part in 0..3 {
            let mut store = place.open();
            store.record_start(&now).unwrap();
            let mut faults = Rng(run * 104_729 + part);
            let mut outage = 0;
            let mut bench = Bench::new(Some(store), move |_| {
                if faults.below(8) == 0 {
                    outage = faults.below(30);
                }
                outage = outage.checked_sub(1)?;
                Some(match faults.below(4) {
                    // Then a window can be saved and still be dropped later, so not in every run.
                    0 if run.is_multiple_of(2) => Fault::FailsAfterwards(missing_disk()),
                    1 => Fault::Fails(StoreError::Full),
                    _ => Fault::Fails(disk_full()),
                })
            });
            bench.shared.lock().queue.most_rows = 300;
            let mut history = History::new(|bytes| bytes, |_| None);
            let mut before = now.clone();
            history.add_scan(scan(&now)).unwrap();

            for _ in 0..random.below(500) {
                let mut awake = 2_000_000_000 + random.below(1_000_000);
                let mut asleep = 0;
                match random.below(20) {
                    0 => {
                        history.add_failed(None);
                        awake *= 2;
                    }
                    1 => awake *= 1 + random.below(4),
                    2 => asleep = 1_000_000_000 * (1 + random.below(500)),
                    _ => {}
                }
                now.awake_ns += awake;
                now.total_ns += awake + asleep;
                now.wall += Duration::from_nanos(awake + asleep);
                let mut result = history.add_scan(scan(&now)).unwrap();
                let interval = result.usage.unwrap().interval;
                let gap = RecordingGap::between_scans(&before, &interval, &now);
                before = now.clone();
                // Enough to fill the queue now and then.
                for summary in [&mut result.summary, &mut result.minute] {
                    let Some(summary) = summary else { continue };
                    for n in 0..random.below(40) {
                        let app = AppId::Bundle(format!("com.example.app{n}").into());
                        let row = Workload::default();
                        summary.workloads.insert(Group::App(app), row);
                    }
                }
                if let Some(window) = &result.summary {
                    added.insert((window.start.total_ns, window.end.total_ns));
                }
                added_minutes += usize::from(result.minute.is_some());
                let finished = Finished {
                    window: result.summary,
                    minute: result.minute,
                };
                bench.add(finished, gap);
                let second = now.awake_ns / 1_000_000_000 - 1_000;
                if random.below(3) > 0 {
                    // Often stops in the middle of a save.
                    let time = bench.start + Duration::from_secs(second);
                    for _ in 0..random.below(4) {
                        bench.worker.turn(time);
                    }
                }
                let state = bench.shared.lock();
                assert!(state.queue.rows() <= 300);
                assert!(state.queue.gaps() <= MOST_GAPS);
            }

            // The last part always ends with a clean stop, and in some runs they all do.
            if part < 2 && run % 4 != 1 && random.below(3) > 0 {
                crashes += 1;
            } else {
                let stop = Stop {
                    time: now.clone(),
                    deadline: Instant::now() + Duration::from_secs(60),
                };
                bench.worker.database.faults = Box::new(|_| None);
                bench.worker.finish(&stop).unwrap();
            }
        }

        let store = place.open();
        assert_eq!(unexplained(&store, &now), [], "run {run}");
        let saved: HashSet<_> = spans(windows(&store)).into_iter().collect();
        let gaps = store.gaps().unwrap();
        let gap_spans = gap_spans(&store);
        for window in &added {
            let known = saved.contains(window) || uncovered(*window, gap_spans.clone()).is_empty();
            assert!(known, "run {run}: {window:?} disappeared");
        }
        let lost: u32 = gaps.iter().map(|gap| gap.windows).sum();
        if run % 4 == 1 {
            // Every single one is counted, not only covered.
            assert_eq!(saved.len() - 1 + lost as usize, added.len());
            let everything = SystemTime::UNIX_EPOCH..at(1_000_000_000).wall;
            let saved = store.minutes(everything).unwrap().len();
            let lost: u32 = gaps.iter().map(|gap| gap.minutes).sum();
            assert_eq!(saved + lost as usize, added_minutes);
        }
        (crashes, lost)
    }
}
