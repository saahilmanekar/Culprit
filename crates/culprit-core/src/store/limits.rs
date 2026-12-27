use super::summaries::{MINUTES, Tables, WINDOWS};
use super::{Store, StoreError, with_suffix};
use rusqlite::{Connection, TransactionBehavior};
use std::collections::HashSet;
use std::{fs, io};

/// How much the database can hold. All sizes are in bytes.
#[derive(Debug, Clone, Copy)]
pub(super) struct Limits {
    // These are counts, not lengths of time. They come close to 24 hours and 30 days of collected
    // history, but short windows cover less, and time asleep or not running isn't in there.
    pub windows: i64,
    pub minutes: i64,
    /// Also a count.
    pub gaps: i64,
    /// The part of the main file that holds data. Over this, a save removes the oldest summaries.
    pub occupied: i64,
    /// The whole main file, with the free space inside it. Deleting never makes it smaller.
    /// SQLite undoes a save that needs more.
    pub allocated: i64,
    /// SQLite's two extra files, before a save. The biggest one added about 10 MB more.
    pub extra: u64,
}

impl Limits {
    /// All three files together should stay under 200 MB.
    pub const REAL: Self = Self {
        windows: 8_640,
        minutes: 43_200,
        gaps: 10_000,
        occupied: 170_000_000,
        allocated: 180_000_000,
        extra: 8_000_000,
    };

    fn kept(&self, tables: Tables) -> i64 {
        if tables == WINDOWS {
            self.windows
        } else {
            self.minutes
        }
    }
}

/// Keeps one save from writing too much if a lot has to go. The rest goes with later saves.
///
/// With too few, big new summaries would need more room than the small old ones leave behind.
/// The file would fill up, and then every save would fail.
const MOST_REMOVED: u32 = 500;
/// For one step of a cleanup.
const MOST_UNUSED_REMOVED: u32 = 10_000;

struct Oldest {
    tables: Tables,
    id: i64,
    boot: i64,
    start_awake_ns: i64,
}

/// Removes old summaries during one save.
pub(super) struct Remover<'a> {
    pub db: &'a Connection,
    pub limits: Limits,
    pub removed: u32,
}

impl Remover<'_> {
    /// Makes room for a new summary. Returns the id of one that was removed from the same table,
    /// if any. Using it again puts the new rows where the old ones were, which writes much less.
    pub fn make_room(&mut self, tables: Tables) -> Result<Option<i64>, StoreError> {
        let mut freed = None;
        loop {
            let too_many = self.count(tables)? >= self.limits.kept(tables);
            let oldest = if too_many {
                self.oldest(tables)?
            } else if occupied(self.db)? > self.limits.occupied {
                let both = [self.oldest(WINDOWS)?, self.oldest(MINUTES)?];
                let both = both.into_iter().flatten();
                both.min_by_key(|oldest| (oldest.boot, oldest.start_awake_ns))
            } else {
                None
            };
            // A new one can always replace an old one, or the count would keep growing.
            let replaces = too_many && freed.is_none();
            let Some(oldest) = oldest.filter(|_| replaces || self.removed < MOST_REMOVED) else {
                return Ok(freed);
            };
            self.remove(&oldest)?;
            if oldest.tables == tables {
                freed = Some(oldest.id);
            }
        }
    }

    fn count(&self, tables: Tables) -> Result<i64, StoreError> {
        let count = format!("SELECT count(*) FROM {}", tables.summaries);
        Ok(self.db.query_row(&count, [], |row| row.get(0))?)
    }

    /// `None` if only the newest is left. That one always stays, because it shows which
    /// summaries are too old to save.
    fn oldest(&self, tables: Tables) -> Result<Option<Oldest>, StoreError> {
        let sql = format!(
            "SELECT id, boot, start_awake_ns FROM {} ORDER BY boot, start_awake_ns LIMIT 2",
            tables.summaries
        );
        let mut statement = self.db.prepare(&sql)?;
        let first_two = statement.query_map([], |row| {
            Ok(Oldest {
                tables,
                id: row.get(0)?,
                boot: row.get(1)?,
                start_awake_ns: row.get(2)?,
            })
        })?;
        let mut first_two = first_two.collect::<Result<Vec<_>, _>>()?;
        Ok((first_two.len() == 2).then(|| first_two.remove(0)))
    }

    fn remove(&mut self, oldest: &Oldest) -> Result<(), StoreError> {
        let Tables { summaries, rows } = oldest.tables;
        let rows = format!("DELETE FROM {rows} WHERE summary = ?");
        self.db.execute(&rows, [oldest.id])?;
        let summary = format!("DELETE FROM {summaries} WHERE id = ?");
        self.db.execute(&summary, [oldest.id])?;
        self.removed += 1;
        Ok(())
    }
}

/// Without the free space that deleting left inside the file.
fn occupied(db: &Connection) -> Result<i64, StoreError> {
    let occupied = "SELECT (page_count - freelist_count) * page_size
        FROM pragma_page_count, pragma_freelist_count, pragma_page_size";
    Ok(db.query_row(occupied, [], |row| row.get(0))?)
}

pub(super) fn limit_file(db: &Connection, allocated: i64) -> Result<(), StoreError> {
    let page_size: i64 = db.pragma_query_value(None, "page_size", |row| row.get(0))?;
    // SQLite answers with the new limit, which can't be less than the file already has.
    db.pragma_update_and_check(None, "max_page_count", allocated / page_size, |_| Ok(()))?;
    Ok(())
}

/// SQLite ignores this during a transaction, so it has to be checked.
pub(super) fn set_foreign_keys(db: &Connection, on: bool) -> Result<(), StoreError> {
    db.pragma_update(None, "foreign_keys", on)?;
    let really_on: bool = db.pragma_query_value(None, "foreign_keys", |row| row.get(0))?;
    if really_on != on {
        return Err(io::Error::other("SQLite didn't change the foreign keys setting").into());
    }
    Ok(())
}

impl Store {
    /// Another program that keeps reading stops SQLite from emptying the WAL, and then it only
    /// grows. This has to be checked before writing anything.
    pub(super) fn check_extra_files(&self, most: u64) -> Result<(), StoreError> {
        if self.extra_size()? <= most {
            return Ok(());
        }
        // Its answer isn't needed, because the size shows if it worked.
        self.db
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))?;
        if self.extra_size()? > most {
            return Err(StoreError::Full);
        }
        Ok(())
    }

    fn extra_size(&self) -> io::Result<u64> {
        let mut size = 0;
        for suffix in ["-wal", "-shm"] {
            size += match fs::metadata(with_suffix(&self.path, suffix)) {
                Ok(file) => file.len(),
                Err(error) if error.kind() == io::ErrorKind::NotFound => 0,
                Err(error) => return Err(error),
            };
        }
        Ok(size)
    }

    /// Removes workloads and boots that nothing uses any more, one step at a time. Returns
    /// whether there's more, so saves can go in between. Nothing limits how long a step takes,
    /// so never call this on the thread that takes samples.
    ///
    /// With foreign keys on, SQLite would search all rows again for every workload it deletes.
    /// So they're off for this, and all references are checked before anything is final.
    pub fn remove_unused(&mut self) -> Result<bool, StoreError> {
        let off = set_foreign_keys(&self.db, false);
        let removed = off.and_then(|()| self.remove_some_unused());
        // Whatever happened. `save` checks it again, so it never works without them.
        let on = set_foreign_keys(&self.db, true);
        removed.and_then(|more| on.map(|()| more))
    }

    fn remove_some_unused(&mut self) -> Result<bool, StoreError> {
        // Each step can write more than a save does.
        self.check_extra_files(self.limits.extra / 2)?;
        let db = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let removed: HashSet<i64> = db
            .prepare(
                "DELETE FROM workloads WHERE id IN (
                        SELECT id FROM workloads WHERE id NOT IN (
                            SELECT workload FROM window_rows UNION ALL
                            SELECT workload FROM minute_rows
                        ) LIMIT ?
                    ) RETURNING id",
            )?
            .query_map([MOST_UNUSED_REMOVED], |row| row.get(0))?
            .collect::<Result<_, _>>()?;
        db.execute(
            "DELETE FROM boots WHERE id NOT IN (
                    SELECT boot FROM windows UNION ALL
                    SELECT boot FROM minutes UNION ALL
                    SELECT boot FROM workloads WHERE boot IS NOT NULL UNION ALL
                    SELECT start_boot FROM gaps WHERE start_boot IS NOT NULL UNION ALL
                    SELECT end_boot FROM gaps WHERE end_boot IS NOT NULL
                )",
            [],
        )?;
        if db.prepare("PRAGMA foreign_key_check")?.exists([])? {
            return Err(StoreError::Damaged("something in use is missing".into()));
        }
        db.commit()?;
        // SQLite can give their numbers to other workloads now.
        self.app_folders.retain(|_, id| !removed.contains(id));
        Ok(removed.len() == MOST_UNUSED_REMOVED as usize)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::groups::Group;
    use crate::store::summaries::SavedWorkload;
    use crate::store::summaries::tests::{app, count, counts, folder, id, with};
    use crate::store::tests::Place;
    use crate::summaries::Summary;
    use rusqlite::ErrorCode;
    use std::collections::BTreeSet;
    use std::ops::Range;
    use std::time::{Duration, SystemTime};

    const SMALL: Limits = Limits {
        windows: 5,
        minutes: 3,
        ..Limits::REAL
    };

    /// 10 ns long, like all of these. The number is in one of its rows too.
    fn window(start: u64, boot: &str) -> Summary {
        let mut window = with(start, boot, &[app("com.thing"), Group::System]);
        window.workloads.get_mut(&Group::System).unwrap().listed_ns = start;
        window
    }

    /// With this many new processes.
    fn busy(start: u64, processes: u64) -> Summary {
        let new = (0..processes).map(|n| Group::Single(id(n as i32 + 1, start)));
        with(start, "boot", &new.collect::<Vec<_>>())
    }

    /// Even if the clock was set wrong.
    fn always() -> Range<SystemTime> {
        let century = Duration::from_secs(100 * 365 * 86_400);
        SystemTime::UNIX_EPOCH - century..SystemTime::UNIX_EPOCH + century
    }

    /// The boot and start of each one, with the number in its row, which has to match.
    fn starts<'a>(summaries: impl IntoIterator<Item = &'a Summary<SavedWorkload>>) -> Vec<String> {
        let starts = summaries.into_iter().map(|summary| {
            assert_eq!(summary.workloads.len(), 2);
            let mut rows = summary.workloads.iter();
            let system = rows.find(|(who, _)| who.name.is_none()).unwrap().1;
            assert_eq!(system.listed_ns, summary.start.awake_ns);
            name(&summary.start)
        });
        starts.collect()
    }

    fn name(start: &crate::clock::Timestamp) -> String {
        format!("{} {}", start.boot_id.as_deref().unwrap(), start.awake_ns)
    }

    fn windows(store: &Store) -> Vec<String> {
        starts(&store.windows(always()).unwrap())
    }

    fn minutes(store: &Store) -> Vec<String> {
        starts(&store.minutes(always()).unwrap())
    }

    fn numbers(store: &Store, sql: &str) -> Vec<i64> {
        let mut statement = store.db.prepare(sql).unwrap();
        let rows = statement.query_map([], |row| row.get(0)).unwrap();
        rows.map(Result::unwrap).collect()
    }

    type Saved = Vec<Summary<SavedWorkload>>;

    /// Everything a reader can see, and how many rows there are of everything.
    fn contents(store: &Store) -> ([i64; 6], Saved, Saved) {
        let windows = store.windows(always()).unwrap();
        let minutes = store.minutes(always()).unwrap();
        (counts(store), windows, minutes)
    }

    fn total_size(store: &Store) -> u64 {
        fs::metadata(&store.path).unwrap().len() + store.extra_size().unwrap()
    }

    fn is_disk_full(error: &StoreError) -> bool {
        matches!(error, StoreError::Sqlite(error)
            if error.sqlite_error_code() == Some(ErrorCode::DiskFull))
    }

    fn foreign_keys_work(store: &Store) -> bool {
        let broken = "INSERT INTO workloads (kind, boot, pid, started_at_us)
            VALUES ('process', 999, 1, 1)";
        store.db.execute(broken, []).is_err()
    }

    #[test]
    fn new_summaries_take_the_place_of_the_oldest() {
        let place = Place::new("replace");
        let mut store = place.open_with(SMALL);
        let all: Vec<_> = (0..23).map(|n| window(n * 10, "boot")).collect();
        let names: Vec<_> = all.iter().map(|window| name(&window.start)).collect();
        for n in 1..=all.len() {
            store.save(&all[n - 1..n], &all[n - 1..n]).unwrap();
            assert_eq!(windows(&store), names[n.saturating_sub(5)..n]);
            assert_eq!(minutes(&store), names[n.saturating_sub(3)..n]);
        }
        // Nothing is left of the others, and their places were used again.
        assert_eq!(counts(&store), [1, 2, 5, 10, 3, 6]);
        let ids = numbers(&store, "SELECT id FROM windows ORDER BY id");
        assert_eq!(ids, [1, 2, 3, 4, 5]);
        let ids = numbers(&store, "SELECT id FROM minutes ORDER BY id");
        assert_eq!(ids, [1, 2, 3]);
    }

    #[test]
    fn the_order_survives_restarts_and_wrong_clocks() {
        let place = Place::new("order");
        // The awake clock starts again with each boot, and the names aren't in order.
        let all = [
            ("m", 500, 0),
            ("m", 510, 90_000),
            // The date was set back, then far ahead.
            ("m", 520, -500_000),
            ("m", 530, 900_000),
            ("z", 5, 100),
            ("z", 15, 50),
            ("a", 0, 40),
            ("a", 10, -900_000),
            ("a", 400, 60),
            ("k", 3, 0),
        ];
        let mut names = Vec::new();
        for (start, boot, wall) in all.map(|(boot, start, wall)| (start, boot, wall)) {
            let mut window = window(start, boot);
            for time in [&mut window.start, &mut window.end] {
                let shift = Duration::from_secs(i64::unsigned_abs(wall));
                time.wall = if wall < 0 {
                    time.wall - shift
                } else {
                    time.wall + shift
                };
            }
            names.push(name(&window.start));
            let mut store = place.open_with(SMALL);
            store.save(&[window.clone()], &[window]).unwrap();
            assert_eq!(windows(&store), names[names.len().saturating_sub(5)..]);
            assert_eq!(minutes(&store), names[names.len().saturating_sub(3)..]);
            store.close().unwrap();
        }
    }

    #[test]
    fn a_full_disk_never_loses_the_old_summary() {
        let place = Place::new("full-replace");
        let mut store = place.open_with(SMALL);
        let old: Vec<_> = (0..5).map(|n| busy(n * 10, 3)).collect();
        store.save(&old, &old[..2]).unwrap();
        store.save(&[], &old[2..3]).unwrap();
        let before = contents(&store);

        // The new ones are bigger, and it runs out of room at a different place each time.
        let new: Vec<_> = (5..8).map(|n| busy(n * 10, 150)).collect();
        let mut failures = 0;
        loop {
            let pages = numbers(&store, "PRAGMA page_count")[0];
            limit_file(&store.db, (pages + failures) * 4096).unwrap();
            let Err(error) = store.save(&new, &new[..2]) else {
                break;
            };
            assert!(is_disk_full(&error), "{error:?}");
            assert!(contents(&store) == before);
            failures += 1;
        }
        assert!(failures > 10, "only {failures}");

        assert_eq!(counts(&store)[2..], [5, 2 * 3 + 3 * 150, 3, 3 + 2 * 150]);
        let after = contents(&store);
        store.save(&new, &new[..2]).unwrap();
        assert!(contents(&store) == after);
    }

    #[test]
    fn windows_and_minutes_have_their_own_count() {
        let place = Place::new("own-count");
        let mut store = place.open_with(SMALL);
        // The minutes are older than all windows that follow, and still stay.
        let first = [0, 10, 20].map(|start| window(start, "boot"));
        for minute in &first {
            store.save(&[], std::slice::from_ref(minute)).unwrap();
        }
        for n in 3..20 {
            store.save(&[window(n * 10, "boot")], &[]).unwrap();
        }
        assert_eq!(minutes(&store), ["boot 0", "boot 10", "boot 20"]);
        let before = windows(&store);
        assert_eq!(before.len(), 5);
        for n in 20..30 {
            store.save(&[], &[window(n * 10, "boot")]).unwrap();
        }
        assert_eq!(windows(&store), before);
        assert_eq!(minutes(&store), ["boot 270", "boot 280", "boot 290"]);
    }

    #[test]
    fn heavy_churn_stays_under_the_size_limit() {
        let limits = Limits {
            occupied: 3_000_000,
            allocated: 3_400_000,
            extra: 1_000_000,
            ..Limits::REAL
        };
        let place = Place::new("churn");
        let mut store = place.open_with(limits);
        let starts = |store: &Store, table: &str| {
            numbers(store, &format!("SELECT start_awake_ns FROM {table}"))
                .into_iter()
                .collect::<BTreeSet<_>>()
        };
        let mut saved = [BTreeSet::new(), BTreeSet::new()];
        let mut gone = [0, 0];
        for minute in 0..120u64 {
            // Small ones at first. The big ones after them each need the room of many.
            let processes = if minute < 60 { 5 } else { 150 };
            let start = minute * 60;
            let new: Vec<_> = (0..6).map(|n| busy(start + n * 10, processes)).collect();
            store.save(&new, &[busy(start, 2 * processes)]).unwrap();
            saved[0].extend((0..6).map(|n| (start + n * 10) as i64));
            saved[1].insert(start as i64);
            if minute % 20 == 19 {
                store.remove_unused().unwrap();
            }

            assert!(occupied(&store.db).unwrap() <= limits.occupied + 200_000);
            let main = fs::metadata(&store.path).unwrap().len();
            assert!(main <= limits.allocated as u64);
            let extra = store.extra_size().unwrap();
            // One save adds about 1 MB. Rows are saved in a random order, so it's never exactly
            // the same. Without the limit, SQLite only empties the WAL after 4 MB.
            assert!(extra <= limits.extra + 1_500_000, "{extra}");

            // What's left is the newest of each, and nothing older than what's gone.
            let left = [starts(&store, "windows"), starts(&store, "minutes")];
            let mut newest_gone = -1;
            for ((saved, left), gone) in saved.iter().zip(&left).zip(&mut gone) {
                assert_eq!(left.last(), saved.last());
                let lost: Vec<_> = saved.difference(left).collect();
                assert!(lost.last() < left.first().as_ref());
                newest_gone = newest_gone.max(lost.last().map_or(-1, |last| **last));
                *gone = lost.len();
            }
            for left in left.iter().filter(|left| left.len() > 1) {
                assert!(*left.first().unwrap() >= newest_gone);
            }
        }
        assert!(gone[0] > 300 && gone[1] > 50, "{gone:?}");
    }

    #[test]
    fn a_reader_that_stays_stops_saves_at_the_limit() {
        let limits = Limits {
            extra: 300_000,
            ..SMALL
        };
        let place = Place::new("reader");
        let mut store = place.open_with(limits);
        store.db.busy_timeout(Duration::ZERO).unwrap();
        store.save(&[window(0, "boot")], &[]).unwrap();
        let reader = Connection::open(place.path()).unwrap();
        reader
            .execute_batch("BEGIN; SELECT count(*) FROM windows;")
            .unwrap();

        let mut start = 0;
        let error = loop {
            start += 10;
            let before = contents(&store);
            assert!(store.extra_size().unwrap() <= limits.extra + 60_000);
            if let Err(error) = store.save(&[window(start, "boot")], &[]) {
                assert!(contents(&store) == before);
                break error;
            }
        };
        assert!(matches!(error, StoreError::Full), "{error:?}");
        assert!(store.extra_size().unwrap() > limits.extra);
        let error = store.remove_unused().unwrap_err();
        assert!(matches!(error, StoreError::Full), "{error:?}");
        assert!(foreign_keys_work(&store));

        reader.execute_batch("COMMIT").unwrap();
        store.save(&[window(start, "boot")], &[]).unwrap();
        assert_eq!(windows(&store).last(), Some(&format!("boot {start}")));
        assert!(store.extra_size().unwrap() < limits.extra / 2);
    }

    #[test]
    fn cleanup_only_removes_what_nothing_uses() {
        let place = Place::new("cleanup");
        let mut store = place.open_with(Limits {
            windows: 2,
            minutes: 1,
            ..SMALL
        });
        let one = |start, boot, groups: &[Group]| with(start, boot, groups);
        let process = |pid| Group::Single(id(pid, 1));
        let kept_folder = folder("/Users/me/Kept.app");
        // Only a minute still uses the first process, and with it the first boot.
        store
            .save(&[], &[one(0, "first", &[process(1), app("com.kept")])])
            .unwrap();
        for (start, boot, groups) in [
            (0, "first", vec![process(2), folder("/Users/me/Old.app")]),
            (0, "second", vec![process(3)]),
            (0, "third", vec![process(4), kept_folder.clone()]),
            (10, "third", vec![process(5), Group::System]),
        ] {
            store.save(&[one(start, boot, &groups)], &[]).unwrap();
        }
        assert_eq!(counts(&store), [3, 9, 2, 4, 1, 2]);
        let before = contents(&store);

        // A mistake that would remove something in use, and an error halfway.
        for (plant, damaged) in [
            (
                "DELETE FROM workloads WHERE pid = 5 OR name = 'com.kept'",
                true,
            ),
            ("DELETE FROM boots WHERE boot_id = 'third'", true),
            ("SELECT RAISE(ABORT, 'stop')", false),
        ] {
            let trigger =
                format!("CREATE TEMP TRIGGER plant AFTER DELETE ON workloads BEGIN {plant}; END");
            store.db.execute_batch(&trigger).unwrap();
            let error = store.remove_unused().unwrap_err();
            assert_eq!(
                matches!(error, StoreError::Damaged(_)),
                damaged,
                "{error:?}"
            );
            assert!(contents(&store) == before);
            assert_eq!(store.app_folders.len(), 2);
            assert!(foreign_keys_work(&store));
            store.db.execute_batch("DROP TRIGGER plant").unwrap();
        }

        // More than fits in one step, and there's time for a save after the first.
        let many = "WITH RECURSIVE n(n) AS (SELECT 100 UNION ALL SELECT n + 1 FROM n LIMIT 10500)
            INSERT INTO workloads (kind, boot, pid, started_at_us) SELECT 'process', 1, n, 1 FROM n";
        store.db.execute_batch(many).unwrap();
        assert!(store.remove_unused().unwrap());
        assert!((400..600).contains(&count(&store, "workloads")));
        assert!(foreign_keys_work(&store));
        assert!(contents(&store).1 == before.1 && contents(&store).2 == before.2);
        store
            .save(&[one(20, "third", &[process(6), kept_folder.clone()])], &[])
            .unwrap();
        assert!(!store.remove_unused().unwrap());
        assert_eq!(counts(&store), [2, 6, 2, 4, 1, 2]);
        assert_eq!(
            numbers(
                &store,
                "SELECT pid FROM workloads WHERE pid > 0 ORDER BY pid"
            ),
            [1, 5, 6]
        );
        let folders: Vec<_> = store.app_folders.keys().cloned().map(Group::App).collect();
        assert_eq!(folders, [kept_folder]);
        assert!(foreign_keys_work(&store));

        // Again with nothing to do. And saving turns them on if they're still off.
        store.remove_unused().unwrap();
        assert_eq!(counts(&store), [2, 6, 2, 4, 1, 2]);
        set_foreign_keys(&store.db, false).unwrap();
        store.save(&[window(30, "third")], &[]).unwrap();
        assert!(foreign_keys_work(&store));

        // During a transaction SQLite won't turn them on, so nothing may be saved.
        store
            .db
            .execute_batch("PRAGMA foreign_keys = OFF; BEGIN")
            .unwrap();
        let error = store.save(&[window(40, "third")], &[]).unwrap_err();
        assert!(matches!(error, StoreError::Io(_)), "{error:?}");
        store.db.execute_batch("ROLLBACK").unwrap();
        let newest = numbers(&store, "SELECT max(start_awake_ns) FROM windows");
        assert_eq!(newest, [30]);
    }

    #[test]
    fn a_reused_number_never_means_the_old_app() {
        let place = Place::new("reused-number");
        let mut store = place.open_with(Limits {
            windows: 1,
            minutes: 1,
            ..SMALL
        });
        let [one, two] = ["/Users/me/One.app", "/Users/me/Two.app"].map(folder);
        let mut start = 0;
        let mut save = |store: &mut Store, group: &Group| {
            start += 10;
            let window = with(start, "boot", std::slice::from_ref(group));
            store.save(&[window], &[]).unwrap();
            let last = store.windows(always()).unwrap().pop().unwrap();
            let who = last.workloads.into_keys().next().unwrap();
            (who.id, who.name.unwrap())
        };
        let filler = app("com.filler");
        save(&mut store, &filler);
        let first = save(&mut store, &one);
        assert_eq!(first.1, "One.app");
        // The newest summary always stays, so it takes two others before the first is gone.
        save(&mut store, &filler);
        save(&mut store, &filler);
        store.remove_unused().unwrap();

        let second = save(&mut store, &two);
        assert_eq!(second, (first.0, "Two.app".to_string()));
        let third = save(&mut store, &one);
        assert_eq!(third.1, "One.app");
        assert_ne!(third.0, second.0);
    }

    #[test]
    fn limits_hold_after_reopening() {
        let limits = Limits {
            occupied: 700_000,
            // One save here adds up to about 120 KB, so it needs more room than that.
            allocated: 900_000,
            extra: 300_000,
            ..SMALL
        };
        let place = Place::new("limits-reopen");
        for n in 0..40 {
            let mut store = place.open_with(limits);
            assert_eq!(numbers(&store, "PRAGMA max_page_count"), [900_000 / 4096]);
            // The first ones are small, so the count limit comes first. Then the size does.
            let summary = busy(n * 10, if n < 20 { 5 } else { 1_000 });
            store
                .save(
                    std::slice::from_ref(&summary),
                    std::slice::from_ref(&summary),
                )
                .unwrap();
            store.remove_unused().unwrap();
            let [windows, minutes] = ["windows", "minutes"].map(|table| count(&store, table));
            if (5..20).contains(&n) {
                assert_eq!([windows, minutes], [5, 3]);
            }
            if n >= 30 {
                assert!(windows + minutes < 8 && windows > 0 && minutes > 0);
            }
            store.close().unwrap();
            assert!(fs::metadata(place.path()).unwrap().len() <= 900_000);
        }

        // A save that needs more than the file may have fails, and what was there stays. This one
        // is too big for the room that removing an old one leaves.
        let too_big = [busy(1_000, 4_000)];
        let used = fs::metadata(place.path()).unwrap().len() as i64;
        let mut store = place.open_with(Limits {
            occupied: used,
            allocated: used,
            ..limits
        });
        let before = contents(&store);
        let error = store.save(&too_big, &[]).unwrap_err();
        assert!(is_disk_full(&error), "{error:?}");
        assert!(contents(&store) == before);
        store.close().unwrap();
        assert_eq!(fs::metadata(place.path()).unwrap().len(), used as u64);

        // It isn't stuck after that.
        let mut store = place.open_with(limits);
        assert!(contents(&store) == before);
        store.save(&[busy(1_000, 1_000)], &[]).unwrap();
        let newest = numbers(&store, "SELECT max(start_awake_ns) FROM windows");
        assert_eq!(newest, [1_000]);

        // All of it together, with the most that one save or cleanup step was measured to add.
        let Limits {
            windows,
            minutes,
            gaps,
            occupied,
            allocated,
            extra,
        } = Limits::REAL;
        assert_eq!([windows, minutes, gaps], [8_640, 43_200, 10_000]);
        assert!(occupied < allocated);
        assert!(allocated as u64 + extra + 10_000_000 < 200_000_000);
        assert!(allocated as u64 + extra / 2 + 13_000_000 < 200_000_000);
    }

    #[test]
    fn random_runs_match_a_simple_list() {
        for seed in 1..=20u64 {
            let place = Place::new(&format!("random-{seed}"));
            let mut store = place.open_with(SMALL);
            let mut state = seed;
            let mut random = |below: u64| {
                state = state
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1);
                (state >> 33) % below
            };
            // Everything that was ever saved, in order. Only the end of each can still be there.
            let mut all = [Vec::<Summary>::new(), Vec::new()];
            let (mut boot, mut now) = (0, [0, 0]);
            for _ in 0..80 {
                match random(12) {
                    0 => store = place.open_with(SMALL),
                    1 => assert!(!store.remove_unused().unwrap()),
                    2 => (boot, now) = (boot + 1, [random(50), random(50)]),
                    3 => {
                        // Too late, even though a new one comes with it.
                        let table = random(2) as usize;
                        let kept = [5, 3][table];
                        if all[table].len() <= kept {
                            continue;
                        }
                        let old = random((all[table].len() - kept) as u64) as usize;
                        // See `check_newer`. Without its boot, it can't be told from a new one.
                        let boot_id = all[table][old].start.boot_id.as_deref().unwrap();
                        let known = format!("SELECT 1 FROM boots WHERE boot_id = '{boot_id}'");
                        if numbers(&store, &known).is_empty() {
                            continue;
                        }
                        let new = window(now[table] + 1_000, &format!("boot {boot}"));
                        let batch = [new, all[table][old].clone()];
                        let before = contents(&store);
                        let error = match table {
                            0 => store.save(&batch, &[]),
                            _ => store.save(&[], &batch),
                        };
                        assert!(matches!(error, Err(StoreError::Stale)));
                        assert!(contents(&store) == before);
                    }
                    _ => {
                        let mut batch = [Vec::new(), Vec::new()];
                        for (table, most) in [(0, 4), (1, 2)] {
                            // Sometimes the last one comes again.
                            if random(3) == 0 {
                                batch[table].extend(all[table].last().cloned());
                            }
                            for _ in batch[table].len() as u64..random(most + 1) {
                                now[table] += random(3) * 5;
                                let new = window(now[table], &format!("boot {boot}"));
                                now[table] += 10;
                                all[table].push(new.clone());
                                batch[table].push(new);
                            }
                        }
                        store.save(&batch[0], &batch[1]).unwrap();
                    }
                }
                let expected = |table: usize, kept: usize| -> Vec<_> {
                    let all = &all[table];
                    let kept = &all[all.len().saturating_sub(kept)..];
                    kept.iter().map(|summary| name(&summary.start)).collect()
                };
                assert_eq!(windows(&store), expected(0, 5), "seed {seed}");
                assert_eq!(minutes(&store), expected(1, 3), "seed {seed}");
            }
            assert!(all[0].len() > 20 && all[1].len() > 10);
        }
    }

    #[test]
    fn stale_summaries_change_nothing() {
        let place = Place::new("stale");
        let mut store = place.open_with(SMALL);
        let old: Vec<_> = (0..4).map(|n| window(n * 10, "old")).collect();
        let new: Vec<_> = (0..4).map(|n| window(100 + n * 10, "new")).collect();
        for both in [&old, &new] {
            for summary in both {
                let one = std::slice::from_ref(summary);
                store.save(one, one).unwrap();
            }
        }
        let before = contents(&store);
        let good = window(200, "new");
        for (what, late) in [
            ("already removed", old[0].clone()),
            ("from an earlier boot", window(900, "old")),
            ("before the newest", window(90, "new")),
            ("overlapping", window(139, "new")),
        ] {
            for (windows, minutes) in [
                (vec![late.clone()], vec![]),
                (vec![], vec![late.clone()]),
                (vec![good.clone(), late.clone()], vec![]),
                (vec![good.clone()], vec![good.clone(), late.clone()]),
            ] {
                let error = store.save(&windows, &minutes).unwrap_err();
                assert!(matches!(error, StoreError::Stale), "{what}: {error:?}");
                assert!(contents(&store) == before, "{what}");
            }
        }

        // The same ones again are fine, and don't push anything out, even over the size limit.
        store.limits.occupied = 0;
        store.save(&new, &new[2..]).unwrap();
        assert!(contents(&store) == before);
        store.limits.occupied = SMALL.occupied;
        // So is one that starts exactly where the last one ended.
        store.save(&[window(140, "new")], &[]).unwrap();
        assert_eq!(windows(&store).last().unwrap(), "new 140");

        // However little room there is, the newest minute stays, and still shows what's stale.
        store.limits.occupied = 0;
        for start in [150, 160, 170] {
            store.save(&[window(start, "new")], &[]).unwrap();
        }
        assert_eq!(windows(&store), ["new 160", "new 170"]);
        assert_eq!(minutes(&store), ["new 130"]);
        let error = store.save(&[], &[window(90, "new")]).unwrap_err();
        assert!(matches!(error, StoreError::Stale), "{error:?}");
    }

    #[test]
    fn too_much_at_once_is_refused() {
        let place = Place::new("too-much");
        let mut store = place.open().unwrap();
        let many: Vec<_> = (0..13).map(|n| busy(n * 10, 150)).collect();
        for (windows, minutes) in [(13, 0), (0, 3), (13, 2)] {
            let error = store.save(&many[..windows], &many[..minutes]).unwrap_err();
            assert!(matches!(error, StoreError::NotSavable(_)), "{error:?}");
        }
        assert_eq!(counts(&store), [0; 6]);
        store.save(&many[..12], &many[..2]).unwrap();
        store.close().unwrap();

        // No room is left in the main file, and nothing may be removed to make some.
        let mut store = place.open_with(Limits {
            allocated: 100_000,
            ..Limits::REAL
        });
        let before = contents(&store);
        let error = store.save(&many[12..], &[]).unwrap_err();
        assert!(is_disk_full(&error), "{error:?}");
        assert!(contents(&store) == before);
        assert!(total_size(&store) > 100_000);

        store.close().unwrap();
        let mut store = place.open().unwrap();
        store.save(&many[12..], &[]).unwrap();
        assert_eq!(count(&store, "windows"), 13);
    }
}
