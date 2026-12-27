use crate::child_cpu::ChildCpu;
use crate::clock::{Gap, Timestamp, gap};
use crate::contention::Contention;
use crate::groups::ProcessGroups;
use crate::heap_size::HeapSize;
use crate::process::{LedgerState, ProcessId, Scan};
use crate::records::{IdentityTable, Record};
use crate::replay::Replay;
use crate::system::{CoreTicks, SystemSample};
use std::collections::VecDeque;
use std::num::NonZeroU32;
use std::time::{Duration, SystemTime};

pub use crate::records::RecordError;

/// The most memory the ring keeps, in bytes.
const RETAINED_LIMIT: usize = 16_000_000;

/// How far back it goes, not counting sleep.
const HISTORY_NS: u64 = 10 * 60 * 1_000_000_000;

/// Records are kept in pieces of at most 32 KB, so a big scan doesn't need one big stretch of
/// memory.
const PIECE: usize = 1024;

/// The last 10 minutes of scans and system samples, or less if they don't fit in 16 MB.
///
/// The limit covers everything the ring still holds once a call returns: records, names and
/// paths, gap markers, system samples, what replay starts from, and the unused room in its
/// lists. It doesn't cover
/// - the extra memory needed for a moment while a scan is added, when the old data and the new
///   scan exist together, or
/// - anything else in the program, so the whole daemon uses more than this.
///
/// Records never leave the ring, so they can't be read with another ring's names.
#[derive(Debug)]
pub struct Ring {
    retained_limit: usize,
    heap_size: HeapSize,
    table: IdentityTable,
    /// Oldest first, like `system_samples`.
    blocks: VecDeque<Block>,
    system_samples: VecDeque<SystemSample>,
    /// Memory used by what the blocks and system samples point to.
    contents_bytes: usize,
    /// Scans missed before the oldest one in the ring.
    missed_before: Missed,
    /// When the newest scan or system sample was taken.
    newest_awake_ns: u64,
    /// The child CPU accounting as it was right after the oldest scan, for replay to start
    /// from. With no scans left, it's as it was after the last one, so the next one carries on
    /// from there. `None` if a scan couldn't be rebuilt, because then we don't know it.
    opening: Option<ChildCpu>,
}

/// One stored scan.
#[derive(Debug)]
struct Block {
    /// The scan's number in the identity table.
    number: u64,
    time: Timestamp,
    took: Duration,
    core_count: NonZeroU32,
    exited_during: Box<[ProcessId]>,
    pieces: Box<[Box<[Record]>]>,
    /// Memory used by the parts above that aren't stored in the block itself.
    contents_bytes: usize,
    contention: Option<Contention>,
    ledger: LedgerState,
    missed_after: Missed,
}

/// A scan as the ring gives it back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredScan {
    pub scan: Scan,
    /// As they were worked out when the scan was stored, never again from the scan itself.
    pub groups: ProcessGroups,
    /// Since the scan before it, also as it was worked out then.
    pub contention: Option<Contention>,
    pub missed_after: Missed,
}

/// The scans missing between two that are next to each other in the ring.
///
/// It's always the same size, so noting a missed scan never pushes out older ones.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Missed {
    /// macOS gave an error, or the scan's time or data made no sense.
    pub failed: u32,
    /// Its scheduled time passed.
    pub skipped: u32,
    /// It wouldn't fit even with the ring to itself.
    pub too_big: u32,
    /// The first and last miss that we know the time of. `None` if we couldn't read the clocks
    /// for any of them.
    pub times: Option<MissedTimes>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MissedTimes {
    pub first: MissedTime,
    pub last: MissedTime,
}

/// The same clocks as `Timestamp`. There's no boot ID because a ring never outlives a restart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MissedTime {
    pub awake_ns: u64,
    pub total_ns: u64,
    pub wall: SystemTime,
}

impl Missed {
    pub fn is_none(&self) -> bool {
        self.failed == 0 && self.skipped == 0 && self.too_big == 0
    }

    /// Adds what was missed after this.
    pub(crate) fn add_later(&mut self, later: Self) {
        self.failed += later.failed;
        self.skipped += later.skipped;
        self.too_big += later.too_big;
        self.times = match (self.times, later.times) {
            (Some(earlier), Some(later)) => Some(MissedTimes {
                first: earlier.first,
                last: later.last,
            }),
            (earlier, later) => earlier.or(later),
        };
    }

    fn note_time(&mut self, time: &Timestamp) {
        let last = MissedTime {
            awake_ns: time.awake_ns,
            total_ns: time.total_ns,
            wall: time.wall,
        };
        let first = self.times.map_or(last, |times| times.first);
        self.times = Some(MissedTimes { first, last });
    }
}

/// Why the ring turned something away. Everything it already held is still there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RingError {
    /// It isn't later than the one before it, or it's from another boot.
    WrongTime,
    TooBig,
    Record(RecordError),
}

impl Ring {
    /// `allocated_size` says how much memory the system really sets aside when asked for a
    /// number of bytes.
    pub fn new(allocated_size: fn(usize) -> usize) -> Self {
        Self::with_limit(RETAINED_LIMIT, allocated_size)
    }

    /// Like `new`, with a different limit on the memory it keeps, in bytes.
    pub fn with_limit(retained_limit: usize, allocated_size: fn(usize) -> usize) -> Self {
        let heap_size = HeapSize::new(allocated_size);
        Self {
            retained_limit,
            heap_size,
            table: IdentityTable::new(heap_size),
            blocks: VecDeque::new(),
            system_samples: VecDeque::new(),
            contents_bytes: 0,
            missed_before: Missed::default(),
            newest_awake_ns: 0,
            opening: Some(ChildCpu::new()),
        }
    }

    /// Stores a scan with its groups and the contention before it, dropping the oldest ones if there's no room.
    ///
    /// A scan that's turned away is counted as missed, and doesn't push anything out.
    pub fn add_scan(
        &mut self,
        scan: &Scan,
        groups: &ProcessGroups,
        contention: Option<Contention>,
    ) -> Result<(), RingError> {
        // Everything that can go wrong is checked before anything is dropped.
        if self
            .last_scan()
            .is_some_and(|last| !comes_after(last, &scan.time))
        {
            // Its time can't be trusted, so it isn't noted.
            self.newest_gap().failed += 1;
            return Err(RingError::WrongTime);
        }
        let contents_bytes = self.contents_of(scan);
        if self.bytes_alone(scan, groups, contents_bytes) > self.retained_limit {
            let missed = self.newest_gap();
            missed.too_big += 1;
            missed.note_time(&scan.time);
            return Err(RingError::TooBig);
        }
        let records = match self.table.pack(&scan.processes, groups) {
            Ok(records) => records,
            Err(error) => {
                self.add_failed(Some(&scan.time));
                return Err(RingError::Record(error));
            }
        };

        if self.blocks.is_empty()
            && let Some(opening) = &mut self.opening
        {
            opening.update(scan);
        }
        make_room_for_one(&mut self.blocks);
        self.blocks.push_back(Block {
            number: self.table.newest_scan(),
            time: scan.time.clone(),
            took: scan.took,
            core_count: scan.core_count,
            exited_during: scan.exited_during.as_slice().into(),
            pieces: records.chunks(PIECE).map(Box::from).collect(),
            contents_bytes,
            contention,
            ledger: scan.ledger,
            missed_after: Missed::default(),
        });
        self.contents_bytes += contents_bytes;
        self.newest_awake_ns = self.newest_awake_ns.max(scan.time.awake_ns);
        self.drop_oldest();
        Ok(())
    }

    /// Notes a scan that gave an error. `time` is `None` if the clocks couldn't be read.
    pub fn add_failed(&mut self, time: Option<&Timestamp>) {
        let missed = self.newest_gap();
        missed.failed += 1;
        if let Some(time) = time {
            missed.note_time(time);
        }
    }

    /// Notes a scan that wasn't taken because its time had passed.
    pub fn add_skipped(&mut self, time: &Timestamp) {
        let missed = self.newest_gap();
        missed.skipped += 1;
        missed.note_time(time);
    }

    pub fn add_system_sample(&mut self, sample: SystemSample) -> Result<(), RingError> {
        let last = self.system_samples.back().map(|last| &last.time);
        if last.is_some_and(|last| !comes_after(last, &sample.time)) {
            return Err(RingError::WrongTime);
        }
        self.contents_bytes += self.contents_of_sample(&sample);
        self.newest_awake_ns = self.newest_awake_ns.max(sample.time.awake_ns);
        make_room_for_one(&mut self.system_samples);
        self.system_samples.push_back(sample);
        self.drop_oldest();
        Ok(())
    }

    /// Every scan, oldest first. They're rebuilt one at a time, because all of them together
    /// would take far more memory than the ring.
    pub fn scans(&self) -> impl Iterator<Item = Result<StoredScan, RecordError>> {
        self.blocks.iter().map(|block| {
            Ok(StoredScan {
                scan: rebuild(block, &self.table)?,
                groups: self.table.groups(block.pieces.iter().flatten())?,
                contention: block.contention,
                missed_after: block.missed_after,
            })
        })
    }

    /// Works out CPU use again from the scans in the ring. It's exact, unless the ring lost
    /// track of what to start from.
    pub fn replay(&self) -> Replay<impl Iterator<Item = Result<StoredScan, RecordError>>> {
        match &self.opening {
            Some(opening) => Replay::exact(opening.clone(), self.scans()),
            None => Replay::cold(self.scans()),
        }
    }

    /// Scans missed before the oldest one in the ring.
    pub fn missed_before(&self) -> Missed {
        self.missed_before
    }

    pub fn system_samples(&self) -> impl Iterator<Item = &SystemSample> {
        self.system_samples.iter()
    }

    /// Awake time from the oldest scan to the newest.
    pub fn covers(&self) -> Duration {
        let ends = self.blocks.front().zip(self.blocks.back());
        let ns = ends.map_or(0, |(old, new)| new.time.awake_ns - old.time.awake_ns);
        Duration::from_nanos(ns)
    }

    /// The memory the ring is holding on to, which is what the 16 MB limit is about.
    pub fn retained_bytes(&self) -> usize {
        size_of::<Self>()
            + self.heap_size.list::<Block>(self.blocks.capacity())
            + self
                .heap_size
                .list::<SystemSample>(self.system_samples.capacity())
            + self.contents_bytes
            + self.table.retained_bytes()
            + self.opening_bytes()
    }

    /// Scans missed since the newest one.
    pub fn missed_since(&self) -> Missed {
        let newest = self.blocks.back();
        newest.map_or(self.missed_before, |block| block.missed_after)
    }

    /// When the last scan was accepted, even if it has left the ring since.
    fn last_scan(&self) -> Option<&Timestamp> {
        let opening = self.opening.as_ref();
        match self.blocks.back() {
            Some(block) => Some(&block.time),
            None => opening.and_then(ChildCpu::last_scan),
        }
    }

    /// The marker after the newest scan, where the next miss belongs.
    fn newest_gap(&mut self) -> &mut Missed {
        match self.blocks.back_mut() {
            Some(block) => &mut block.missed_after,
            None => &mut self.missed_before,
        }
    }

    /// Drops whatever is too old, then the oldest of what's left until the rest fits.
    fn drop_oldest(&mut self) {
        let too_old =
            |time: &Timestamp, newest: u64| newest.saturating_sub(time.awake_ns) > HISTORY_NS;
        while let Some(block) = self.blocks.front()
            && too_old(&block.time, self.newest_awake_ns)
        {
            self.drop_oldest_scan();
        }
        while let Some(sample) = self.system_samples.front()
            && too_old(&sample.time, self.newest_awake_ns)
        {
            self.drop_oldest_sample();
        }

        while self.retained_bytes() > self.retained_limit && self.blocks.len() > 1 {
            self.drop_oldest_scan();
        }
        if self.retained_bytes() > self.retained_limit {
            // Only the newest scan is left, and we know it fits by itself.
            self.blocks.shrink_to_fit();
            self.table.shrink_to_fit();
            self.system_samples.shrink_to_fit();
            while self.retained_bytes() > self.retained_limit && !self.system_samples.is_empty() {
                self.drop_oldest_sample();
                self.system_samples.shrink_to_fit();
            }
        }
    }

    /// Drops one whole scan, with everything only it was using.
    fn drop_oldest_scan(&mut self) {
        let Some(block) = self.blocks.pop_front() else {
            return;
        };
        // Move the opening state on first, while everything it needs is still there.
        if let Some(next) = self.blocks.front()
            && let Some(opening) = &mut self.opening
        {
            match rebuild(next, &self.table) {
                Ok(scan) => {
                    opening.update(&scan);
                }
                Err(_) => self.opening = None,
            }
        }
        self.contents_bytes -= block.contents_bytes;
        self.table.forget_scan(block.number);

        let Some(oldest) = self.blocks.front().map(|block| block.time.awake_ns) else {
            // The gap after it hasn't ended, so keep what we know about it.
            self.missed_before = block.missed_after;
            return;
        };
        self.missed_before = Missed::default();
        while let Some(sample) = self.system_samples.front()
            && sample.time.awake_ns < oldest
        {
            self.drop_oldest_sample();
        }
    }

    fn drop_oldest_sample(&mut self) {
        if let Some(sample) = self.system_samples.pop_front() {
            self.contents_bytes -= self.contents_of_sample(&sample);
        }
    }

    /// Memory a scan's block will use outside the block itself.
    fn contents_of(&self, scan: &Scan) -> usize {
        let count = scan.processes.len();
        count / PIECE * self.heap_size.list::<Record>(PIECE)
            + self.heap_size.list::<Record>(count % PIECE)
            + self.heap_size.list::<Box<[Record]>>(count.div_ceil(PIECE))
            + self.heap_size.list::<ProcessId>(scan.exited_during.len())
            + self
                .heap_size
                .text(scan.time.boot_id.as_deref().unwrap_or(""))
    }

    fn contents_of_sample(&self, sample: &SystemSample) -> usize {
        let cores = sample.cores.as_ref().map_or(0, Vec::capacity);
        let boot_id = sample.time.boot_id.as_ref().map_or(0, String::capacity);
        self.heap_size.list::<CoreTicks>(cores) + self.heap_size.list::<u8>(boot_id)
    }

    /// How much the ring would keep if this scan was all it held.
    fn bytes_alone(&self, scan: &Scan, groups: &ProcessGroups, contents_bytes: usize) -> usize {
        size_of::<Self>()
            + self.heap_size.list::<Block>(1)
            + contents_bytes
            + IdentityTable::bytes_for(self.heap_size, &scan.processes, groups)
            + ChildCpu::bytes_for(self.heap_size, scan)
    }

    /// Makes the next scan with a new process fail.
    #[cfg(test)]
    pub(crate) fn use_up_numbers(&mut self) {
        self.table.use_up_numbers();
    }

    fn opening_bytes(&self) -> usize {
        let opening = self.opening.as_ref();
        opening.map_or(0, |opening| opening.retained_bytes(self.heap_size))
    }
}

fn rebuild(block: &Block, table: &IdentityTable) -> Result<Scan, RecordError> {
    Ok(Scan {
        time: block.time.clone(),
        took: block.took,
        core_count: block.core_count,
        processes: table.unpack(block.pieces.iter().flatten())?,
        exited_during: block.exited_during.to_vec(),
        ledger: block.ledger,
    })
}

/// Grows a full list by an eighth. Left alone, it would double.
fn make_room_for_one<T>(list: &mut VecDeque<T>) {
    if list.len() == list.capacity() {
        list.reserve_exact(list.len() / 8 + 1);
    }
}

/// Whether a sample can go after another one in the same ring.
fn comes_after(last: &Timestamp, next: &Timestamp) -> bool {
    match gap(last, next) {
        Gap::Awake { .. } | Gap::Slept { .. } => true,
        Gap::Restarted | Gap::Invalid => false,
        // We're still running, so it's the same boot. macOS just didn't tell us its ID.
        Gap::UnknownBoot => next.awake_ns > last.awake_ns && next.total_ns >= last.total_ns,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::agent_of;
    use crate::groups::{AppId, Group};
    use crate::process::{ProcessSample, Reading, Source};
    use crate::replay::ReplayKind;
    use crate::sessions::Session;
    use std::sync::Arc;

    const SECOND: u64 = 1_000_000_000;
    const MS: u64 = 1_000_000;

    fn round_up(bytes: usize) -> usize {
        bytes.next_multiple_of(16)
    }

    fn time(seconds: u64) -> Timestamp {
        Timestamp {
            awake_ns: seconds * SECOND,
            total_ns: seconds * SECOND,
            wall: SystemTime::UNIX_EPOCH + Duration::from_secs(seconds),
            boot_id: Some("this boot".to_string()),
        }
    }

    fn reading(value: u64) -> Option<Reading> {
        Some(Reading {
            value,
            source: Source::PidRusage,
        })
    }

    /// `number` is never repeated, so it works as a start time too.
    fn process(number: u64) -> ProcessSample {
        let reading = reading(number);
        ProcessSample {
            id: ProcessId {
                pid: (number % 99_999) as i32,
                started_at_us: number,
            },
            started_awake_ns: Some(number),
            parent_pid: 1,
            user_id: 501,
            name: format!("process {number}"),
            path: Some(format!("/usr/local/bin/{number}")),
            zombie: false,
            footprint: reading,
            cpu_ns: reading,
            children_cpu_ns: None,
            scheduling: None,
        }
    }

    fn scan(seconds: u64, processes: impl IntoIterator<Item = u64>) -> Scan {
        Scan {
            time: time(seconds),
            took: Duration::from_millis(5),
            core_count: NonZeroU32::new(8).unwrap(),
            processes: processes.into_iter().map(process).collect(),
            exited_during: Vec::new(),
            ledger: LedgerState::default(),
        }
    }

    fn session_of(root: ProcessId) -> Group {
        let agent = ProcessSample {
            path: Some("/usr/local/bin/codex".to_string()),
            ..process(1)
        };
        let agent = agent_of(&agent).unwrap();
        Group::Session(Session { root, agent })
    }

    /// Every kind of group, including a session whose root isn't running anymore.
    fn groups_in(scan: &Scan) -> ProcessGroups {
        let group = |id: ProcessId| match id.pid % 5 {
            0 => session_of(process(77_777).id),
            1 => Group::App(AppId::Bundle(format!("com.example.{}", id.pid).into())),
            2 => Group::App(AppId::Folder(format!("/Users/me/{}.app", id.pid).into())),
            3 => Group::System,
            _ => Group::Single(id),
        };
        let ids = scan.processes.iter().map(|process| process.id);
        ids.map(|id| (id, group(id))).collect()
    }

    fn add(ring: &mut Ring, scan: &Scan) -> Result<(), RingError> {
        ring.add_scan(scan, &groups_in(scan), None)
    }

    fn system_sample(seconds: u64) -> SystemSample {
        let core = CoreTicks {
            user: 1,
            system: 2,
            idle: 3,
            nice: 4,
        };
        SystemSample {
            time: time(seconds),
            cores: Some(vec![core; 8]),
            memory: None,
            swap_used: None,
            pressure: None,
            load_average: None,
        }
    }

    fn stored(ring: &Ring) -> Vec<Scan> {
        ring.scans().map(|scan| scan.unwrap().scan).collect()
    }

    /// When each scan in the ring was taken, in seconds.
    fn seconds(ring: &Ring) -> Vec<u64> {
        let blocks = ring.blocks.iter();
        blocks.map(|b| b.time.awake_ns / SECOND).collect()
    }

    fn missed_times(first: u64, last: u64) -> Option<MissedTimes> {
        let at = |seconds| MissedTime {
            awake_ns: seconds * SECOND,
            total_ns: seconds * SECOND,
            wall: SystemTime::UNIX_EPOCH + Duration::from_secs(seconds),
        };
        Some(MissedTimes {
            first: at(first),
            last: at(last),
        })
    }

    /// Within the limit, with every entry in use and the running totals right.
    fn check(ring: &Ring) {
        assert!(ring.retained_bytes() <= ring.retained_limit);
        let records = ring.blocks.iter().flat_map(|b| b.pieces.iter().flatten());
        assert!(ring.table.is_tidy(records));
        let blocks: usize = ring.blocks.iter().map(|b| b.contents_bytes).sum();
        let samples = ring.system_samples.iter();
        let samples: usize = samples.map(|s| ring.contents_of_sample(s)).sum();
        assert_eq!(ring.contents_bytes, blocks + samples);
    }

    /// Fake processes with children that come and go, and counters that keep rising.
    fn family(turn: u64) -> Scan {
        let mut scan = scan(100 + turn * 2, [1, 2]);
        for child in 0..6 {
            // Each one lives for a few scans.
            let born = (turn + child) / 4 * 10 + child + 10;
            let mut process = process(born);
            process.parent_pid = 1 + (child % 2) as i32;
            process.cpu_ns = reading(turn * 7 * MS);
            process.children_cpu_ns = (turn % 5 != 3).then(|| reading(0)).flatten();
            scan.processes.push(process);
        }
        for parent in &mut scan.processes[..2] {
            parent.children_cpu_ns = reading(turn * 40 * MS);
        }
        if turn % 6 == 5 {
            scan.exited_during.push(scan.processes.pop().unwrap().id);
        }
        scan
    }

    #[test]
    fn scans_come_back_the_same() {
        let mut ring = Ring::new(round_up);
        // Enough to need three pieces.
        let mut first = scan(100, 0..2_500);
        first.exited_during = vec![process(9_000).id, process(9_001).id];
        let mut second = scan(102, 1..2_400);
        second.core_count = NonZeroU32::new(6).unwrap();
        second.took = Duration::from_millis(250);
        for scan in [&first, &second] {
            add(&mut ring, scan).unwrap();
        }
        check(&ring);
        let groups: Vec<_> = ring.scans().map(|s| s.unwrap().groups).collect();
        assert_eq!(groups, [&first, &second].map(groups_in));
        assert_eq!(stored(&ring), [first, second]);
        assert_eq!(ring.covers(), Duration::from_secs(2));
    }

    #[test]
    fn unavailable_stays_different_from_zero() {
        let mut ring = Ring::new(round_up);
        let mut unavailable = process(1);
        unavailable.started_awake_ns = None;
        (unavailable.footprint, unavailable.cpu_ns) = (None, None);
        let mut zero = process(2);
        (zero.footprint, zero.cpu_ns) = (reading(0), reading(0));
        zero.children_cpu_ns = reading(0);

        let mut scan = scan(100, []);
        scan.processes = vec![unavailable, zero];
        add(&mut ring, &scan).unwrap();
        assert_eq!(stored(&ring), [scan]);
    }

    #[test]
    fn scans_leave_after_ten_awake_minutes() {
        let mut ring = Ring::new(round_up);
        for seconds in [100, 102] {
            add(&mut ring, &scan(seconds, [1, seconds])).unwrap();
        }
        // An hour asleep doesn't count.
        let mut slept = scan(700, [1]);
        slept.time.total_ns += 3_600 * SECOND;
        add(&mut ring, &slept).unwrap();
        assert_eq!(seconds(&ring), [100, 102, 700]);

        let mut next = scan(701, [1]);
        next.time.total_ns += 3_600 * SECOND;
        add(&mut ring, &next).unwrap();
        assert_eq!(seconds(&ring), [102, 700, 701]);
        assert_eq!(stored(&ring)[0], scan(102, [1, 102]));

        // Scans from after the sleep get old at the same speed.
        next.time.awake_ns += 600 * SECOND;
        next.time.total_ns += 600 * SECOND;
        add(&mut ring, &next).unwrap();
        assert_eq!(seconds(&ring), [701, 1_301]);
        check(&ring);
    }

    #[test]
    fn heavy_turnover_stays_tidy_and_within_the_limit() {
        let mut ring = Ring::with_limit(300_000, round_up);
        let mut added = VecDeque::new();
        for turn in 0..400 {
            // Half of them are replaced every time, and the number running goes up and down.
            let count = [100, 300, 700, 50][(turn / 25 % 4) as usize];
            let scan = scan(100 + turn * 2, turn * 400..turn * 400 + count);
            for seconds in [99 + turn * 2, 100 + turn * 2] {
                ring.add_system_sample(system_sample(seconds)).unwrap();
            }
            add(&mut ring, &scan).unwrap();
            added.push_back(scan);
            check(&ring);

            // What's left is always the newest scans, in full.
            let stored = stored(&ring);
            assert!(!stored.is_empty());
            added.drain(..added.len() - stored.len());
            assert_eq!(added, stored);
        }
    }

    #[test]
    fn an_entry_stays_while_a_newer_scan_uses_it() {
        let mut ring = Ring::new(round_up);
        add(&mut ring, &scan(100, [1, 2])).unwrap();
        add(&mut ring, &scan(102, [1, 3])).unwrap();
        // This one pushes out the first scan, and uses an entry from it.
        add(&mut ring, &scan(701, [1])).unwrap();
        assert_eq!(stored(&ring), [scan(102, [1, 3]), scan(701, [1])]);
        check(&ring);
    }

    #[test]
    fn missed_scans_are_counted_in_their_own_gap() {
        let mut ring = Ring::new(round_up);
        ring.add_failed(None);
        add(&mut ring, &scan(100, [1])).unwrap();
        ring.add_skipped(&time(102));
        ring.add_failed(None);
        ring.add_failed(Some(&time(106)));
        add(&mut ring, &scan(110, [1])).unwrap();
        add(&mut ring, &scan(112, [1])).unwrap();
        ring.add_skipped(&time(114));

        let before = Missed {
            failed: 1,
            ..Missed::default()
        };
        let during = Missed {
            failed: 2,
            skipped: 1,
            too_big: 0,
            times: missed_times(102, 106),
        };
        let after = Missed {
            skipped: 1,
            times: missed_times(114, 114),
            ..Missed::default()
        };
        let gaps =
            |ring: &Ring| -> Vec<_> { ring.scans().map(|s| s.unwrap().missed_after).collect() };
        assert_eq!(ring.missed_before(), before);
        assert_eq!(gaps(&ring), [during, Missed::default(), after]);

        // The gaps on both sides of a scan leave with it.
        add(&mut ring, &scan(701, [1])).unwrap();
        assert_eq!(ring.missed_before(), Missed::default());
        assert_eq!(gaps(&ring), [Missed::default(), after, Missed::default()]);
    }

    #[test]
    fn a_gap_that_outlasts_every_scan_is_kept() {
        let mut ring = Ring::new(round_up);
        add(&mut ring, &scan(100, [1])).unwrap();
        for seconds in (102..=900).step_by(2) {
            ring.add_failed(Some(&time(seconds)));
            ring.add_system_sample(system_sample(seconds)).unwrap();
        }
        let expected = Missed {
            failed: 400,
            times: missed_times(102, 900),
            ..Missed::default()
        };
        assert_eq!(seconds(&ring), []);
        assert_eq!(ring.missed_before(), expected);
        check(&ring);
    }

    #[test]
    fn a_rejected_scan_pushes_nothing_out() {
        // Filled until the next normal scan would push one out.
        let mut ring = Ring::with_limit(200_000, round_up);
        let mut now = 100;
        while ring.blocks.len() as u64 == (now - 100) / 2 {
            add(&mut ring, &scan(now, now * 1_000..now * 1_000 + 100)).unwrap();
            now += 2;
        }
        let before = stored(&ring);
        let bytes = ring.retained_bytes();

        let too_big = scan(now, 0..5_000);
        assert_eq!(add(&mut ring, &too_big), Err(RingError::TooBig));

        let mut another_boot = scan(now + 2, [1]);
        another_boot.time.boot_id = Some("another boot".to_string());
        let mut total_went_back = scan(now + 2, [1]);
        total_went_back.time.total_ns = 0;
        let mut no_boot_id = scan(now - 4, [1]);
        no_boot_id.time.boot_id = None;
        for bad in [
            scan(now - 2, [1]),
            another_boot,
            total_went_back,
            no_boot_id,
        ] {
            assert_eq!(add(&mut ring, &bad), Err(RingError::WrongTime));
        }

        ring.use_up_numbers();
        let out_of_numbers = Err(RingError::Record(RecordError::OutOfEntryNumbers));
        assert_eq!(add(&mut ring, &scan(now + 4, [1])), out_of_numbers);

        assert_eq!(stored(&ring), before);
        assert_eq!(ring.retained_bytes(), bytes);
        let expected = Missed {
            failed: 5,
            skipped: 0,
            too_big: 1,
            times: missed_times(now, now + 4),
        };
        assert_eq!(ring.blocks.back().unwrap().missed_after, expected);
        check(&ring);
    }

    #[test]
    fn a_scan_that_only_just_fits_pushes_out_the_rest() {
        let mut ring = Ring::new(round_up);
        let big = scan(200, 1_000..2_000);
        let needed = ring.bytes_alone(&big, &groups_in(&big), ring.contents_of(&big));

        for (limit, fits) in [(needed, true), (needed - 1, false)] {
            ring = Ring::with_limit(limit, round_up);
            for seconds in 100..110 {
                let first = seconds * 1_000;
                add(&mut ring, &scan(seconds, first..first + 900)).unwrap();
                ring.add_system_sample(system_sample(seconds)).unwrap();
            }
            let before = stored(&ring);
            assert_eq!(add(&mut ring, &big).is_ok(), fits);
            assert_eq!(stored(&ring), if fits { vec![big.clone()] } else { before });
            check(&ring);
        }
    }

    #[test]
    fn a_missing_boot_id_is_not_a_reason_to_reject() {
        let mut ring = Ring::new(round_up);
        add(&mut ring, &scan(100, [1])).unwrap();
        let mut unknown = scan(102, [1]);
        unknown.time.boot_id = None;
        add(&mut ring, &unknown).unwrap();
        assert_eq!(stored(&ring)[1], unknown);
    }

    #[test]
    fn system_samples_are_limited_with_or_without_scans() {
        let count = |ring: &Ring| ring.system_samples().count();

        // Every scan fails, so only their age can remove them.
        let mut ring = Ring::new(round_up);
        for seconds in 100..2_000 {
            ring.add_system_sample(system_sample(seconds)).unwrap();
            ring.add_failed(Some(&time(seconds)));
        }
        assert_eq!(count(&ring), 601);
        check(&ring);

        // They leave with their scan, even if they aren't too old themselves yet.
        let mut ring = Ring::new(round_up);
        for seconds in [100, 101, 102] {
            ring.add_system_sample(system_sample(seconds)).unwrap();
        }
        for seconds in [100, 102, 701] {
            add(&mut ring, &scan(seconds, [1])).unwrap();
        }
        assert_eq!(seconds(&ring), [102, 701]);
        assert!(ring.system_samples().eq([&system_sample(102)]));

        // They count toward the limit, and never push out the only scan.
        let mut ring = Ring::with_limit(40_000, round_up);
        add(&mut ring, &scan(100, 0..100)).unwrap();
        for seconds in 100..400 {
            ring.add_system_sample(system_sample(seconds)).unwrap();
            check(&ring);
        }
        assert_eq!(stored(&ring), [scan(100, 0..100)]);
        assert!((1..300).contains(&count(&ring)));
        assert_eq!(
            ring.add_system_sample(system_sample(399)),
            Err(RingError::WrongTime)
        );
    }

    #[test]
    fn opening_state_matches_every_scan_up_to_the_oldest() {
        let mut ring = Ring::with_limit(20_000, round_up);
        let mut accepted = Vec::new();
        for turn in 0..300 {
            let scan = family(turn);
            add(&mut ring, &scan).unwrap();
            accepted.push(scan);
            check(&ring);

            let mut fed = ChildCpu::new();
            for scan in &accepted[..=accepted.len() - ring.blocks.len()] {
                fed.update(scan);
            }
            assert_eq!(ring.opening.as_ref(), Some(&fed));
        }
        assert!((5..100).contains(&ring.blocks.len()));
    }

    #[test]
    fn an_empty_ring_keeps_its_opening_state() {
        let mut ring = Ring::with_limit(40_000, round_up);
        add(&mut ring, &scan(100, 0..100)).unwrap();
        for seconds in (102..1_000).step_by(2) {
            ring.add_system_sample(system_sample(seconds)).unwrap();
            check(&ring);
        }
        assert!(ring.blocks.is_empty());
        let mut fed = ChildCpu::new();
        fed.update(&scan(100, 0..100));
        assert_eq!(ring.opening.as_ref(), Some(&fed));
        assert!(ring.opening_bytes() > 100 * size_of::<ProcessId>());

        // It still knows when the last scan was, and that it's from this boot.
        let mut restarted = scan(1_002, [1]);
        restarted.time.boot_id = Some("another boot".to_string());
        for wrong in [scan(99, [1]), scan(100, [1]), restarted] {
            assert_eq!(add(&mut ring, &wrong), Err(RingError::WrongTime));
        }
        assert_eq!(ring.opening.as_ref(), Some(&fed));

        let next = scan(1_002, 50..150);
        add(&mut ring, &next).unwrap();
        fed.update(&next);
        assert_eq!(ring.opening, Some(fed));
        check(&ring);
    }

    #[test]
    fn without_its_opening_state_a_replay_is_cold() {
        let mut ring = Ring::new(round_up);
        add(&mut ring, &scan(100, [1])).unwrap();
        assert_eq!(ring.replay().kind(), ReplayKind::Exact);
        ring.opening = None;
        assert_eq!(ring.replay().kind(), ReplayKind::Cold);
    }

    #[test]
    fn a_new_group_does_not_change_older_scans() {
        let mut ring = Ring::new(round_up);
        let [root, other_root] = [77_777, 88_888].map(|number| process(number).id);
        let app = |id: &str| Group::App(AppId::Bundle(id.into()));
        let groups = [
            ProcessGroups::new(),
            [(process(1).id, session_of(root))].into(),
            [
                (process(1).id, session_of(other_root)),
                (process(2).id, app("com.example.first")),
            ]
            .into(),
            [
                (process(1).id, Group::System),
                (process(2).id, app("com.example.second")),
            ]
            .into(),
        ];
        for (seconds, groups) in (100..).zip(&groups) {
            ring.add_scan(&scan(seconds, [1, 2]), groups, None).unwrap();
        }
        let stored = |ring: &Ring| -> Vec<_> { ring.scans().map(|s| s.unwrap().groups).collect() };
        assert_eq!(stored(&ring), groups);
        check(&ring);

        // The first two leave, along with what only they said about the processes.
        ring.add_scan(&scan(702, [1, 2]), &groups[1], None).unwrap();
        let expected = [&groups[2], &groups[3], &groups[1]].map(Clone::clone);
        assert_eq!(stored(&ring), expected);
        check(&ring);
    }

    #[test]
    fn a_replay_never_works_out_groups_again() {
        // The paths and parents say something else about every one of these.
        let mut scans = [100, 102, 104].map(|seconds| scan(seconds, [1, 2, 3, 4]));
        for scan in &mut scans {
            scan.processes[0].path = Some("/usr/local/bin/claude".to_string());
            scan.processes[1].parent_pid = 1;
            scan.processes[2].path = Some("/usr/libexec/logd".to_string());
            scan.processes[3].path = Some("/Applications/Slack.app/Contents/MacOS/Slack".into());
        }
        let stored: ProcessGroups = [
            (process(1).id, Group::System),
            (process(2).id, Group::App(AppId::Bundle("com.gone".into()))),
            (process(3).id, session_of(process(77_777).id)),
            (process(4).id, Group::Single(process(4).id)),
        ]
        .into();
        let mut ring = Ring::new(round_up);
        for scan in &scans {
            ring.add_scan(scan, &stored, None).unwrap();
        }
        let exact: Vec<_> = ring.replay().map(|r| r.unwrap().groups).collect();
        let cold: Vec<_> = Replay::cold(ring.scans())
            .map(|r| r.unwrap().groups)
            .collect();
        assert_eq!(exact, [stored.clone(), stored]);
        assert_eq!(cold, exact);
    }

    #[test]
    fn the_ring_does_not_share_text_with_anyone() {
        let id: Arc<str> = "com.example.app".into();
        let groups = [(process(1).id, Group::App(AppId::Bundle(id.clone())))].into();
        let mut ring = Ring::new(round_up);
        ring.add_scan(&scan(100, [1]), &groups, None).unwrap();
        // Ours, and the one in `groups`.
        assert_eq!(Arc::strong_count(&id), 2);
    }

    #[test]
    fn missed_scans_add_up_in_order() {
        let time = |seconds| MissedTime {
            awake_ns: seconds,
            total_ns: seconds,
            wall: SystemTime::UNIX_EPOCH,
        };
        let missed = |failed, skipped, too_big, times: Option<(u64, u64)>| Missed {
            failed,
            skipped,
            too_big,
            times: times.map(|(first, last)| MissedTimes {
                first: time(first),
                last: time(last),
            }),
        };
        let mut total = Missed::default();
        total.add_later(missed(1, 0, 2, None));
        assert_eq!(total, missed(1, 0, 2, None));
        total.add_later(missed(0, 3, 0, Some((10, 20))));
        total.add_later(missed(1, 1, 1, Some((30, 40))));
        total.add_later(Missed::default());
        assert_eq!(total, missed(2, 4, 3, Some((10, 40))));
    }
}
