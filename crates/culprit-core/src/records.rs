use crate::groups::{Group, ProcessGroups};
use crate::heap_size::HeapSize;
use crate::process::{ProcessId, ProcessSample, Reading, Source};
use std::collections::HashMap;

/// One process in one scan, packed small enough to keep 10 minutes of them in memory.
///
/// Holds what changes from scan to scan. Everything else is in its `IdentityTable` entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Record {
    entry: u32,
    zombie: bool,
    // One for each reading below. 0 means it was unavailable.
    footprint_source: u8,
    cpu_source: u8,
    children_cpu_source: u8,
    footprint: u64,
    cpu_ns: u64,
    children_cpu_ns: u64,
}

// The 10 minutes only fit in memory at this size, so anything else doesn't compile.
const _: () = assert!(size_of::<Record>() == 32);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordError {
    /// Numbers are never reused, so the table can't take any more entries.
    OutOfEntryNumbers,
    /// The table has no entry with this number.
    UnknownEntry(u32),
    /// No source is stored as this number.
    UnknownSource(u8),
}

/// The parts of a process that rarely change, stored once and shared by its records.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Entry {
    number: u32,
    id: ProcessId,
    started_awake_ns: Option<u64>,
    parent_pid: i32,
    user_id: u32,
    name: Box<str>,
    path: Option<Box<str>>,
    /// `None` if the scan came without one. It names a session by its root's full ID, because
    /// the root may be long gone. The text is never shared with anything outside the table.
    group: Option<Group>,
    /// The newest scan that used it.
    last_scan: u64,
}

impl Entry {
    fn new(number: u32, process: &ProcessSample, group: Option<&Group>, scan: u64) -> Self {
        Self {
            number,
            id: process.id,
            started_awake_ns: process.started_awake_ns,
            parent_pid: process.parent_pid,
            user_id: process.user_id,
            name: process.name.as_str().into(),
            path: process.path.as_deref().map(Into::into),
            group: group.map(Group::unshared),
            last_scan: scan,
        }
    }

    fn still_describes(&self, process: &ProcessSample, group: Option<&Group>) -> bool {
        self.id == process.id
            && self.started_awake_ns == process.started_awake_ns
            && self.parent_pid == process.parent_pid
            && self.user_id == process.user_id
            && *self.name == *process.name
            && self.path.as_deref() == process.path.as_deref()
            && self.group.as_ref() == group
    }

    fn text_bytes(&self, heap_size: HeapSize) -> usize {
        text_bytes(
            heap_size,
            &self.name,
            self.path.as_deref(),
            self.group.as_ref(),
        )
    }
}

/// Everything records need to be turned back into processes.
///
/// What an entry says about a process is never edited, because older records still point to it.
/// When something changes, the process gets a new entry with the same `ProcessId`.
#[derive(Debug, Clone)]
pub struct IdentityTable {
    /// Sorted by number.
    entries: Vec<Entry>,
    /// The highest number given out so far. The first entry is number 1.
    last_number: u32,
    /// The entry of each process in the newest scan.
    current: HashMap<ProcessId, u32>,
    /// How many scans have been packed so far, which is also the newest one's number.
    newest_scan: u64,
    heap_size: HeapSize,
    /// Memory used by the names, paths and app names in the entries.
    text_bytes: usize,
}

impl IdentityTable {
    pub fn new(heap_size: HeapSize) -> Self {
        Self {
            entries: Vec::new(),
            last_number: 0,
            current: HashMap::new(),
            newest_scan: 0,
            heap_size,
            text_bytes: 0,
        }
    }

    /// Packs one scan's processes, in the same order. If it fails, the table hasn't changed.
    pub fn pack(
        &mut self,
        processes: &[ProcessSample],
        groups: &ProcessGroups,
    ) -> Result<Vec<Record>, RecordError> {
        let mut records = Vec::with_capacity(processes.len());
        let mut current = HashMap::with_capacity(processes.len());
        let mut added = Vec::new();
        let mut last_number = self.last_number;
        let scan = self.newest_scan + 1;

        for process in processes {
            let group = groups.get(&process.id);
            let number = match self.current_entry(process.id) {
                Some(entry) if entry.still_describes(process, group) => entry.number,
                _ => {
                    last_number = last_number
                        .checked_add(1)
                        .ok_or(RecordError::OutOfEntryNumbers)?;
                    added.push(Entry::new(last_number, process, group, scan));
                    last_number
                }
            };
            current.insert(process.id, number);
            records.push(record_of(process, number));
        }

        let needed = self.entries.len() + added.len();
        if needed > self.entries.capacity() {
            // Left alone, the list would double, which could take up much of the budget.
            let room = needed + needed / 8;
            self.entries.reserve_exact(room - self.entries.len());
        }
        for entry in added {
            self.text_bytes += entry.text_bytes(self.heap_size);
            self.entries.push(entry);
        }
        for record in &records {
            let index = self.index_of(record.entry).expect("it was just added");
            self.entries[index].last_scan = scan;
        }
        self.last_number = last_number;
        self.current = current;
        self.newest_scan = scan;
        Ok(records)
    }

    /// The number of the last scan that was packed.
    pub fn newest_scan(&self) -> u64 {
        self.newest_scan
    }

    /// Removes the entries that only this scan and older ones used.
    pub fn forget_scan(&mut self, scan: u64) {
        self.entries.retain(|entry| {
            let keep = entry.last_scan > scan;
            if !keep {
                self.text_bytes -= entry.text_bytes(self.heap_size);
            }
            keep
        });
        let used = self.entries.len();
        if self.entries.capacity() > used * 2 + 1_000 {
            self.entries.shrink_to(used + used / 8);
        }
    }

    /// Gives back all the room that isn't being used.
    pub fn shrink_to_fit(&mut self) {
        self.entries.shrink_to_fit();
    }

    pub fn retained_bytes(&self) -> usize {
        self.heap_size.list::<Entry>(self.entries.capacity())
            + self
                .heap_size
                .map::<ProcessId, u32>(self.current.capacity())
            + self.text_bytes
    }

    /// How much the table would keep if these processes were all it held.
    pub fn bytes_for(
        heap_size: HeapSize,
        processes: &[ProcessSample],
        groups: &ProcessGroups,
    ) -> usize {
        let text = processes
            .iter()
            .map(|p| text_bytes(heap_size, &p.name, p.path.as_deref(), groups.get(&p.id)));
        heap_size.list::<Entry>(processes.len())
            + heap_size.map::<ProcessId, u32>(processes.len())
            + text.sum::<usize>()
    }

    /// Turns records back into the processes they were made from, in the same order.
    pub fn unpack<'a>(
        &self,
        records: impl IntoIterator<Item = &'a Record>,
    ) -> Result<Vec<ProcessSample>, RecordError> {
        records
            .into_iter()
            .map(|record| self.unpack_one(record))
            .collect()
    }

    /// The group each of these records had when it was packed.
    pub fn groups<'a>(
        &self,
        records: impl IntoIterator<Item = &'a Record>,
    ) -> Result<ProcessGroups, RecordError> {
        let mut groups = ProcessGroups::new();
        for record in records {
            let entry = self.entry_of(record)?;
            if let Some(group) = &entry.group {
                groups.insert(entry.id, group.clone());
            }
        }
        Ok(groups)
    }

    fn unpack_one(&self, record: &Record) -> Result<ProcessSample, RecordError> {
        let entry = self.entry_of(record)?;
        Ok(ProcessSample {
            id: entry.id,
            started_awake_ns: entry.started_awake_ns,
            parent_pid: entry.parent_pid,
            user_id: entry.user_id,
            name: entry.name.to_string(),
            path: entry.path.as_deref().map(str::to_string),
            zombie: record.zombie,
            footprint: unpack_reading(record.footprint, record.footprint_source)?,
            cpu_ns: unpack_reading(record.cpu_ns, record.cpu_source)?,
            children_cpu_ns: unpack_reading(record.children_cpu_ns, record.children_cpu_source)?,
            scheduling: None,
        })
    }

    fn entry_of(&self, record: &Record) -> Result<&Entry, RecordError> {
        let unknown = RecordError::UnknownEntry(record.entry);
        self.entry(record.entry).ok_or(unknown)
    }

    fn current_entry(&self, id: ProcessId) -> Option<&Entry> {
        self.entry(*self.current.get(&id)?)
    }

    fn entry(&self, number: u32) -> Option<&Entry> {
        Some(&self.entries[self.index_of(number)?])
    }

    fn index_of(&self, number: u32) -> Option<usize> {
        self.entries
            .binary_search_by_key(&number, |entry| entry.number)
            .ok()
    }

    #[cfg(test)]
    pub fn use_up_numbers(&mut self) {
        self.last_number = u32::MAX;
    }

    /// Whether these records use every entry, and the running total of text is right.
    #[cfg(test)]
    pub fn is_tidy<'a>(&self, records: impl Iterator<Item = &'a Record>) -> bool {
        let used: std::collections::BTreeSet<_> = records.map(|record| record.entry).collect();
        let text = self.entries.iter();
        let text = text.map(|entry| entry.text_bytes(self.heap_size));
        used.into_iter()
            .eq(self.entries.iter().map(|entry| entry.number))
            && text.sum::<usize>() == self.text_bytes
    }
}

fn text_bytes(heap_size: HeapSize, name: &str, path: Option<&str>, group: Option<&Group>) -> usize {
    let group = group.and_then(Group::text);
    heap_size.text(name)
        + path.map_or(0, |path| heap_size.text(path))
        + group.map_or(0, |text| heap_size.shared_text(text))
}

fn record_of(process: &ProcessSample, entry: u32) -> Record {
    let (footprint, footprint_source) = pack_reading(process.footprint);
    let (cpu_ns, cpu_source) = pack_reading(process.cpu_ns);
    let (children_cpu_ns, children_cpu_source) = pack_reading(process.children_cpu_ns);
    Record {
        entry,
        zombie: process.zombie,
        footprint_source,
        cpu_source,
        children_cpu_source,
        footprint,
        cpu_ns,
        children_cpu_ns,
    }
}

fn pack_reading(reading: Option<Reading>) -> (u64, u8) {
    let Some(reading) = reading else {
        return (0, 0);
    };
    let source = match reading.source {
        Source::PidRusage => 1,
        Source::Ledger => 2,
    };
    (reading.value, source)
}

fn unpack_reading(value: u64, source: u8) -> Result<Option<Reading>, RecordError> {
    let source = match source {
        0 => return Ok(None),
        1 => Source::PidRusage,
        2 => Source::Ledger,
        unknown => return Err(RecordError::UnknownSource(unknown)),
    };
    Ok(Some(Reading { value, source }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::child_cpu::{ChildCpu, FoundCpu};
    use crate::clock::Timestamp;
    use crate::cpu::process_rates;
    use crate::process::LedgerState;
    use crate::process::Scan;
    use std::num::NonZeroU32;
    use std::time::{Duration, SystemTime};

    const SECOND: u64 = 1_000_000_000;

    fn reading(value: u64) -> Option<Reading> {
        Some(Reading {
            value,
            source: Source::PidRusage,
        })
    }

    /// Without any groups.
    fn pack(
        table: &mut IdentityTable,
        processes: &[ProcessSample],
    ) -> Result<Vec<Record>, RecordError> {
        table.pack(processes, &ProcessGroups::new())
    }

    fn table() -> IdentityTable {
        IdentityTable::new(HeapSize::new(|bytes| bytes))
    }

    fn process(pid: i32) -> ProcessSample {
        ProcessSample {
            id: ProcessId {
                pid,
                started_at_us: 1_800_000_010_000_000,
            },
            started_awake_ns: Some(10 * SECOND),
            parent_pid: 1,
            user_id: 501,
            name: "zsh".to_string(),
            path: Some("/bin/zsh".to_string()),
            zombie: false,
            footprint: reading(3_000_000),
            cpu_ns: reading(SECOND),
            children_cpu_ns: reading(0),
            scheduling: None,
        }
    }

    fn scan(seconds: u64, processes: Vec<ProcessSample>) -> Scan {
        Scan {
            time: Timestamp {
                awake_ns: seconds * SECOND,
                total_ns: seconds * SECOND,
                wall: SystemTime::UNIX_EPOCH,
                boot_id: Some("this boot".to_string()),
            },
            took: Duration::from_millis(5),
            core_count: NonZeroU32::new(8).unwrap(),
            processes,
            exited_during: Vec::new(),
            ledger: LedgerState::default(),
        }
    }

    #[test]
    fn processes_come_back_the_same_and_in_order() {
        let mut zombie = process(70);
        zombie.zombie = true;
        zombie.path = None;
        let processes = [process(90), zombie, process(80)];

        let mut table = table();
        let first = pack(&mut table, &processes).unwrap();
        assert_eq!(table.unpack(&first).unwrap(), processes);

        // The next scan lists them in another order.
        let [a, b, c] = processes.clone();
        let reordered = [c, a, b];
        let second = pack(&mut table, &reordered).unwrap();
        assert_eq!(table.unpack(&second).unwrap(), reordered);
        assert_eq!(table.unpack(&first).unwrap(), processes);
        assert_eq!(table.entries.len(), 3);
    }

    #[test]
    fn unavailable_and_zero_stay_different() {
        let mut table = table();
        let other = Some(Reading {
            value: 7,
            source: Source::Ledger,
        });
        // Every reading takes each kind in turn, so mixing two of them up can't go unnoticed.
        let kinds = [None, reading(0), other];
        for turn in 0..3 {
            let mut sample = process(50);
            sample.footprint = kinds[turn];
            sample.cpu_ns = kinds[(turn + 1) % 3];
            sample.children_cpu_ns = kinds[(turn + 2) % 3];
            let records = pack(&mut table, std::slice::from_ref(&sample)).unwrap();
            assert_eq!(table.unpack(&records).unwrap(), [sample]);
        }
    }

    #[test]
    fn any_changed_detail_adds_an_entry_and_keeps_the_cpu_history() {
        let changes: [fn(&mut ProcessSample); 5] = [
            |p| p.started_awake_ns = None,
            |p| p.parent_pid = 2,
            |p| p.user_id = 0,
            |p| p.name = "node".to_string(),
            |p| p.path = Some("/usr/local/bin/node".to_string()),
        ];
        for change in changes {
            let old = process(50);
            let mut new = old.clone();
            change(&mut new);
            new.cpu_ns = reading(2 * SECOND);
            new.children_cpu_ns = reading(3 * SECOND);

            let mut table = table();
            let old_records = pack(&mut table, std::slice::from_ref(&old)).unwrap();
            let new_records = pack(&mut table, std::slice::from_ref(&new)).unwrap();
            assert_eq!(table.entries.len(), 2);

            let before = scan(100, table.unpack(&old_records).unwrap());
            let after = scan(102, table.unpack(&new_records).unwrap());
            assert_eq!(before.processes, [old]);
            assert_eq!(after.processes, [new]);

            let id = process(50).id;
            assert_eq!(process_rates(&before, &after)[&id], Some(0.5));
            let mut tracker = ChildCpu::new();
            tracker.update(&before);
            let expected = FoundCpu::Credited {
                ns: 3 * SECOND,
                since_awake_ns: 100 * SECOND,
            };
            assert_eq!(tracker.update(&after)[&id], Some(expected));
        }
    }

    #[test]
    fn a_reused_pid_gets_its_own_entry() {
        let old = process(50);
        let mut reused = process(50);
        reused.id.started_at_us += 91_000_000;

        let mut table = table();
        let old_records = pack(&mut table, std::slice::from_ref(&old)).unwrap();
        let new_records = pack(&mut table, std::slice::from_ref(&reused)).unwrap();
        assert_ne!(old_records[0].entry, new_records[0].entry);
        assert_eq!(table.unpack(&old_records).unwrap(), [old]);
        assert_eq!(table.unpack(&new_records).unwrap(), [reused]);
    }

    #[test]
    fn lookup_map_only_holds_the_newest_scan() {
        let mut table = table();
        let exited = pack(&mut table, &[process(50), process(60)]).unwrap();
        pack(&mut table, &[process(60), process(70)]).unwrap();

        let mut current: Vec<_> = table.current.keys().map(|id| id.pid).collect();
        current.sort();
        assert_eq!(current, [60, 70]);
        // Older records still need the one that exited.
        assert_eq!(table.unpack(&exited).unwrap()[0], process(50));
    }

    #[test]
    fn running_out_of_numbers_changes_nothing() {
        let mut table = table();
        table.last_number = u32::MAX - 2;
        let records = pack(&mut table, &[process(50)]).unwrap();
        let before = table.clone();

        // There's a number left for the first new process, but not for the second.
        let too_many = [process(50), process(60), process(70)];
        assert_eq!(
            pack(&mut table, &too_many),
            Err(RecordError::OutOfEntryNumbers)
        );
        assert_eq!(table.entries, before.entries);
        assert_eq!(table.last_number, before.last_number);
        assert_eq!(table.current, before.current);
        assert_eq!(table.newest_scan, before.newest_scan);
        assert_eq!(table.text_bytes, before.text_bytes);
        assert_eq!(table.unpack(&records).unwrap(), [process(50)]);

        // The failed scan didn't use up the last number.
        let last = pack(&mut table, &[process(50), process(60)]).unwrap();
        assert_eq!(last[1].entry, u32::MAX);
        assert_eq!(table.unpack(&last).unwrap(), [process(50), process(60)]);
    }

    #[test]
    fn a_bad_record_is_an_error() {
        let mut table = table();
        let good = pack(&mut table, &[process(50)]).unwrap()[0];

        for entry in [0, 2] {
            let bad = Record { entry, ..good };
            let expected = Err(RecordError::UnknownEntry(entry));
            assert_eq!(table.unpack(&[good, bad]), expected);
        }

        let (mut footprint, mut cpu, mut children) = (good, good, good);
        footprint.footprint_source = 3;
        cpu.cpu_source = 3;
        children.children_cpu_source = 3;
        for bad in [footprint, cpu, children] {
            assert_eq!(
                table.unpack(&[good, bad]),
                Err(RecordError::UnknownSource(3))
            );
        }
    }
}
