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
}

impl Entry {
    fn new(number: u32, process: &ProcessSample) -> Self {
        Self {
            number,
            id: process.id,
            started_awake_ns: process.started_awake_ns,
            parent_pid: process.parent_pid,
            user_id: process.user_id,
            name: process.name.as_str().into(),
            path: process.path.as_deref().map(Into::into),
        }
    }

    fn still_describes(&self, process: &ProcessSample) -> bool {
        self.id == process.id
            && self.started_awake_ns == process.started_awake_ns
            && self.parent_pid == process.parent_pid
            && self.user_id == process.user_id
            && *self.name == *process.name
            && self.path.as_deref() == process.path.as_deref()
    }
}

/// Everything records need to be turned back into processes.
///
/// Entries are never edited, because older records still point to them. When something about a
/// process changes, it gets a new entry with the same `ProcessId`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IdentityTable {
    /// Sorted by number.
    entries: Vec<Entry>,
    /// The highest number given out so far. The first entry is number 1.
    last_number: u32,
    /// The entry of each process in the newest scan.
    current: HashMap<ProcessId, u32>,
}

impl IdentityTable {
    /// Packs one scan's processes, in the same order. If it fails, the table hasn't changed.
    pub fn pack(&mut self, processes: &[ProcessSample]) -> Result<Vec<Record>, RecordError> {
        let mut records = Vec::with_capacity(processes.len());
        let mut current = HashMap::with_capacity(processes.len());
        let mut added = Vec::new();
        let mut last_number = self.last_number;

        for process in processes {
            let number = match self.current_entry(process.id) {
                Some(entry) if entry.still_describes(process) => entry.number,
                _ => {
                    last_number = last_number
                        .checked_add(1)
                        .ok_or(RecordError::OutOfEntryNumbers)?;
                    added.push(Entry::new(last_number, process));
                    last_number
                }
            };
            current.insert(process.id, number);
            records.push(record_of(process, number));
        }

        self.entries.extend(added);
        self.last_number = last_number;
        self.current = current;
        Ok(records)
    }

    /// Turns records back into the processes they were made from, in the same order.
    pub fn unpack(&self, records: &[Record]) -> Result<Vec<ProcessSample>, RecordError> {
        records
            .iter()
            .map(|record| self.unpack_one(record))
            .collect()
    }

    fn unpack_one(&self, record: &Record) -> Result<ProcessSample, RecordError> {
        let entry = self
            .entry(record.entry)
            .ok_or(RecordError::UnknownEntry(record.entry))?;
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
        })
    }

    fn current_entry(&self, id: ProcessId) -> Option<&Entry> {
        self.entry(*self.current.get(&id)?)
    }

    fn entry(&self, number: u32) -> Option<&Entry> {
        let index = self
            .entries
            .binary_search_by_key(&number, |entry| entry.number)
            .ok()?;
        Some(&self.entries[index])
    }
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
        #[cfg(test)]
        Source::Test => 255,
    };
    (reading.value, source)
}

fn unpack_reading(value: u64, source: u8) -> Result<Option<Reading>, RecordError> {
    let source = match source {
        0 => return Ok(None),
        1 => Source::PidRusage,
        #[cfg(test)]
        255 => Source::Test,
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
        }
    }

    #[test]
    fn processes_come_back_the_same_and_in_order() {
        let mut zombie = process(70);
        zombie.zombie = true;
        zombie.path = None;
        let processes = [process(90), zombie, process(80)];

        let mut table = IdentityTable::default();
        let first = table.pack(&processes).unwrap();
        assert_eq!(table.unpack(&first).unwrap(), processes);

        // The next scan lists them in another order.
        let [a, b, c] = processes.clone();
        let reordered = [c, a, b];
        let second = table.pack(&reordered).unwrap();
        assert_eq!(table.unpack(&second).unwrap(), reordered);
        assert_eq!(table.unpack(&first).unwrap(), processes);
        assert_eq!(table.entries.len(), 3);
    }

    #[test]
    fn unavailable_and_zero_stay_different() {
        let mut table = IdentityTable::default();
        let other = Some(Reading {
            value: 7,
            source: Source::Test,
        });
        // Every reading takes each kind in turn, so mixing two of them up can't go unnoticed.
        let kinds = [None, reading(0), other];
        for turn in 0..3 {
            let mut sample = process(50);
            sample.footprint = kinds[turn];
            sample.cpu_ns = kinds[(turn + 1) % 3];
            sample.children_cpu_ns = kinds[(turn + 2) % 3];
            let records = table.pack(std::slice::from_ref(&sample)).unwrap();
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

            let mut table = IdentityTable::default();
            let old_records = table.pack(std::slice::from_ref(&old)).unwrap();
            let new_records = table.pack(std::slice::from_ref(&new)).unwrap();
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

        let mut table = IdentityTable::default();
        let old_records = table.pack(std::slice::from_ref(&old)).unwrap();
        let new_records = table.pack(std::slice::from_ref(&reused)).unwrap();
        assert_ne!(old_records[0].entry, new_records[0].entry);
        assert_eq!(table.unpack(&old_records).unwrap(), [old]);
        assert_eq!(table.unpack(&new_records).unwrap(), [reused]);
    }

    #[test]
    fn lookup_map_only_holds_the_newest_scan() {
        let mut table = IdentityTable::default();
        let exited = table.pack(&[process(50), process(60)]).unwrap();
        table.pack(&[process(60), process(70)]).unwrap();

        let mut current: Vec<_> = table.current.keys().map(|id| id.pid).collect();
        current.sort();
        assert_eq!(current, [60, 70]);
        // Older records still need the one that exited.
        assert_eq!(table.unpack(&exited).unwrap()[0], process(50));
    }

    #[test]
    fn running_out_of_numbers_changes_nothing() {
        let mut table = IdentityTable {
            last_number: u32::MAX - 2,
            ..IdentityTable::default()
        };
        let records = table.pack(&[process(50)]).unwrap();
        let before = table.clone();

        // There's a number left for the first new process, but not for the second.
        let too_many = [process(50), process(60), process(70)];
        assert_eq!(table.pack(&too_many), Err(RecordError::OutOfEntryNumbers));
        assert_eq!(table, before);
        assert_eq!(table.unpack(&records).unwrap(), [process(50)]);

        // The failed scan didn't use up the last number.
        let last = table.pack(&[process(50), process(60)]).unwrap();
        assert_eq!(last[1].entry, u32::MAX);
        assert_eq!(table.unpack(&last).unwrap(), [process(50), process(60)]);
    }

    #[test]
    fn a_bad_record_is_an_error() {
        let mut table = IdentityTable::default();
        let good = table.pack(&[process(50)]).unwrap()[0];

        for entry in [0, 2] {
            let bad = Record { entry, ..good };
            let expected = Err(RecordError::UnknownEntry(entry));
            assert_eq!(table.unpack(&[good, bad]), expected);
        }

        let (mut footprint, mut cpu, mut children) = (good, good, good);
        footprint.footprint_source = 2;
        cpu.cpu_source = 2;
        children.children_cpu_source = 2;
        for bad in [footprint, cpu, children] {
            assert_eq!(
                table.unpack(&[good, bad]),
                Err(RecordError::UnknownSource(2))
            );
        }
    }
}
