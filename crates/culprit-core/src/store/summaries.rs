use super::gaps::MOST_GAPS;
use super::limits::{Remover, set_foreign_keys};
use super::{Store, StoreError};
use crate::clock::{Gap, Timestamp};
use crate::contention::Contention;
use crate::gaps::RecordingGap;
use crate::groups::{AppId, Group};
use crate::process::{LedgerCheck, LedgerState, ProcessId, Source};
use crate::ring::{Missed, MissedTime, MissedTimes};
use crate::safe_name::SafeName;
use crate::summaries::{
    ContentionUse, CpuUse, FoundTotals, MacUse, MemoryUse, Readings, Rest, Summary, Workload,
};
use crate::system::Pressure;
use crate::usage::Interval;
use rusqlite::types::Value;
use rusqlite::{Connection, OptionalExtension, Row, Transaction, TransactionBehavior};
use rusqlite::{params, params_from_iter};
use std::collections::HashMap;
use std::ops::Range;
use std::time::{Duration, SystemTime};

/// Every source there is. See `source_bit`.
const SOURCES: &[Source] = &[Source::PidRusage, Source::Ledger];

/// The number a source has on disk. It says where saved measurements came from, so never change
/// one or use it for something else. A new source gets the next power of two.
fn source_bit(source: Source) -> i64 {
    match source {
        Source::PidRusage => 1,
        Source::Ledger => 2,
    }
}

/// Where summaries of one length are kept.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Tables {
    pub summaries: &'static str,
    pub rows: &'static str,
}

pub(super) const WINDOWS: Tables = Tables {
    summaries: "windows",
    rows: "window_rows",
};
pub(super) const MINUTES: Tables = Tables {
    summaries: "minutes",
    rows: "minute_rows",
};

/// The most that fits in one save. SQLite's extra files grow with it.
pub const MOST_WINDOWS: usize = 12;
pub const MOST_MINUTES: usize = 2;

/// Who used something, in a summary that was read back.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SavedWorkload {
    /// The same in every summary. Two apps can have the same name, so go by this.
    pub id: i64,
    pub kind: SavedKind,
    /// The agent, bundle ID, app folder without its path, or process name. `None` if it's
    /// unknown, and for `System`.
    pub name: Option<String>,
    /// The process, or the one that started the session.
    pub process: Option<ProcessId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SavedKind {
    Session,
    /// Has a bundle ID, so it stays the same workload for good.
    App,
    /// Counts as a new workload after Culprit restarts, because only its name is saved.
    AppFolder,
    Process,
    System,
}

pub(super) fn create_tables(db: &Connection) -> rusqlite::Result<()> {
    db.execute_batch(include_str!("workloads.sql"))?;
    for tables in [WINDOWS, MINUTES] {
        let sql = include_str!("summaries.sql")
            .replace("{summaries}", tables.summaries)
            .replace("{rows}", tables.rows);
        db.execute_batch(&sql)?;
    }
    Ok(())
}

impl Store {
    /// Saves finished windows and minutes. Either all of it is saved or none of it.
    ///
    /// Ones that are already there are skipped, so it's safe to try again after an error. The
    /// others have to be newer than everything in their table, and take the place of the oldest
    /// ones once it's full.
    pub fn save(&mut self, windows: &[Summary], minutes: &[Summary]) -> Result<(), StoreError> {
        self.save_with_gaps(windows, minutes, &[])
    }

    /// The same, together with what's missing around them.
    ///
    /// Save everything in the order it happened. After a crash, only the time after the newest
    /// thing that was saved gets a gap, so nothing older may still be waiting.
    pub fn save_with_gaps(
        &mut self,
        windows: &[Summary],
        minutes: &[Summary],
        gaps: &[RecordingGap],
    ) -> Result<(), StoreError> {
        if windows.len() > MOST_WINDOWS || minutes.len() > MOST_MINUTES || gaps.len() > MOST_GAPS {
            return Err(StoreError::NotSavable("it's too much for one save"));
        }
        // A cleanup turns them off.
        set_foreign_keys(&self.db, true)?;
        self.check_extra_files(self.limits.extra)?;
        // Dropping it without a commit undoes everything.
        let db = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut saving = Saving {
            db: &db,
            known: &self.app_folders,
            new: HashMap::new(),
            remover: Remover {
                db: &db,
                limits: self.limits,
                removed: 0,
            },
        };
        for (summaries, tables) in [(windows, WINDOWS), (minutes, MINUTES)] {
            for summary in summaries {
                saving.save(summary, tables)?;
            }
        }
        for gap in gaps {
            saving.save_gap(gap, self.limits.gaps)?;
        }
        let new = saving.new;
        db.commit()?;
        self.app_folders.extend(new);
        Ok(())
    }

    /// The windows that ended during this time, oldest first.
    pub fn windows(
        &self,
        ended: Range<SystemTime>,
    ) -> Result<Vec<Summary<SavedWorkload>>, StoreError> {
        self.read(ended, WINDOWS)
    }

    /// The same for minutes. They include the windows, so never add the two up.
    pub fn minutes(
        &self,
        ended: Range<SystemTime>,
    ) -> Result<Vec<Summary<SavedWorkload>>, StoreError> {
        self.read(ended, MINUTES)
    }

    fn read(
        &self,
        ended: Range<SystemTime>,
        tables: Tables,
    ) -> Result<Vec<Summary<SavedWorkload>>, StoreError> {
        // Everything is read as it was at one moment.
        let db = self.db.unchecked_transaction()?;
        let sql = format!(
            "SELECT *, {0}.id AS summary_id FROM {0} JOIN boots ON boots.id = boot
             WHERE end_wall_ns >= ? AND end_wall_ns < ? ORDER BY boot, start_awake_ns",
            tables.summaries
        );
        let mut statement = db.prepare(&sql)?;
        let mut found = statement.query([wall_ns(ended.start)?, wall_ns(ended.end)?])?;
        let mut summaries = Vec::new();
        while let Some(row) = found.next()? {
            let mut summary = read_summary(row)?;
            read_rows(&db, tables, row.get("summary_id")?, &mut summary)?;
            summaries.push(summary);
        }
        Ok(summaries)
    }
}

/// A save that isn't finished yet.
pub(super) struct Saving<'a> {
    pub(super) db: &'a Transaction<'a>,
    known: &'a HashMap<AppId, i64>,
    /// Only counts once the save is finished.
    new: HashMap<AppId, i64>,
    remover: Remover<'a>,
}

impl Saving<'_> {
    fn save(&mut self, summary: &Summary, tables: Tables) -> Result<(), StoreError> {
        let boot_id = summary.start.boot_id.as_deref();
        let boot_id = boot_id.filter(|_| summary.start.boot_id == summary.end.boot_id);
        let Some(boot_id) = boot_id.and_then(SafeName::new) else {
            return Err(StoreError::NotSavable("it isn't from one known boot"));
        };
        let mut columns = summary_columns(summary)?;
        let boot = self.boot(&boot_id)?;
        if self.is_saved(summary, boot, tables)? {
            return Ok(());
        }
        self.check_newer(summary, boot, tables)?;

        columns.add("id", self.remover.make_room(tables)?);
        columns.add("boot", boot);
        columns.insert(self.db, tables.summaries, "")?;
        let id = self.db.last_insert_rowid();

        for (group, workload) in &summary.workloads {
            let who = self.workload(group, boot, summary)?;
            self.save_row(id, who, workload, tables)?;
        }
        let rest = summary.rest.as_ref().map(|rest| &rest.totals);
        for (kind, workload) in [
            ("other", summary.other.as_ref()),
            ("unmeasured", summary.unmeasured.as_ref()),
            ("rest", rest),
        ] {
            if let Some(workload) = workload {
                let who = self.shared(kind, "")?;
                self.save_row(id, who, workload, tables)?;
            }
        }
        Ok(())
    }

    /// If there's already one that starts at the same time, it has to be this one.
    fn is_saved(&self, summary: &Summary, boot: i64, tables: Tables) -> Result<bool, StoreError> {
        let sql = format!(
            "SELECT end_awake_ns = ? AND steps = ? FROM {} WHERE boot = ? AND start_awake_ns = ?",
            tables.summaries
        );
        let times = [&summary.end, &summary.start].map(|time| whole(time.awake_ns));
        let [end, start] = times;
        let values = params![end?, summary.steps, boot, start?];
        let same = self.db.query_row(&sql, values, |row| row.get(0));
        match same.optional()? {
            Some(false) => Err(StoreError::NotSavable(
                "another one starts at the same time",
            )),
            found => Ok(found.is_some()),
        }
    }

    /// Newer boots have higher numbers. The newest summary always stays, and its boot with it,
    /// so a new boot can't get a number that's too low.
    ///
    /// Once a boot is gone, a late summary from it would look new. That can't happen while
    /// unsaved summaries are only kept in memory, because those don't outlive their boot.
    fn check_newer(&self, summary: &Summary, boot: i64, tables: Tables) -> Result<(), StoreError> {
        let newest = format!(
            "SELECT boot, end_awake_ns FROM {} ORDER BY boot DESC, start_awake_ns DESC LIMIT 1",
            tables.summaries
        );
        let newest = self
            .db
            .query_row(&newest, [], |row| Ok((row.get(0)?, row.get(1)?)));
        match newest.optional()? {
            Some(newest) if (boot, whole(summary.start.awake_ns)?) < newest => {
                Err(StoreError::Stale)
            }
            _ => Ok(()),
        }
    }

    fn save_row(
        &self,
        summary: i64,
        who: i64,
        workload: &Workload,
        tables: Tables,
    ) -> Result<(), StoreError> {
        let mut columns = workload_columns(workload)?;
        columns.add("summary", summary);
        columns.add("workload", who);
        columns.insert(self.db, tables.rows, "")
    }

    pub(super) fn boot(&self, boot_id: &SafeName) -> Result<i64, StoreError> {
        let boot_id = [boot_id.as_str()];
        let found = "SELECT id FROM boots WHERE boot_id = ?";
        let found = self.db.query_row(found, boot_id, |row| row.get(0));
        if let Some(id) = found.optional()? {
            return Ok(id);
        }
        let new = "INSERT INTO boots (boot_id) VALUES (?)";
        self.db.execute(new, boot_id)?;
        Ok(self.db.last_insert_rowid())
    }

    /// Finds the workload's number, or gives it one.
    fn workload(&mut self, group: &Group, boot: i64, summary: &Summary) -> Result<i64, StoreError> {
        match group {
            Group::Session(session) => self.session(boot, session.root, session.agent.name()),
            Group::Single(id) => self.process(boot, *id, summary.names.get(id)),
            Group::System => self.shared("system", ""),
            Group::App(app) => match app {
                AppId::Bundle(id) if let Some(id) = SafeName::new(id) => {
                    self.shared("app", id.as_str())
                }
                // That isn't a real bundle ID, so it's as good as none.
                AppId::Bundle(_) => self.app_folder(app, None),
                AppId::Folder(path) => self.app_folder(app, SafeName::last_part_of(path)),
            },
        }
    }

    fn session(&self, boot: i64, root: ProcessId, agent: &str) -> Result<i64, StoreError> {
        let started = whole(root.started_at_us)?;
        let found = "SELECT id FROM workloads WHERE kind = 'session'
            AND boot = ? AND pid = ? AND started_at_us = ? AND name = ?";
        let values = params![boot, root.pid, started, agent];
        let found = self.db.query_row(found, values, |row| row.get(0));
        match found.optional()? {
            Some(id) => Ok(id),
            None => self.new_workload("session", Some(agent), Some((boot, root.pid, started))),
        }
    }

    fn process(
        &self,
        boot: i64,
        id: ProcessId,
        name: Option<&SafeName>,
    ) -> Result<i64, StoreError> {
        let name = name.map(SafeName::as_str);
        let started = whole(id.started_at_us)?;
        let found = "SELECT id, name FROM workloads WHERE kind = 'process'
            AND boot = ? AND pid = ? AND started_at_us = ?";
        let found = self
            .db
            .query_row(found, params![boot, id.pid, started], |row| {
                Ok((row.get(0)?, row.get::<_, Option<String>>(1)?))
            });
        let Some((known, saved_name)) = found.optional()? else {
            return self.new_workload("process", name, Some((boot, id.pid, started)));
        };
        // It may have started another program since.
        if name.is_some() && name != saved_name.as_deref() {
            let rename = "UPDATE workloads SET name = ? WHERE id = ?";
            self.db.execute(rename, params![name, known])?;
        }
        Ok(known)
    }

    /// For kinds where the name is all it takes. It's empty if there's only one of that kind.
    fn shared(&self, kind: &str, name: &str) -> Result<i64, StoreError> {
        let found = "SELECT id FROM workloads
            WHERE kind NOT IN ('session', 'process', 'app folder')
            AND kind = ? AND ifnull(name, '') = ?";
        let found = self.db.query_row(found, [kind, name], |row| row.get(0));
        match found.optional()? {
            Some(id) => Ok(id),
            None => self.new_workload(kind, Some(name).filter(|name| !name.is_empty()), None),
        }
    }

    /// Only the path tells these apart, and that stays in memory.
    fn app_folder(&mut self, app: &AppId, name: Option<SafeName>) -> Result<i64, StoreError> {
        if let Some(id) = self.known.get(app).or_else(|| self.new.get(app)) {
            return Ok(*id);
        }
        let name = name.as_ref().map(SafeName::as_str);
        let id = self.new_workload("app folder", name, None)?;
        self.new.insert(app.clone(), id);
        Ok(id)
    }

    fn new_workload(
        &self,
        kind: &str,
        name: Option<&str>,
        process: Option<(i64, i32, i64)>,
    ) -> Result<i64, StoreError> {
        let boot = process.map(|(boot, _, _)| boot);
        let pid = process.map(|(_, pid, _)| pid);
        let started = process.map(|(_, _, started)| started);
        let new = "INSERT INTO workloads (kind, name, boot, pid, started_at_us)
            VALUES (?, ?, ?, ?, ?)";
        self.db
            .execute(new, params![kind, name, boot, pid, started])?;
        Ok(self.db.last_insert_rowid())
    }
}

/// Values together with their column's name, so they can't end up in the wrong one.
#[derive(Default)]
pub(super) struct Columns(Vec<(String, Value)>);

impl Columns {
    pub(super) fn add(&mut self, name: &str, value: impl Into<Value>) {
        self.0.push((name.to_string(), value.into()));
    }

    fn whole(&mut self, name: &str, value: impl Into<Option<u64>>) -> Result<(), StoreError> {
        self.add(name, value.into().map(whole).transpose()?);
        Ok(())
    }

    fn real(&mut self, name: &str, number: Option<f64>) -> Result<(), StoreError> {
        // SQLite would quietly turn some of these into NULL.
        if number.is_some_and(|number| !number.is_finite()) {
            return Err(StoreError::NotSavable("a number isn't a real amount"));
        }
        self.add(name, number);
        Ok(())
    }

    fn missed(&mut self, prefix: &str, missed: Missed) -> Result<(), StoreError> {
        let Missed {
            failed,
            skipped,
            too_big,
            times,
        } = missed;
        self.add(&format!("{prefix}_failed"), failed);
        self.add(&format!("{prefix}_skipped"), skipped);
        self.add(&format!("{prefix}_too_big"), too_big);
        if let Some(MissedTimes { first, last }) = times {
            for (which, time) in [("first", first), ("last", last)] {
                let prefix = format!("{prefix}_{which}");
                self.time(&prefix, time.awake_ns, time.total_ns, time.wall)?;
            }
        }
        Ok(())
    }

    fn time(
        &mut self,
        prefix: &str,
        awake_ns: u64,
        total_ns: u64,
        wall: SystemTime,
    ) -> Result<(), StoreError> {
        self.whole(&format!("{prefix}_awake_ns"), awake_ns)?;
        self.whole(&format!("{prefix}_total_ns"), total_ns)?;
        self.add(&format!("{prefix}_wall_ns"), wall_ns(wall)?);
        Ok(())
    }

    fn readings(&mut self, prefix: &str, readings: &Readings) {
        let Readings {
            taken,
            expected,
            sources,
        } = readings;
        self.add(&format!("{prefix}_taken"), *taken);
        self.add(&format!("{prefix}_expected"), *expected);
        let bits = sources
            .iter()
            .fold(0, |bits, source| bits | source_bit(*source));
        self.add(&format!("{prefix}_sources"), bits);
    }

    /// Columns that aren't mentioned are NULL.
    pub(super) fn insert(
        self,
        db: &Connection,
        table: &str,
        ending: &str,
    ) -> Result<(), StoreError> {
        let (names, values): (Vec<_>, Vec<_>) = self.0.into_iter().unzip();
        let places = vec!["?"; names.len()].join(", ");
        let names = names.join(", ");
        let sql = format!("INSERT INTO {table} ({names}) VALUES ({places}) {ending}");
        db.execute(&sql, params_from_iter(values))?;
        Ok(())
    }
}

// These take everything apart, so a new field that isn't saved doesn't compile.

fn summary_columns(summary: &Summary) -> Result<Columns, StoreError> {
    let Summary {
        start,
        end,
        windows,
        steps,
        continuous_steps,
        longest_step_ns,
        slow_scans,
        missed,
        interrupted_by,
        workloads: _,
        names: _,
        other: _,
        unmeasured: _,
        rest,
        mac,
        contention,
        ledger,
    } = summary;
    let mut columns = Columns::default();
    columns.time("start", start.awake_ns, start.total_ns, start.wall)?;
    columns.time("end", end.awake_ns, end.total_ns, end.wall)?;
    columns.add("windows", *windows);
    columns.add("steps", *steps);
    columns.add("continuous_steps", *continuous_steps);
    columns.whole("longest_step_ns", *longest_step_ns)?;
    columns.add("slow_scans", *slow_scans);
    columns.missed("missed", *missed)?;

    if let Some(Interval { gap, missed }) = interrupted_by {
        let (kind, awake_ns, asleep_ns) = match *gap {
            Gap::Awake { awake_ns } => ("awake", Some(awake_ns), None),
            Gap::Slept {
                awake_ns,
                asleep_ns,
            } => ("slept", Some(awake_ns), Some(asleep_ns)),
            Gap::Restarted => ("restarted", None, None),
            Gap::UnknownBoot => ("unknown boot", None, None),
            Gap::Invalid => ("invalid", None, None),
        };
        columns.add("interrupted_by", kind.to_string());
        columns.whole("interrupted_awake_ns", awake_ns)?;
        columns.whole("interrupted_asleep_ns", asleep_ns)?;
        columns.missed("interrupted", *missed)?;
    }
    if let Some(Rest {
        sessions,
        apps,
        singles,
        totals: _,
    }) = rest
    {
        columns.add("rest_sessions", *sessions);
        columns.add("rest_apps", *apps);
        columns.add("rest_singles", *singles);
    }

    let MacUse {
        samples,
        start_awake_ns,
        end_awake_ns,
        longest_gap_ns,
        cpu_ns,
        cpu_measured_ns,
        peak_cores,
        swapped_in,
        swapped_out,
        compressed,
        decompressed,
        memory_measured_ns,
        worst_pressure,
        pressure_samples,
        swap_used,
    } = mac;
    columns.add("mac_samples", *samples);
    columns.whole("mac_start_awake_ns", *start_awake_ns)?;
    columns.whole("mac_end_awake_ns", *end_awake_ns)?;
    columns.whole("mac_longest_gap_ns", *longest_gap_ns)?;
    columns.whole("mac_cpu_ns", measured(*cpu_ns, *cpu_measured_ns))?;
    columns.whole("mac_cpu_measured_ns", *cpu_measured_ns)?;
    columns.real("mac_peak_cores", *peak_cores)?;
    for (name, bytes) in [
        ("mac_swapped_in", swapped_in),
        ("mac_swapped_out", swapped_out),
        ("mac_compressed", compressed),
        ("mac_decompressed", decompressed),
    ] {
        columns.whole(name, measured(*bytes, *memory_measured_ns))?;
    }
    columns.whole("mac_memory_measured_ns", *memory_measured_ns)?;
    let pressure = worst_pressure.map(|pressure| match pressure {
        Pressure::Normal => 1,
        Pressure::Warning => 2,
        Pressure::Critical => 4,
    });
    columns.add("mac_worst_pressure", pressure);
    columns.add("mac_pressure_samples", *pressure_samples);
    columns.whole("mac_swap_used", *swap_used)?;

    let ContentionUse {
        total,
        measured_steps,
        highest_slowdown,
        judged_steps,
        contended_steps,
    } = contention;
    let Contention {
        cpu_ns,
        runnable_ns,
        counted,
        mostly_idle,
        low_priority,
        unavailable,
        invalid,
        gone,
    } = *total;
    columns.add("contention_steps", *measured_steps);
    columns.add("contention_judged_steps", *judged_steps);
    columns.add("contention_contended_steps", *contended_steps);
    columns.whole("contention_cpu_ns", measured(cpu_ns, counted.into()))?;
    columns.whole(
        "contention_runnable_ns",
        measured(runnable_ns, counted.into()),
    )?;
    columns.real("contention_highest_slowdown", *highest_slowdown)?;
    columns.add("contention_counted", counted);
    columns.add("contention_mostly_idle", mostly_idle);
    columns.add("contention_low_priority", low_priority);
    columns.add("contention_unavailable", unavailable);
    columns.add("contention_invalid", invalid);
    columns.add("contention_gone", gone);

    let LedgerState { memory, cpu } = *ledger;
    columns.add("ledger_memory", ledger_text(memory).to_string());
    columns.add("ledger_cpu", ledger_text(cpu).to_string());
    Ok(columns)
}

fn ledger_text(check: LedgerCheck) -> &'static str {
    match check {
        LedgerCheck::Unavailable => "unavailable",
        LedgerCheck::Unchecked => "unchecked",
        LedgerCheck::Passed => "passed",
        LedgerCheck::Failed => "failed",
    }
}

fn read_ledger(row: &Row, column: &str) -> Result<LedgerCheck, StoreError> {
    let text: String = row.get(column)?;
    match text.as_str() {
        "unavailable" => Ok(LedgerCheck::Unavailable),
        "unchecked" => Ok(LedgerCheck::Unchecked),
        "passed" => Ok(LedgerCheck::Passed),
        "failed" => Ok(LedgerCheck::Failed),
        _ => Err(damaged("unknown ledger check")),
    }
}

fn workload_columns(workload: &Workload) -> Result<Columns, StoreError> {
    let Workload {
        windows,
        most_processes,
        unconfirmed_exits,
        listed_scans,
        listed_ns,
        cpu,
        memory,
        found_cpu,
        steps: _,
    } = workload;
    let mut columns = Columns::default();
    columns.add("windows", *windows);
    columns.add("most_processes", *most_processes);
    columns.add("unconfirmed_exits", *unconfirmed_exits);
    columns.add("listed_scans", *listed_scans);
    columns.whole("listed_ns", *listed_ns)?;

    let CpuUse {
        ns,
        measured_ns,
        peak_cores,
        readings,
    } = cpu;
    columns.whole("cpu_ns", measured(*ns, *measured_ns))?;
    columns.whole("cpu_measured_ns", *measured_ns)?;
    columns.real("cpu_peak_cores", *peak_cores)?;
    columns.readings("cpu", readings);

    let MemoryUse {
        sum,
        measured_scans,
        peak,
        readings,
    } = memory;
    columns.whole("memory_sum", measured(*sum, (*measured_scans).into()))?;
    columns.add("memory_measured_scans", *measured_scans);
    columns.whole("memory_peak", *peak)?;
    columns.readings("memory", readings);

    let FoundTotals {
        credited_ns,
        credited_since_awake_ns,
        set_aside_ns,
        unknown,
    } = found_cpu;
    columns.whole("credited_ns", *credited_ns)?;
    columns.whole("credited_since_awake_ns", *credited_since_awake_ns)?;
    columns.whole("set_aside_ns", *set_aside_ns)?;
    columns.add("found_unknown", *unknown);
    Ok(columns)
}

/// In memory, an amount that was never measured is 0.
fn measured(amount: u64, measured_over: u64) -> Option<u64> {
    (measured_over > 0).then_some(amount)
}

/// SQLite's biggest number is half of ours.
pub(super) fn whole(number: u64) -> Result<i64, StoreError> {
    let too_big = |_| StoreError::NotSavable("a number is too big");
    number.try_into().map_err(too_big)
}

/// Nanoseconds since 1970, or before it if it's negative.
pub(super) fn wall_ns(wall: SystemTime) -> Result<i64, StoreError> {
    let ns = match wall.duration_since(SystemTime::UNIX_EPOCH) {
        Ok(after) => i64::try_from(after.as_nanos()),
        Err(before) => i64::try_from(before.duration().as_nanos()).map(|ns| -ns),
    };
    ns.map_err(|_| StoreError::NotSavable("a date is out of range"))
}

fn read_summary(row: &Row) -> Result<Summary<SavedWorkload>, StoreError> {
    let boot_id: String = row.get("boot_id")?;
    let time = |prefix| -> Result<_, StoreError> {
        let time = read_time(row, prefix)?.ok_or_else(|| damaged("a time is missing"))?;
        Ok(Timestamp {
            awake_ns: time.awake_ns,
            total_ns: time.total_ns,
            wall: time.wall,
            boot_id: Some(boot_id.clone()),
        })
    };
    let interrupted_by: Option<String> = row.get("interrupted_by")?;
    let interrupted_by = interrupted_by.map(|kind| -> Result<_, StoreError> {
        let gap = match kind.as_str() {
            "awake" => Gap::Awake {
                awake_ns: number(row, "interrupted_awake_ns")?,
            },
            "slept" => Gap::Slept {
                awake_ns: number(row, "interrupted_awake_ns")?,
                asleep_ns: number(row, "interrupted_asleep_ns")?,
            },
            "restarted" => Gap::Restarted,
            "unknown boot" => Gap::UnknownBoot,
            "invalid" => Gap::Invalid,
            _ => return Err(damaged("unknown interruption")),
        };
        let missed = read_missed(row, "interrupted")?;
        Ok(Interval { gap, missed })
    });
    let rest = known(row, "rest_sessions")?.map(|sessions| -> Result<_, StoreError> {
        Ok(Rest {
            sessions,
            apps: number(row, "rest_apps")?,
            singles: number(row, "rest_singles")?,
            // Comes with the other rows.
            totals: Workload::default(),
        })
    });
    let pressure: Option<i64> = row.get("mac_worst_pressure")?;
    let worst_pressure = pressure.map(|number| match number {
        1 => Ok(Pressure::Normal),
        2 => Ok(Pressure::Warning),
        4 => Ok(Pressure::Critical),
        _ => Err(damaged("unknown pressure")),
    });
    Ok(Summary {
        start: time("start")?,
        end: time("end")?,
        windows: number(row, "windows")?,
        steps: number(row, "steps")?,
        continuous_steps: number(row, "continuous_steps")?,
        longest_step_ns: number(row, "longest_step_ns")?,
        slow_scans: number(row, "slow_scans")?,
        missed: read_missed(row, "missed")?,
        interrupted_by: interrupted_by.transpose()?,
        workloads: HashMap::new(),
        names: HashMap::new(),
        other: None,
        unmeasured: None,
        rest: rest.transpose()?,
        mac: MacUse {
            samples: number(row, "mac_samples")?,
            start_awake_ns: known(row, "mac_start_awake_ns")?,
            end_awake_ns: known(row, "mac_end_awake_ns")?,
            longest_gap_ns: number(row, "mac_longest_gap_ns")?,
            cpu_ns: known(row, "mac_cpu_ns")?.unwrap_or(0),
            cpu_measured_ns: number(row, "mac_cpu_measured_ns")?,
            peak_cores: row.get("mac_peak_cores")?,
            swapped_in: known(row, "mac_swapped_in")?.unwrap_or(0),
            swapped_out: known(row, "mac_swapped_out")?.unwrap_or(0),
            compressed: known(row, "mac_compressed")?.unwrap_or(0),
            decompressed: known(row, "mac_decompressed")?.unwrap_or(0),
            memory_measured_ns: number(row, "mac_memory_measured_ns")?,
            worst_pressure: worst_pressure.transpose()?,
            pressure_samples: number(row, "mac_pressure_samples")?,
            swap_used: known(row, "mac_swap_used")?,
        },
        contention: ContentionUse {
            total: Contention {
                cpu_ns: known(row, "contention_cpu_ns")?.unwrap_or(0),
                runnable_ns: known(row, "contention_runnable_ns")?.unwrap_or(0),
                counted: number(row, "contention_counted")?,
                mostly_idle: number(row, "contention_mostly_idle")?,
                low_priority: number(row, "contention_low_priority")?,
                unavailable: number(row, "contention_unavailable")?,
                invalid: number(row, "contention_invalid")?,
                gone: number(row, "contention_gone")?,
            },
            measured_steps: number(row, "contention_steps")?,
            highest_slowdown: row.get("contention_highest_slowdown")?,
            judged_steps: number(row, "contention_judged_steps")?,
            contended_steps: number(row, "contention_contended_steps")?,
        },
        ledger: LedgerState {
            memory: read_ledger(row, "ledger_memory")?,
            cpu: read_ledger(row, "ledger_cpu")?,
        },
    })
}

/// Adds the workloads to a summary, and its other, unmeasured and rest rows.
fn read_rows(
    db: &Connection,
    tables: Tables,
    id: i64,
    summary: &mut Summary<SavedWorkload>,
) -> Result<(), StoreError> {
    let sql = format!(
        "SELECT used.*, kind, name, pid, started_at_us FROM {} AS used
         JOIN workloads ON workloads.id = workload WHERE summary = ?",
        tables.rows
    );
    let mut statement = db.prepare(&sql)?;
    let mut rows = statement.query([id])?;
    while let Some(row) = rows.next()? {
        let totals = read_workload(row)?;
        let kind: String = row.get("kind")?;
        let kind = match kind.as_str() {
            "session" => SavedKind::Session,
            "app" => SavedKind::App,
            "app folder" => SavedKind::AppFolder,
            "process" => SavedKind::Process,
            "system" => SavedKind::System,
            "other" => {
                summary.other = Some(totals);
                continue;
            }
            "unmeasured" => {
                summary.unmeasured = Some(totals);
                continue;
            }
            "rest" => {
                let rest = summary.rest.as_mut();
                rest.ok_or_else(|| damaged("a count is missing"))?.totals = totals;
                continue;
            }
            _ => return Err(damaged("unknown kind of workload")),
        };
        let pid: Option<i32> = row.get("pid")?;
        let started_at_us = known(row, "started_at_us")?;
        let process = pid
            .zip(started_at_us)
            .map(|(pid, started_at_us)| ProcessId { pid, started_at_us });
        let who = SavedWorkload {
            id: row.get("workload")?,
            kind,
            name: row.get("name")?,
            process,
        };
        summary.workloads.insert(who, totals);
    }
    Ok(())
}

fn read_workload(row: &Row) -> Result<Workload, StoreError> {
    Ok(Workload {
        windows: number(row, "windows")?,
        most_processes: number(row, "most_processes")?,
        unconfirmed_exits: number(row, "unconfirmed_exits")?,
        listed_scans: number(row, "listed_scans")?,
        listed_ns: number(row, "listed_ns")?,
        cpu: CpuUse {
            ns: known(row, "cpu_ns")?.unwrap_or(0),
            measured_ns: number(row, "cpu_measured_ns")?,
            peak_cores: row.get("cpu_peak_cores")?,
            readings: read_readings(row, "cpu")?,
        },
        memory: MemoryUse {
            sum: known(row, "memory_sum")?.unwrap_or(0),
            measured_scans: number(row, "memory_measured_scans")?,
            peak: known(row, "memory_peak")?,
            readings: read_readings(row, "memory")?,
        },
        found_cpu: FoundTotals {
            credited_ns: number(row, "credited_ns")?,
            credited_since_awake_ns: known(row, "credited_since_awake_ns")?,
            set_aside_ns: number(row, "set_aside_ns")?,
            unknown: number(row, "found_unknown")?,
        },
        steps: Vec::new(),
    })
}

fn read_readings(row: &Row, prefix: &str) -> Result<Readings, StoreError> {
    let mut bits: i64 = row.get(format!("{prefix}_sources").as_str())?;
    let mut sources = Vec::new();
    for &source in SOURCES {
        if bits & source_bit(source) != 0 {
            sources.push(source);
            bits &= !source_bit(source);
        }
    }
    if bits != 0 {
        return Err(damaged("unknown source"));
    }
    Ok(Readings {
        taken: number(row, &format!("{prefix}_taken"))?,
        expected: number(row, &format!("{prefix}_expected"))?,
        sources,
    })
}

fn read_missed(row: &Row, prefix: &str) -> Result<Missed, StoreError> {
    let first = read_time(row, &format!("{prefix}_first"))?;
    let last = read_time(row, &format!("{prefix}_last"))?;
    Ok(Missed {
        failed: number(row, &format!("{prefix}_failed"))?,
        skipped: number(row, &format!("{prefix}_skipped"))?,
        too_big: number(row, &format!("{prefix}_too_big"))?,
        times: first
            .zip(last)
            .map(|(first, last)| MissedTimes { first, last }),
    })
}

pub(super) fn read_time(row: &Row, prefix: &str) -> Result<Option<MissedTime>, StoreError> {
    let Some(awake_ns) = known(row, &format!("{prefix}_awake_ns"))? else {
        return Ok(None);
    };
    let wall: i64 = row.get(format!("{prefix}_wall_ns").as_str())?;
    let since_1970 = Duration::from_nanos(wall.unsigned_abs());
    let wall = if wall < 0 {
        SystemTime::UNIX_EPOCH - since_1970
    } else {
        SystemTime::UNIX_EPOCH + since_1970
    };
    Ok(Some(MissedTime {
        awake_ns,
        total_ns: number(row, &format!("{prefix}_total_ns"))?,
        wall,
    }))
}

pub(super) fn number<T: TryFrom<i64>>(row: &Row, name: &str) -> Result<T, StoreError> {
    known(row, name)?.ok_or_else(|| damaged("a number is missing"))
}

fn known<T: TryFrom<i64>>(row: &Row, name: &str) -> Result<Option<T>, StoreError> {
    let number: Option<i64> = row.get(name)?;
    let number = number.map(|number| T::try_from(number).map_err(|_| damaged("a wrong number")));
    number.transpose()
}

pub(super) fn damaged(what: &str) -> StoreError {
    StoreError::Damaged(what.to_string())
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::agents::agent_of;
    use crate::process::ProcessSample;
    use crate::sessions::Session;
    use crate::store::limits::Limits;
    use crate::store::tests::Place;
    use rusqlite::types::Value::{Integer, Null, Real, Text};
    use std::fs;

    pub(in crate::store) fn time(awake_ns: u64, boot: &str) -> Timestamp {
        Timestamp {
            awake_ns,
            total_ns: awake_ns + 7,
            wall: SystemTime::UNIX_EPOCH + Duration::from_nanos(awake_ns + 1_000),
            boot_id: Some(boot.to_string()),
        }
    }

    /// Nothing happened in it.
    fn empty(start: u64, boot: &str) -> Summary {
        Summary {
            start: time(start, boot),
            end: time(start + 10, boot),
            windows: 1,
            steps: 5,
            continuous_steps: 5,
            longest_step_ns: 2,
            slow_scans: 0,
            missed: Missed::default(),
            interrupted_by: None,
            workloads: HashMap::new(),
            names: HashMap::new(),
            other: None,
            unmeasured: None,
            rest: None,
            mac: MacUse::default(),
            contention: ContentionUse::default(),
            ledger: LedgerState::default(),
        }
    }

    /// With one row for each group.
    pub(in crate::store) fn with(start: u64, boot: &str, groups: &[Group]) -> Summary {
        let rows = (1..).zip(groups);
        Summary {
            workloads: rows.map(|(n, g)| (g.clone(), workload(100 * n))).collect(),
            ..empty(start, boot)
        }
    }

    /// Every number in it is different, starting with this one.
    fn workload(first: u32) -> Workload {
        let n = |more: u32| u64::from(first + more);
        Workload {
            windows: first,
            most_processes: first + 1,
            unconfirmed_exits: first + 2,
            listed_scans: first + 3,
            listed_ns: n(4),
            cpu: CpuUse {
                ns: n(5),
                measured_ns: n(6),
                peak_cores: Some(f64::from(first) + 7.5),
                readings: Readings {
                    taken: first + 8,
                    expected: first + 9,
                    sources: vec![Source::PidRusage],
                },
            },
            memory: MemoryUse {
                sum: n(10),
                measured_scans: first + 11,
                peak: Some(n(12)),
                readings: Readings {
                    taken: first + 13,
                    expected: first + 14,
                    sources: vec![Source::PidRusage, Source::Ledger],
                },
            },
            found_cpu: FoundTotals {
                credited_ns: n(15),
                credited_since_awake_ns: Some(n(16)),
                set_aside_ns: n(17),
                unknown: first + 18,
            },
            steps: Vec::new(),
        }
    }

    fn missed(first: u32) -> Missed {
        let time = |more: u32| MissedTime {
            awake_ns: u64::from(first + more),
            total_ns: u64::from(first + more + 1),
            wall: SystemTime::UNIX_EPOCH + Duration::from_nanos(u64::from(first + more + 2)),
        };
        Missed {
            failed: first,
            skipped: first + 1,
            too_big: first + 2,
            times: Some(MissedTimes {
                first: time(3),
                last: time(6),
            }),
        }
    }

    pub(in crate::store) fn id(pid: i32, started_at_us: u64) -> ProcessId {
        ProcessId { pid, started_at_us }
    }

    fn session(root: ProcessId, agent: &str) -> Group {
        let agent = agent_of(&ProcessSample {
            id: root,
            started_awake_ns: None,
            parent_pid: 1,
            user_id: 501,
            name: "test".to_string(),
            path: Some(format!("/opt/bin/{agent}")),
            zombie: false,
            footprint: None,
            cpu_ns: None,
            children_cpu_ns: None,
            scheduling: None,
        });
        let agent = agent.unwrap();
        Group::Session(Session { root, agent })
    }

    pub(in crate::store) fn app(bundle_id: &str) -> Group {
        Group::App(AppId::Bundle(bundle_id.into()))
    }

    pub(in crate::store) fn folder(path: &str) -> Group {
        Group::App(AppId::Folder(path.into()))
    }

    fn always() -> Range<SystemTime> {
        SystemTime::UNIX_EPOCH..SystemTime::UNIX_EPOCH + Duration::from_secs(1 << 32)
    }

    /// Who the only workload in each window is.
    fn who(store: &Store) -> Vec<SavedWorkload> {
        let windows = store.windows(always()).unwrap();
        let only = windows.into_iter().map(|window| {
            let [(who, _)] = window
                .workloads
                .into_iter()
                .collect::<Vec<_>>()
                .try_into()
                .unwrap();
            who
        });
        only.collect()
    }

    pub(in crate::store) fn count(store: &Store, table: &str) -> i64 {
        let sql = format!("SELECT count(*) FROM {table}");
        store.db.query_row(&sql, [], |row| row.get(0)).unwrap()
    }

    pub(in crate::store) fn counts(store: &Store) -> [i64; 6] {
        [
            "boots",
            "workloads",
            "windows",
            "window_rows",
            "minutes",
            "minute_rows",
        ]
        .map(|table| count(store, table))
    }

    /// Compares every column of the only row, in any order, with what we expect.
    fn check(store: &Store, sql: &str, expected: &[(&str, Value)]) {
        let mut statement = store.db.prepare(sql).unwrap();
        let mut columns: Vec<_> = statement.column_names().map(|c| c.to_string()).collect();
        let mut rows = statement.query([]).unwrap();
        let row = rows.next().unwrap().unwrap();
        for (name, value) in expected {
            assert_eq!(&row.get::<_, Value>(*name).unwrap(), value, "{name}");
            columns.retain(|column| column != name);
        }
        assert!(columns.is_empty(), "nothing checks {columns:?}");
        assert!(rows.next().unwrap().is_none());
    }

    /// Something in every field, and no number twice.
    fn full() -> Summary {
        let mut summary = with(1_000, "boot", &[app("com.build")]);
        summary.windows = 21;
        summary.steps = 22;
        summary.continuous_steps = 23;
        summary.longest_step_ns = 24;
        summary.slow_scans = 25;
        summary.missed = missed(30);
        summary.interrupted_by = Some(Interval {
            gap: Gap::Slept {
                awake_ns: 40,
                asleep_ns: 41,
            },
            missed: missed(50),
        });
        summary.other = Some(workload(200));
        summary.unmeasured = Some(workload(300));
        summary.rest = Some(Rest {
            sessions: 61,
            apps: 62,
            singles: 63,
            totals: workload(400),
        });
        summary.mac = MacUse {
            samples: 70,
            start_awake_ns: Some(71),
            end_awake_ns: Some(72),
            longest_gap_ns: 73,
            cpu_ns: 74,
            cpu_measured_ns: 75,
            peak_cores: Some(76.5),
            swapped_in: 77,
            swapped_out: 78,
            compressed: 79,
            decompressed: 80,
            memory_measured_ns: 81,
            worst_pressure: Some(Pressure::Critical),
            pressure_samples: 82,
            swap_used: Some(83),
        };
        summary.contention = ContentionUse {
            total: Contention {
                cpu_ns: 84,
                runnable_ns: 85,
                counted: 86,
                mostly_idle: 87,
                low_priority: 88,
                unavailable: 89,
                invalid: 90,
                gone: 91,
            },
            measured_steps: 92,
            highest_slowdown: Some(93.5),
            judged_steps: 94,
            contended_steps: 95,
        };
        summary.ledger = LedgerState {
            memory: LedgerCheck::Passed,
            cpu: LedgerCheck::Failed,
        };
        summary
    }

    #[test]
    fn every_field_has_its_own_column() {
        let place = Place::new("columns");
        let mut store = place.open().unwrap();
        // The minute starts at another time, so swapped tables show too.
        let mut minute = full();
        minute.start = time(500, "boot");
        store.save(&[full()], &[minute]).unwrap();
        assert_eq!(counts(&store), [1, 4, 1, 4, 1, 4]);

        for (summaries, rows, start) in [
            ("windows", "window_rows", 1_000),
            ("minutes", "minute_rows", 500),
        ] {
            let sql = format!("SELECT * FROM {summaries}");
            check(
                &store,
                &sql,
                &[
                    ("id", Integer(1)),
                    ("boot", Integer(1)),
                    ("start_awake_ns", Integer(start)),
                    ("start_total_ns", Integer(start + 7)),
                    ("start_wall_ns", Integer(start + 1_000)),
                    ("end_awake_ns", Integer(1_010)),
                    ("end_total_ns", Integer(1_017)),
                    ("end_wall_ns", Integer(2_010)),
                    ("windows", Integer(21)),
                    ("steps", Integer(22)),
                    ("continuous_steps", Integer(23)),
                    ("longest_step_ns", Integer(24)),
                    ("slow_scans", Integer(25)),
                    ("missed_failed", Integer(30)),
                    ("missed_skipped", Integer(31)),
                    ("missed_too_big", Integer(32)),
                    ("missed_first_awake_ns", Integer(33)),
                    ("missed_first_total_ns", Integer(34)),
                    ("missed_first_wall_ns", Integer(35)),
                    ("missed_last_awake_ns", Integer(36)),
                    ("missed_last_total_ns", Integer(37)),
                    ("missed_last_wall_ns", Integer(38)),
                    ("interrupted_by", Text("slept".to_string())),
                    ("interrupted_awake_ns", Integer(40)),
                    ("interrupted_asleep_ns", Integer(41)),
                    ("interrupted_failed", Integer(50)),
                    ("interrupted_skipped", Integer(51)),
                    ("interrupted_too_big", Integer(52)),
                    ("interrupted_first_awake_ns", Integer(53)),
                    ("interrupted_first_total_ns", Integer(54)),
                    ("interrupted_first_wall_ns", Integer(55)),
                    ("interrupted_last_awake_ns", Integer(56)),
                    ("interrupted_last_total_ns", Integer(57)),
                    ("interrupted_last_wall_ns", Integer(58)),
                    ("rest_sessions", Integer(61)),
                    ("rest_apps", Integer(62)),
                    ("rest_singles", Integer(63)),
                    ("mac_samples", Integer(70)),
                    ("mac_start_awake_ns", Integer(71)),
                    ("mac_end_awake_ns", Integer(72)),
                    ("mac_longest_gap_ns", Integer(73)),
                    ("mac_cpu_ns", Integer(74)),
                    ("mac_cpu_measured_ns", Integer(75)),
                    ("mac_peak_cores", Real(76.5)),
                    ("mac_swapped_in", Integer(77)),
                    ("mac_swapped_out", Integer(78)),
                    ("mac_compressed", Integer(79)),
                    ("mac_decompressed", Integer(80)),
                    ("mac_memory_measured_ns", Integer(81)),
                    ("mac_worst_pressure", Integer(4)),
                    ("mac_pressure_samples", Integer(82)),
                    ("mac_swap_used", Integer(83)),
                    ("contention_cpu_ns", Integer(84)),
                    ("contention_runnable_ns", Integer(85)),
                    ("contention_counted", Integer(86)),
                    ("contention_mostly_idle", Integer(87)),
                    ("contention_low_priority", Integer(88)),
                    ("contention_unavailable", Integer(89)),
                    ("contention_invalid", Integer(90)),
                    ("contention_gone", Integer(91)),
                    ("contention_steps", Integer(92)),
                    ("contention_highest_slowdown", Real(93.5)),
                    ("contention_judged_steps", Integer(94)),
                    ("contention_contended_steps", Integer(95)),
                    ("ledger_memory", Text("passed".to_string())),
                    ("ledger_cpu", Text("failed".to_string())),
                ],
            );
            for (kind, n) in [
                ("app", 100),
                ("other", 200),
                ("unmeasured", 300),
                ("rest", 400),
            ] {
                let sql = format!(
                    "SELECT {rows}.* FROM {rows} JOIN workloads ON workloads.id = workload
                     WHERE kind = '{kind}'"
                );
                let who = format!("SELECT id FROM workloads WHERE kind = '{kind}'");
                let who = store.db.query_row(&who, [], |row| row.get(0)).unwrap();
                check(
                    &store,
                    &sql,
                    &[
                        ("summary", Integer(1)),
                        ("workload", Integer(who)),
                        ("windows", Integer(n)),
                        ("most_processes", Integer(n + 1)),
                        ("unconfirmed_exits", Integer(n + 2)),
                        ("listed_scans", Integer(n + 3)),
                        ("listed_ns", Integer(n + 4)),
                        ("cpu_ns", Integer(n + 5)),
                        ("cpu_measured_ns", Integer(n + 6)),
                        ("cpu_peak_cores", Real(n as f64 + 7.5)),
                        ("cpu_taken", Integer(n + 8)),
                        ("cpu_expected", Integer(n + 9)),
                        // The real source's number is written out, because it can never change.
                        ("cpu_sources", Integer(1)),
                        ("memory_sum", Integer(n + 10)),
                        ("memory_measured_scans", Integer(n + 11)),
                        ("memory_peak", Integer(n + 12)),
                        ("memory_taken", Integer(n + 13)),
                        ("memory_expected", Integer(n + 14)),
                        ("memory_sources", Integer(3)),
                        ("credited_ns", Integer(n + 15)),
                        ("credited_since_awake_ns", Integer(n + 16)),
                        ("set_aside_ns", Integer(n + 17)),
                        ("found_unknown", Integer(n + 18)),
                    ],
                );
            }
        }
    }

    /// The same summary, with the names we expect to read back.
    fn as_saved(summary: &Summary, id: i64, kind: SavedKind, name: &str) -> Summary<SavedWorkload> {
        let who = SavedWorkload {
            id,
            kind,
            name: Some(name.to_string()),
            process: None,
        };
        let summary = summary.clone();
        let rows = summary.workloads.into_values();
        Summary {
            start: summary.start,
            end: summary.end,
            windows: summary.windows,
            steps: summary.steps,
            continuous_steps: summary.continuous_steps,
            longest_step_ns: summary.longest_step_ns,
            slow_scans: summary.slow_scans,
            missed: summary.missed,
            interrupted_by: summary.interrupted_by,
            workloads: rows.map(|row| (who.clone(), row)).collect(),
            names: HashMap::new(),
            other: summary.other,
            unmeasured: summary.unmeasured,
            rest: summary.rest,
            mac: summary.mac,
            contention: summary.contention,
            ledger: summary.ledger,
        }
    }

    #[test]
    fn reads_back_what_was_saved() {
        let place = Place::new("read");
        let mut store = place.open_with(Limits {
            windows: 6,
            ..Limits::REAL
        });
        let mut saved = vec![full(), empty(2_000, "boot")];
        // A clock that's set wrong can be before 1970.
        saved[1].end.wall = SystemTime::UNIX_EPOCH - Duration::from_nanos(5);
        saved[1]
            .workloads
            .insert(app("com.build"), Workload::default());
        for (start, gap) in (3_000..).step_by(100).zip([
            Gap::Awake { awake_ns: 9 },
            Gap::Restarted,
            Gap::UnknownBoot,
            Gap::Invalid,
        ]) {
            let mut summary = with(start, "boot", &[app("com.build")]);
            let missed = Missed::default();
            summary.interrupted_by = Some(Interval { gap, missed });
            saved.push(summary);
        }
        for (summary, pressure) in saved[2..]
            .iter_mut()
            .zip([Pressure::Normal, Pressure::Warning])
        {
            summary.mac.worst_pressure = Some(pressure);
        }
        // The last ones take the places of these, so the ids are out of order. That shows if
        // reading sorts them.
        let older = [0, 10, 20].map(|start| empty(start, "boot"));
        store.save(&older, &[]).unwrap();
        store.save(&saved[..3], &saved[..1]).unwrap();
        store.save(&saved[3..], &[]).unwrap();
        let first = "SELECT start_awake_ns FROM windows WHERE id = 1";
        let first: i64 = store.db.query_row(first, [], |row| row.get(0)).unwrap();
        assert_eq!(first, 3_100);
        store.close().unwrap();

        let store = place.open().unwrap();
        let long_ago = SystemTime::UNIX_EPOCH - Duration::from_secs(1);
        let found = store.windows(long_ago..always().end).unwrap();
        let expected = saved
            .iter()
            .map(|s| as_saved(s, 1, SavedKind::App, "com.build"));
        assert_eq!(found, expected.collect::<Vec<_>>());
        assert_eq!(store.minutes(always()).unwrap(), found[..1]);

        // The start counts and the end doesn't.
        let end = |index: usize| saved[index].end.wall;
        assert_eq!(store.windows(end(2)..end(4)).unwrap(), found[2..4]);
    }

    #[test]
    fn unmeasured_is_null_and_not_zero() {
        let place = Place::new("null");
        let mut store = place.open().unwrap();
        let mut idle = empty(20, "boot");
        idle.workloads.insert(Group::System, Workload::default());
        store.save(&[idle.clone()], &[]).unwrap();
        // Measured this time, and it really was zero.
        idle.start = time(30, "boot");
        idle.end = time(40, "boot");
        idle.mac.cpu_measured_ns = 5;
        idle.mac.memory_measured_ns = 5;
        let row = idle.workloads.get_mut(&Group::System).unwrap();
        row.cpu.measured_ns = 5;
        row.memory.measured_scans = 1;
        store.save(&[idle], &[]).unwrap();

        let sql = "SELECT cpu_ns, memory_sum, mac_cpu_ns, mac_swapped_in, mac_swapped_out,
            mac_compressed, mac_decompressed, cpu_peak_cores, memory_peak, credited_since_awake_ns,
            mac_peak_cores, mac_worst_pressure, mac_swap_used, mac_start_awake_ns,
            interrupted_by, interrupted_failed, rest_apps, missed_first_awake_ns
            FROM window_rows JOIN windows ON windows.id = summary ORDER BY start_awake_ns";
        let mut statement = store.db.prepare(sql).unwrap();
        let columns = statement.column_count();
        let rows = statement.query_map([], |row| {
            (0..columns)
                .map(|i| row.get::<_, Value>(i))
                .collect::<Result<Vec<_>, _>>()
        });
        let rows: Vec<_> = rows.unwrap().map(Result::unwrap).collect();
        assert_eq!(rows[0], vec![Null; columns]);
        assert_eq!(rows[1][..7], vec![Integer(0); 7]);
        assert_eq!(rows[1][7..], vec![Null; columns - 7]);
    }

    #[test]
    fn unrelated_workloads_stay_apart() {
        let place = Place::new("apart");
        let mut store = place.open().unwrap();
        let root = id(50, 9);
        let all = [
            ("this boot", Group::Single(root)),
            // The PID was reused.
            ("this boot", Group::Single(id(50, 10))),
            ("this boot", Group::Single(id(51, 9))),
            ("this boot", session(root, "claude")),
            ("this boot", session(root, "codex")),
            ("this boot", session(id(50, 10), "claude")),
            ("this boot", app("com.thing")),
            ("this boot", app("Thing.app")),
            ("this boot", folder("/Users/me/one/Thing.app")),
            ("this boot", folder("/Users/me/two/Thing.app")),
            ("this boot", Group::System),
            // The same numbers after a restart.
            ("next boot", Group::Single(root)),
            ("next boot", session(root, "claude")),
        ];
        let windows: Vec<_> = (0..)
            .step_by(10)
            .zip(&all)
            .map(|(start, (boot, group))| with(start, boot, std::slice::from_ref(group)))
            .collect();
        for window in windows {
            store.save(&[window], &[]).unwrap();
        }
        assert_eq!(count(&store, "workloads"), all.len() as i64);

        // The ones from the first boot again, now all together. Windows of the next boot are
        // already there, but no minutes are, so this isn't too late.
        let groups: Vec<_> = all[..11].iter().map(|(_, group)| group.clone()).collect();
        store.save(&[], &[with(0, "this boot", &groups)]).unwrap();
        assert_eq!(count(&store, "workloads"), all.len() as i64);
        assert_eq!(count(&store, "minute_rows"), groups.len() as i64);
    }

    #[test]
    fn workloads_are_recognised_after_a_restart() {
        let place = Place::new("again");
        let groups = [
            session(id(50, 9), "codex"),
            Group::Single(id(60, 9)),
            app("com.thing"),
            Group::System,
            folder("/Users/me/Thing.app"),
        ];
        for start in (0..100).step_by(50) {
            let mut store = place.open().unwrap();
            for (turn, group) in (0..).zip(&groups) {
                let mut window = with(start + turn * 10, "boot", std::slice::from_ref(group));
                let name = SafeName::new("node").unwrap();
                window.names.insert(id(60, 9), name);
                store.save(&[window], &[]).unwrap();
            }
            store.close().unwrap();
        }
        let found = who(&place.open().unwrap());
        let (before, after) = found.split_at(groups.len());
        assert_eq!(before[..4], after[..4]);

        let expected = [
            (SavedKind::Session, Some("codex"), Some(id(50, 9))),
            (SavedKind::Process, Some("node"), Some(id(60, 9))),
            (SavedKind::App, Some("com.thing"), None),
            (SavedKind::System, None, None),
            (SavedKind::AppFolder, Some("Thing.app"), None),
        ];
        for (who, expected) in after.iter().zip(expected) {
            assert_eq!((who.kind, who.name.as_deref(), who.process), expected);
        }
        // Nothing on disk says that this is the same app, so we don't claim it.
        assert_ne!(before[4].id, after[4].id);
        assert_eq!(before[4].name, after[4].name);
    }

    #[test]
    fn processes_keep_their_newest_known_name() {
        let place = Place::new("names");
        let mut store = place.open().unwrap();
        for (start, name, expected) in [
            (0, None, None),
            (10, Some("sh"), Some("sh")),
            (20, Some("node"), Some("node")),
            (30, None, Some("node")),
        ] {
            let mut window = with(start, "boot", &[Group::Single(id(60, 9))]);
            let name = name.and_then(SafeName::new);
            window.names.extend(name.map(|name| (id(60, 9), name)));
            store.save(&[window], &[]).unwrap();
            assert_eq!(who(&store).last().unwrap().name.as_deref(), expected);
        }
        assert_eq!(count(&store, "workloads"), 1);
    }

    #[test]
    fn no_path_reaches_any_of_the_files() {
        let place = Place::new("private-text");
        let mut store = place.open().unwrap();
        let private = "SecretClient";
        let mut window = with(
            0,
            "boot",
            &[
                folder("/Users/me/SecretClient/Visible.app"),
                folder("/Users/SecretClient"),
                folder("/Users/me/SecretClient/"),
                // Someone could put anything in there.
                app("../SecretClient/x"),
                app(&"SecretClient".repeat(100)),
                app("SecretClient\n"),
                Group::Single(id(60, 9)),
            ],
        );
        window.workloads.remove(&folder("/Users/SecretClient"));
        store.save(&[window.clone()], &[window.clone()]).unwrap();
        // A failed save leaves its rows out of the files too.
        window.start = time(10, "boot");
        window.end = time(20, "boot");
        window
            .workloads
            .insert(folder("/x/SecretClient/Other.app"), Workload::default());
        let mut too_big = Workload::default();
        too_big.found_cpu.set_aside_ns = u64::MAX;
        window.unmeasured = Some(too_big);
        let error = store.save(&[window], &[]).unwrap_err();
        assert!(matches!(error, StoreError::NotSavable(_)), "{error:?}");
        let bad_boot = empty(20, "/SecretClient");
        store.save(&[bad_boot], &[]).unwrap_err();

        let has =
            |bytes: &[u8], text: &str| bytes.windows(text.len()).any(|b| b == text.as_bytes());
        // While it's open, everything is still in the WAL.
        for (suffix, visible) in [("-wal", true), ("-shm", false), ("", false)] {
            let bytes = fs::read(place.extra(suffix)).unwrap();
            assert!(!bytes.is_empty());
            assert_eq!(has(&bytes, "Visible.app"), visible, "{suffix}");
            assert!(!has(&bytes, private) && !has(&bytes, "/Users"), "{suffix}");
        }
        store.close().unwrap();
        let files = place.files();
        assert_eq!(files.keys().collect::<Vec<_>>(), [&place.path()]);
        for (_, bytes) in files.values() {
            assert!(has(bytes, "Visible.app"));
            assert!(!has(bytes, private) && !has(bytes, "/Users"));
        }
    }

    #[test]
    fn saving_again_changes_nothing() {
        let place = Place::new("twice");
        let mut store = place.open().unwrap();
        let groups = [app("com.thing"), folder("/Users/me/Thing.app")];
        let batch = [with(0, "boot", &groups), with(10, "boot", &groups)];
        store.save(&batch[..1], &batch[..1]).unwrap();
        // One it already has and a new one, more than once.
        for _ in 0..3 {
            store.save(&batch, &batch[..1]).unwrap();
        }
        assert_eq!(counts(&store), [1, 2, 2, 4, 1, 2]);
        store.close().unwrap();
        // And after a restart, when it no longer knows the folder.
        let mut store = place.open().unwrap();
        store.save(&batch, &batch[..1]).unwrap();
        assert_eq!(counts(&store), [1, 2, 2, 4, 1, 2]);

        // The same start in another boot is another window.
        store
            .save(&[with(0, "next boot", &groups[..1])], &[])
            .unwrap();
        assert_eq!(counts(&store), [2, 2, 3, 5, 1, 2]);

        // `save` looks for repeats itself, but the database wouldn't take one either.
        let repeat = "UPDATE windows SET start_awake_ns = 0 WHERE start_awake_ns = 10";
        assert!(store.db.execute(repeat, []).is_err());

        // This one isn't the same window, so it can't be skipped.
        for (end, steps) in [(15, 5), (5, 5), (10, 6), (10, 4)] {
            let mut other = batch[0].clone();
            other.end = time(end, "boot");
            other.steps = steps;
            let error = store.save(&[other], &[]).unwrap_err();
            assert!(matches!(error, StoreError::NotSavable(_)), "{error:?}");
        }
        assert_eq!(counts(&store), [2, 2, 3, 5, 1, 2]);
    }

    #[test]
    fn a_full_disk_leaves_nothing_half_saved() {
        let place = Place::new("full");
        let mut store = place.open().unwrap();
        let groups: Vec<_> = (0..150)
            .map(|n| folder(&format!("/Users/me/{n}.app")))
            .collect();
        store.save(&[with(0, "boot", &groups[..5])], &[]).unwrap();
        let before = counts(&store);
        let seen = store.windows(always()).unwrap();

        // It runs out of room at a different place each time.
        let pages = |store: &Store| -> i64 {
            store
                .db
                .pragma_query_value(None, "page_count", |row| row.get(0))
                .unwrap()
        };
        let batch: Vec<_> = (1..7).map(|n| with(n * 10, "next boot", &groups)).collect();
        let mut failures = 0;
        for room in 0.. {
            let limit = pages(&store) + room;
            store
                .db
                .pragma_update_and_check(None, "max_page_count", limit, |_| Ok(()))
                .unwrap();
            match store.save(&batch, &batch[..1]) {
                Ok(()) => break,
                Err(StoreError::Sqlite(error)) => {
                    assert_eq!(
                        error.sqlite_error_code(),
                        Some(rusqlite::ErrorCode::DiskFull)
                    );
                }
                Err(error) => panic!("{error:?}"),
            }
            failures += 1;
            assert_eq!(counts(&store), before);
            assert_eq!(store.windows(always()).unwrap(), seen);
        }
        assert!(failures > 10, "only {failures}");
        // The last try worked, even though the ones before had made up new workloads.
        assert_eq!(counts(&store), [2, 150, 7, 905, 1, 150]);
    }

    #[test]
    fn refuses_what_it_cannot_store() {
        let place = Place::new("refuse");
        let mut store = place.open().unwrap();
        let good = with(0, "boot", &[Group::System]);
        let mut bad = Vec::new();
        let mut add = |change: &dyn Fn(&mut Summary)| {
            let mut summary = with(10, "boot", &[Group::System]);
            change(&mut summary);
            bad.push(summary);
        };
        let row = |s: &mut Summary| s.workloads.remove(&Group::System).unwrap();
        add(&|s| s.end.awake_ns = 1 << 63);
        add(&|s| s.mac.swap_used = Some(u64::MAX));
        add(&|s| s.end.wall += Duration::from_secs(300 * 365 * 86_400));
        add(&|s| s.mac.peak_cores = Some(f64::NAN));
        add(&|s| {
            let mut workload = row(s);
            workload.cpu.peak_cores = Some(f64::INFINITY);
            s.other = Some(workload);
        });
        add(&|s| {
            let mut workload = row(s);
            workload.found_cpu.set_aside_ns = u64::MAX;
            s.unmeasured = Some(workload);
        });
        add(&|s| s.start.boot_id = None);
        add(&|s| s.end.boot_id = Some("next boot".to_string()));
        for bad in bad {
            // The good one is in the same save, so it isn't kept either.
            let error = store.save(&[good.clone(), bad], &[]).unwrap_err();
            assert!(matches!(error, StoreError::NotSavable(_)), "{error:?}");
            assert_eq!(counts(&store), [0; 6]);
        }

        // The biggest number there's room for.
        let mut biggest = good;
        biggest.mac.swap_used = Some(i64::MAX as u64);
        store.save(&[biggest], &[]).unwrap();
        let swap_used = store.windows(always()).unwrap()[0].mac.swap_used;
        assert_eq!(swap_used, Some(i64::MAX as u64));
    }

    #[test]
    fn does_not_guess_when_it_reads_something_unknown() {
        let place = Place::new("unknown");
        let mut store = place.open().unwrap();
        store
            .save(&[with(0, "boot", &[Group::System])], &[])
            .unwrap();
        // 4 isn't a source yet. A newer version could have saved it together with ours.
        for change in [
            "UPDATE window_rows SET cpu_sources = 5",
            "UPDATE window_rows SET cpu_sources = 1, windows = -1",
            "UPDATE window_rows SET windows = 1, memory_taken = 1 << 40",
        ] {
            store.db.execute_batch(change).unwrap();
            let error = store.windows(always()).unwrap_err();
            assert!(matches!(error, StoreError::Damaged(_)), "{error:?}");
        }
    }
}
