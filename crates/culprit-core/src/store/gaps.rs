use super::summaries::{Columns, Saving, damaged, number, read_time, wall_ns, whole};
use super::{Store, StoreError};
use crate::clock::Timestamp;
use crate::gaps::{Reason, RecordingGap};
use crate::safe_name::SafeName;
use rusqlite::Row;
use std::collections::BTreeSet;

/// The most that fits in one save.
pub const MOST_GAPS: usize = 64;

/// The number a reason has on disk. Never change one or use it for something else. A new reason
/// gets the next power of two.
fn reason_bit(reason: Reason) -> i64 {
    match reason {
        Reason::Slept => 1,
        Reason::MissedScans => 2,
        Reason::BadClock => 4,
        Reason::QueueFull => 8,
        Reason::Stale => 16,
        Reason::NotSavable => 32,
        Reason::Stopped => 64,
        Reason::NotRunning => 128,
        Reason::Unexplained => 256,
    }
}

const REASONS: [Reason; 9] = [
    Reason::Slept,
    Reason::MissedScans,
    Reason::BadClock,
    Reason::QueueFull,
    Reason::Stale,
    Reason::NotSavable,
    Reason::Stopped,
    Reason::NotRunning,
    Reason::Unexplained,
];

/// The end of the newest thing in the database.
struct Last {
    time: Timestamp,
    stopped: bool,
}

impl Store {
    /// Call this once Culprit has started, before the first scan. It records the time since the
    /// last thing that was saved, and returns it.
    ///
    /// `None` if nothing was ever saved, because then we know nothing about the time before.
    pub fn record_start(&mut self, now: &Timestamp) -> Result<Option<RecordingGap>, StoreError> {
        let Some(last) = self.last_saved()? else {
            return Ok(None);
        };
        let reason = if last.stopped {
            Reason::NotRunning
        } else {
            Reason::Unexplained
        };
        let gap = RecordingGap::new(reason, Some(last.time), Some(now.clone()));
        self.save_with_gaps(&[], &[], std::slice::from_ref(&gap))?;
        Ok(Some(gap))
    }

    /// Call this last, once everything else is saved. Without it, the next start can't tell
    /// this from a crash.
    ///
    /// `unfinished` are gaps inside the summary that was still open. They're part of the time
    /// the stop is recorded for, so they have to be saved together with it.
    pub fn record_stop(
        &mut self,
        now: &Timestamp,
        unfinished: &[RecordingGap],
    ) -> Result<(), StoreError> {
        let last = self.last_saved()?;
        let start = last.map_or_else(|| now.clone(), |last| last.time);
        let stop = RecordingGap::new(Reason::Stopped, Some(start), Some(now.clone()));
        // The stop goes last, or the next start wouldn't take it for one.
        self.save_with_gaps(&[], &[], &[unfinished, &[stop]].concat())
    }

    /// All of them, in the order they were saved.
    pub fn gaps(&self) -> Result<Vec<RecordingGap>, StoreError> {
        let mut statement = self.db.prepare(
            "SELECT gaps.*, old.boot_id AS start_boot_id, new.boot_id AS end_boot_id FROM gaps
             LEFT JOIN boots AS old ON old.id = start_boot
             LEFT JOIN boots AS new ON new.id = end_boot ORDER BY gaps.id",
        )?;
        let mut rows = statement.query([])?;
        let mut gaps = Vec::new();
        while let Some(row) = rows.next()? {
            gaps.push(read_gap(row)?);
        }
        Ok(gaps)
    }

    fn last_saved(&self) -> Result<Option<Last>, StoreError> {
        // Boots have rising numbers, and the total clock also moves during sleep. The dates
        // aren't used, because they can be set back. A stop only counts if no gap was saved
        // after it, not even one with an unknown boot.
        let newest = |table: &str| {
            format!(
                "SELECT * FROM (SELECT boot, end_awake_ns, end_total_ns, end_wall_ns, 0 AS stopped
                 FROM {table} ORDER BY boot DESC, start_awake_ns DESC LIMIT 1)"
            )
        };
        let sql = format!(
            "SELECT last.*, boot_id AS end_boot_id FROM (
                {} UNION ALL {} UNION ALL
                SELECT end_boot, end_awake_ns, end_total_ns, end_wall_ns,
                    reasons = ? AND id = (SELECT max(id) FROM gaps)
                FROM gaps WHERE end_boot IS NOT NULL AND end_awake_ns IS NOT NULL
             ) AS last JOIN boots ON boots.id = boot
             ORDER BY boot DESC, end_total_ns DESC, stopped DESC LIMIT 1",
            newest("windows"),
            newest("minutes")
        );
        let mut statement = self.db.prepare(&sql)?;
        let mut rows = statement.query([reason_bit(Reason::Stopped)])?;
        let Some(row) = rows.next()? else {
            return Ok(None);
        };
        Ok(Some(Last {
            time: read_moment(row, "end")?.ok_or_else(|| damaged("a time is missing"))?,
            stopped: row.get("stopped")?,
        }))
    }
}

impl Saving<'_> {
    /// Unlike a summary, a gap can always be saved. A time that can't be stored is unknown.
    pub(super) fn save_gap(&mut self, gap: &RecordingGap, kept: i64) -> Result<(), StoreError> {
        let RecordingGap {
            reasons,
            start,
            end,
            complete,
            combined,
            windows,
            minutes,
            failed_scans,
            skipped_scans,
            too_big_scans,
        } = gap;
        let mut columns = Columns::default();
        let bits = reasons
            .iter()
            .fold(0, |bits, reason| bits | reason_bit(*reason));
        columns.add("reasons", bits);
        columns.add("complete", *complete);
        columns.add("combined", *combined);
        // The start goes first, so an older boot never gets a higher number.
        self.add_moment(&mut columns, "start", start.as_ref())?;
        self.add_moment(&mut columns, "end", end.as_ref())?;
        columns.add("lost_windows", *windows);
        columns.add("lost_minutes", *minutes);
        columns.add("failed_scans", *failed_scans);
        columns.add("skipped_scans", *skipped_scans);
        columns.add("too_big_scans", *too_big_scans);
        columns.insert(self.db, "gaps", "ON CONFLICT DO NOTHING")?;

        // The newest always stays, so its id is never used again.
        let old = "DELETE FROM gaps WHERE id IN (
            SELECT id FROM gaps ORDER BY id DESC LIMIT -1 OFFSET ?)";
        self.db.execute(old, [kept])?;
        Ok(())
    }

    fn add_moment(
        &self,
        columns: &mut Columns,
        prefix: &str,
        time: Option<&Timestamp>,
    ) -> Result<(), StoreError> {
        let Some(time) = time else { return Ok(()) };
        let (Ok(awake_ns), Ok(total_ns), Ok(wall_ns)) = (
            whole(time.awake_ns),
            whole(time.total_ns),
            wall_ns(time.wall),
        ) else {
            return Ok(());
        };
        columns.add(&format!("{prefix}_awake_ns"), awake_ns);
        columns.add(&format!("{prefix}_total_ns"), total_ns);
        columns.add(&format!("{prefix}_wall_ns"), wall_ns);
        if let Some(boot_id) = time.boot_id.as_deref().and_then(SafeName::new) {
            columns.add(&format!("{prefix}_boot"), self.boot(&boot_id)?);
        }
        Ok(())
    }
}

fn read_gap(row: &Row) -> Result<RecordingGap, StoreError> {
    let mut bits: i64 = row.get("reasons")?;
    let mut reasons = BTreeSet::new();
    for reason in REASONS {
        if bits & reason_bit(reason) != 0 {
            reasons.insert(reason);
            bits &= !reason_bit(reason);
        }
    }
    if bits != 0 {
        return Err(damaged("unknown reason"));
    }
    Ok(RecordingGap {
        reasons,
        start: read_moment(row, "start")?,
        end: read_moment(row, "end")?,
        complete: row.get("complete")?,
        combined: number(row, "combined")?,
        windows: number(row, "lost_windows")?,
        minutes: number(row, "lost_minutes")?,
        failed_scans: number(row, "failed_scans")?,
        skipped_scans: number(row, "skipped_scans")?,
        too_big_scans: number(row, "too_big_scans")?,
    })
}

fn read_moment(row: &Row, prefix: &str) -> Result<Option<Timestamp>, StoreError> {
    let boot_id = row.get(format!("{prefix}_boot_id").as_str())?;
    Ok(read_time(row, prefix)?.map(|time| Timestamp {
        awake_ns: time.awake_ns,
        total_ns: time.total_ns,
        wall: time.wall,
        boot_id,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::{Gap, gap as clock_gap};
    use crate::store::limits::Limits;
    use crate::store::summaries::tests::{app, count, counts, folder, time, with};
    use crate::store::tests::Place;
    use std::time::{Duration, SystemTime};

    fn lost(start: u64, end: u64, boot: &str) -> RecordingGap {
        let [start, end] = [start, end].map(|awake_ns| Some(time(awake_ns, boot)));
        RecordingGap::new(Reason::QueueFull, start, end)
    }

    fn reasons(gap: &RecordingGap) -> Vec<Reason> {
        gap.reasons.iter().copied().collect()
    }

    #[test]
    fn every_field_and_reason_comes_back() {
        let place = Place::new("gap-fields");
        let mut store = place.open().unwrap();
        let full = RecordingGap {
            complete: false,
            combined: 11,
            windows: 12,
            minutes: 13,
            failed_scans: 14,
            skipped_scans: 15,
            too_big_scans: 16,
            ..lost(20, 30, "old")
        };
        let mut saved = vec![full.clone()];
        // The numbers are written out, because they can never change.
        let bits = [1, 2, 4, 8, 16, 32, 64, 128, 256];
        for reason in REASONS {
            let mut gap = lost(40, 50, "old");
            gap.reasons = BTreeSet::from([reason]);
            // The Mac restarted, so its clocks started over.
            gap.end = Some(time(3, "new"));
            saved.push(gap);
        }
        saved.push(RecordingGap {
            reasons: REASONS.into(),
            start: None,
            end: Some(Timestamp {
                boot_id: None,
                ..time(60, "")
            }),
            ..full
        });
        store.save_with_gaps(&[], &[], &saved).unwrap();
        store.close().unwrap();
        let mut store = place.open().unwrap();
        assert_eq!(store.gaps().unwrap(), saved);

        let mut statement = store
            .db
            .prepare("SELECT reasons FROM gaps ORDER BY id")
            .unwrap();
        let found = statement.query_map([], |row| row.get(0)).unwrap();
        let found: Vec<i64> = found.map(Result::unwrap).collect();
        assert_eq!(found[1..10], bits);
        assert_eq!(found[10], 511);
        drop(statement);

        // A time that can't be stored is unknown, but the gap is still saved. The same goes for
        // a boot ID that could be a path.
        let mut odd = lost(0, 70, "/Users/me/SecretClient");
        odd.start.as_mut().unwrap().awake_ns = u64::MAX;
        odd.windows = 1;
        store.save_with_gaps(&[], &[], &[odd]).unwrap();
        let odd = store.gaps().unwrap().pop().unwrap();
        assert_eq!((odd.start, odd.windows), (None, 1));
        let end = odd.end.unwrap();
        assert_eq!((end.awake_ns, end.boot_id), (70, None));

        // Written by a version that knows more reasons.
        let newer = "UPDATE gaps SET reasons = 512 + 1 WHERE id = 1";
        store.db.execute(newer, []).unwrap();
        let error = store.gaps().unwrap_err();
        assert!(matches!(error, StoreError::Damaged(_)), "{error:?}");
    }

    #[test]
    fn gaps_are_saved_with_their_summaries_or_not_at_all() {
        let place = Place::new("gap-together");
        let mut store = place.open().unwrap();
        let groups: Vec<_> = (0..150).map(|n| folder(&format!("/x/{n}.app"))).collect();
        store.save(&[with(100, "boot", &groups[..1])], &[]).unwrap();
        let before = (counts(&store), store.gaps().unwrap());

        let gaps: Vec<_> = (0..MOST_GAPS as u64)
            .map(|n| lost(200 + n, 201 + n, "next boot"))
            .collect();
        let window = with(300, "next boot", &groups);
        let mut failures = 0;
        loop {
            let pages: i64 = store
                .db
                .pragma_query_value(None, "page_count", |row| row.get(0))
                .unwrap();
            let limit = pages + failures;
            store
                .db
                .pragma_update_and_check(None, "max_page_count", limit, |_| Ok(()))
                .unwrap();
            let saved = store.save_with_gaps(std::slice::from_ref(&window), &[], &gaps);
            let Err(error) = saved else { break };
            assert!(matches!(error, StoreError::Sqlite(_)), "{error:?}");
            assert_eq!((counts(&store), store.gaps().unwrap()), before);
            failures += 1;
        }
        assert!(failures >= 5, "only {failures}");
        assert_eq!(store.gaps().unwrap(), gaps);
        assert_eq!(count(&store, "windows"), 2);

        // A gap that fails takes the summaries with it.
        let plant = "CREATE TEMP TRIGGER plant BEFORE INSERT ON gaps
            BEGIN SELECT RAISE(ABORT, 'stop'); END";
        store.db.execute_batch(plant).unwrap();
        let next = with(310, "next boot", &groups[..1]);
        store
            .save_with_gaps(&[next], &[], &[lost(320, 330, "next boot")])
            .unwrap_err();
        assert_eq!(count(&store, "windows"), 2);
        store.db.execute_batch("DROP TRIGGER plant").unwrap();

        // A summary that's refused takes the gaps with it, and so do too many gaps.
        let mut stale = with(100, "boot", &groups[..2]);
        (stale.start, stale.end) = (time(90, "boot"), time(99, "boot"));
        let more = [lost(400, 410, "next boot")];
        let error = store.save_with_gaps(&[stale], &[], &more).unwrap_err();
        assert!(matches!(error, StoreError::Stale), "{error:?}");
        let many: Vec<_> = (0..65)
            .map(|n| lost(500 + n, 501 + n, "next boot"))
            .collect();
        let error = store.save_with_gaps(&[], &[], &many).unwrap_err();
        assert!(matches!(error, StoreError::NotSavable(_)), "{error:?}");
        assert_eq!(store.gaps().unwrap(), gaps);
    }

    #[test]
    fn a_repeated_gap_is_saved_once() {
        let place = Place::new("gap-twice");
        let mut store = place.open().unwrap();
        let first = lost(0, 10, "boot");
        let nothing_known = RecordingGap::new(Reason::NotSavable, None, None);
        let no_boot = RecordingGap {
            start: None,
            end: Some(Timestamp {
                boot_id: None,
                ..time(10, "")
            }),
            ..first.clone()
        };
        // Each differs from the first one in a single way.
        let mut window = first.clone();
        window.windows = 1;
        let mut minute = first.clone();
        minute.minutes = 1;
        let mut reason = first.clone();
        reason.reasons = BTreeSet::from([Reason::Stale]);
        let gaps = [
            first,
            nothing_known,
            no_boot,
            window,
            minute,
            reason,
            lost(1, 10, "boot"),
            lost(0, 11, "boot"),
            lost(0, 10, "next boot"),
        ];
        for _ in 0..2 {
            store.save_with_gaps(&[], &[], &gaps).unwrap();
            store.save_with_gaps(&[], &[], &gaps[..4]).unwrap();
            assert_eq!(store.gaps().unwrap(), gaps);
            store.close().unwrap();
            store = place.open().unwrap();
        }

        // Only repeats are skipped. Anything else that's wrong is still an error.
        let broken = "INSERT INTO gaps (reasons, complete, combined, lost_windows, lost_minutes,
            failed_scans, skipped_scans, too_big_scans) VALUES (1, 2, 1, 0, 0, 0, 0, 0)
            ON CONFLICT DO NOTHING";
        assert!(store.db.execute(broken, []).is_err());
    }

    /// Opens it, records the start, and returns the gap, which has to be saved too.
    fn start(place: &Place, now: &Timestamp) -> (Store, Option<RecordingGap>) {
        let mut store = place.open().unwrap();
        let before = store.gaps().unwrap().len();
        let gap = store.record_start(now).unwrap();
        assert_eq!(store.gaps().unwrap()[before..], Vec::from_iter(gap.clone()));
        (store, gap)
    }

    #[test]
    fn a_start_only_says_what_we_know() {
        let place = Place::new("gap-start");
        let app = [app("com.thing")];
        // Nothing was ever saved, so there's nothing to say. Not even after a crash.
        for now in [5, 50] {
            assert_eq!(start(&place, &time(now, "one")).1, None);
        }

        // A clean stop. The window that was still open is missing.
        let (mut store, _) = start(&place, &time(90, "one"));
        store
            .save(&[with(100, "one", &app)], &[with(60, "one", &app)])
            .unwrap();
        store.record_stop(&time(118, "one"), &[]).unwrap();
        let stop = store.gaps().unwrap().pop().unwrap();
        assert_eq!(reasons(&stop), [Reason::Stopped]);
        assert_eq!(
            (stop.start, stop.end),
            (Some(time(110, "one")), Some(time(118, "one")))
        );
        store.close().unwrap();
        let (mut store, gap) = start(&place, &time(200, "one"));
        let gap = gap.unwrap();
        assert_eq!(reasons(&gap), [Reason::NotRunning]);
        assert_eq!(
            (gap.start, gap.end),
            (Some(time(118, "one")), Some(time(200, "one")))
        );

        // A crash. Nothing says when, or that the Mac slept in the meantime, only for how long.
        store.save(&[with(210, "one", &app)], &[]).unwrap();
        store.close().unwrap();
        let mut now = time(300, "one");
        now.total_ns += 5_000_000_000;
        let (store, gap) = start(&place, &now);
        let gap = gap.unwrap();
        assert_eq!(reasons(&gap), [Reason::Unexplained]);
        assert_eq!(
            (&gap.start, &gap.end),
            (&Some(time(220, "one")), &Some(now.clone()))
        );
        assert_eq!(
            clock_gap(&gap.start.unwrap(), &now),
            Gap::Slept {
                awake_ns: 80,
                asleep_ns: 5_000_000_000
            }
        );

        // A crash before anything else was saved goes on from the last start, not from the stop.
        store.close().unwrap();
        let mut later = now.clone();
        later.awake_ns += 7;
        later.total_ns += 7;
        let (mut store, gap) = start(&place, &later);
        let gap = gap.unwrap();
        assert_eq!(reasons(&gap), [Reason::Unexplained]);
        assert_eq!(gap.start, Some(now));

        // The Mac restarted without a stop, its clocks started over, and the date is wrong.
        let mut window = with(400, "one", &app);
        for time in [&mut window.start, &mut window.end] {
            time.total_ns += 5_000_000_000;
        }
        let end = window.end.clone();
        store.save(&[window], &[]).unwrap();
        store.close().unwrap();
        let mut now = time(3, "two");
        now.wall = SystemTime::UNIX_EPOCH - Duration::from_secs(1_000);
        let (mut store, gap) = start(&place, &now);
        let restarted = gap.unwrap();
        assert_eq!(reasons(&restarted), [Reason::Unexplained]);
        let [from, to] = [restarted.start.unwrap(), restarted.end.unwrap()];
        assert_eq!((&from, &to), (&end, &now));
        assert_eq!(clock_gap(&from, &to), Gap::Restarted);

        // Stopped, and then the Mac restarted. The new boot counts as newer, whatever its clocks
        // and dates say.
        store.record_stop(&time(9, "two"), &[]).unwrap();
        store.close().unwrap();
        let (store, gap) = start(&place, &time(1, "three"));
        let gap = gap.unwrap();
        assert_eq!(reasons(&gap), [Reason::NotRunning]);
        assert_eq!(
            (gap.start, gap.end),
            (Some(time(9, "two")), Some(time(1, "three")))
        );
        store.close().unwrap();
    }

    #[test]
    fn a_stop_does_not_hide_what_came_after_it() {
        let place = Place::new("gap-after-stop");
        let (mut store, _) = start(&place, &time(0, "one"));
        // It ran too briefly to save anything, but the stop is still there.
        store.record_stop(&time(4, "one"), &[]).unwrap();
        let (mut store, gap) = start(&place, &time(20, "one"));
        assert_eq!(reasons(&gap.unwrap()), [Reason::NotRunning]);

        // Another run couldn't read its boot ID, so its gap can't be put in order. It did run
        // after the stop, so we can't say that nothing did.
        store.record_stop(&time(30, "one"), &[]).unwrap();
        let mut unknown = lost(35, 45, "one");
        for time in [&mut unknown.start, &mut unknown.end] {
            time.as_mut().unwrap().boot_id = None;
        }
        store.save_with_gaps(&[], &[], &[unknown]).unwrap();
        let (_, gap) = start(&place, &time(50, "one"));
        let gap = gap.unwrap();
        assert_eq!(reasons(&gap), [Reason::Unexplained]);
        assert_eq!(gap.start, Some(time(30, "one")));
    }

    #[test]
    fn a_stop_covers_a_gap_in_the_open_window() {
        let place = Place::new("gap-open-window");
        let (mut store, _) = start(&place, &time(0, "one"));
        store
            .save(&[with(10, "one", &[app("com.thing")])], &[])
            .unwrap();
        // The open window began at 20, and scans were missed from 24 to 28.
        let missed = RecordingGap {
            reasons: BTreeSet::from([Reason::MissedScans]),
            ..lost(24, 28, "one")
        };
        let missed = [missed];
        store.record_stop(&time(31, "one"), &missed).unwrap();
        let [first, stop] = &store.gaps().unwrap()[..] else {
            panic!("not two gaps");
        };
        assert_eq!(*first, missed[0]);
        assert_eq!(reasons(stop), [Reason::Stopped]);
        assert_eq!(stop.start, Some(time(20, "one")));

        let (_, gap) = start(&place, &time(40, "one"));
        assert_eq!(reasons(&gap.unwrap()), [Reason::NotRunning]);
    }

    #[test]
    fn gaps_are_limited_and_keep_their_boots() {
        let place = Place::new("gap-limit");
        let mut store = place.open_with(Limits {
            windows: 2,
            gaps: 3,
            ..Limits::REAL
        });
        let app = [app("com.thing")];
        let window = with(0, "zero", &app);
        store.save(&[window], &[]).unwrap();
        let gaps: Vec<_> = ["one", "two", "three", "four", "five"]
            .map(|boot| lost(0, 10, boot))
            .into();
        for n in 1..=gaps.len() {
            store.save_with_gaps(&[], &[], &gaps[n - 1..n]).unwrap();
            assert_eq!(store.gaps().unwrap(), gaps[n.saturating_sub(3)..n]);
        }
        // None of that pushed out a summary, and only unused boots go.
        assert!(!store.remove_unused().unwrap());
        assert_eq!(counts(&store)[..3], [4, 1, 1]);
        assert_eq!(store.gaps().unwrap(), gaps[2..]);

        // Two different boots in one gap both stay.
        let mut across = lost(20, 0, "five");
        across.end = Some(time(0, "six"));
        store.close().unwrap();
        let mut store = place.open_with(Limits {
            gaps: 1,
            ..Limits::REAL
        });
        store
            .save_with_gaps(&[], &[], std::slice::from_ref(&across))
            .unwrap();
        assert!(!store.remove_unused().unwrap());
        assert_eq!(count(&store, "boots"), 3);
        assert_eq!(store.gaps().unwrap(), [across]);
        // Both boots can be new. They're still in order, so a summary from the older one is late.
        let mut both_new = lost(20, 0, "seven");
        both_new.end = Some(time(0, "eight"));
        store.save_with_gaps(&[], &[], &[both_new]).unwrap();
        store.save(&[with(50, "eight", &app)], &[]).unwrap();
        let error = store.save(&[with(90, "seven", &app)], &[]).unwrap_err();
        assert!(matches!(error, StoreError::Stale), "{error:?}");
    }
}
