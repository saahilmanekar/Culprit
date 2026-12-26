use crate::clock::{Gap, Timestamp};
use crate::summaries::Summary;
use crate::usage::Interval;
use std::collections::BTreeSet;

/// Why something is missing from what we recorded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Reason {
    Slept,
    /// Scans failed, came late or were left out. What was used in the meantime can still be in
    /// a summary, but nobody saw it happen.
    MissedScans,
    /// The clocks or the boot ID made no sense, so we can't tell how long it was.
    BadClock,
    /// Summaries came faster than they could be saved.
    QueueFull,
    /// The database already had something newer.
    Stale,
    /// The database can't store it as it is.
    NotSavable,
    /// What was still unfinished when Culprit was told to stop.
    Stopped,
    /// From when Culprit stopped until it started again.
    NotRunning,
    /// Culprit started, and what it saved last doesn't say that it stopped. It may have crashed
    /// or been killed, or the Mac may have lost power. It could have been running for part of
    /// this time, and we don't know what else happened during it.
    Unexplained,
}

impl Reason {
    /// Whether we only noticed afterwards. The others were seen when they happened.
    pub fn is_inferred(self) -> bool {
        self == Self::Unexplained
    }
}

/// A time that's missing from what we recorded, or a summary that's missing for it.
///
/// `clock::gap` says how long it was, and how much of that the Mac slept. After a restart only
/// the dates are left to go by, and those can be wrong.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordingGap {
    /// More than one if gaps were combined, or if the Mac slept and scans were missed.
    pub reasons: BTreeSet<Reason>,
    /// `None` if we don't know.
    pub start: Option<Timestamp>,
    pub end: Option<Timestamp>,
    /// Whether the reasons go for all the time in between. If not, some of it can have been
    /// recorded, and we don't know which part.
    pub complete: bool,
    /// How many gaps were combined.
    pub combined: u32,
    /// Summaries that were finished and then lost.
    pub windows: u32,
    pub minutes: u32,
    pub failed_scans: u32,
    pub skipped_scans: u32,
    pub too_big_scans: u32,
}

impl RecordingGap {
    pub fn new(reason: Reason, start: Option<Timestamp>, end: Option<Timestamp>) -> Self {
        Self {
            reasons: BTreeSet::from([reason]),
            start,
            end,
            complete: true,
            combined: 1,
            windows: 0,
            minutes: 0,
            failed_scans: 0,
            skipped_scans: 0,
            too_big_scans: 0,
        }
    }

    pub fn lost_window(window: &Summary, reason: Reason) -> Self {
        Self {
            windows: 1,
            ..Self::new(reason, Some(window.start.clone()), Some(window.end.clone()))
        }
    }

    pub fn lost_minute(minute: &Summary, reason: Reason) -> Self {
        Self {
            minutes: 1,
            ..Self::new(reason, Some(minute.start.clone()), Some(minute.end.clone()))
        }
    }

    /// `None` if it was a normal time between two scans.
    pub fn between_scans(
        before: &Timestamp,
        interval: &Interval,
        after: &Timestamp,
    ) -> Option<Self> {
        if interval.is_continuous() {
            return None;
        }
        let reason = match interval.gap {
            Gap::Awake { .. } => Reason::MissedScans,
            Gap::Slept { .. } => Reason::Slept,
            Gap::Restarted | Gap::UnknownBoot | Gap::Invalid => Reason::BadClock,
        };
        let mut gap = Self::new(reason, Some(before.clone()), Some(after.clone()));
        if !interval.missed.is_none() {
            gap.reasons.insert(Reason::MissedScans);
        }
        gap.failed_scans = interval.missed.failed;
        gap.skipped_scans = interval.missed.skipped;
        gap.too_big_scans = interval.missed.too_big;
        Some(gap)
    }

    /// Whether the two together say exactly the same as one: the same thing is missing for the
    /// same reasons, and the later one starts where this one ends.
    pub fn continues_in(&self, later: &Self) -> bool {
        let touches = match (&self.end, &later.start) {
            (Some(end), Some(start)) => {
                end.boot_id.is_some()
                    && end.boot_id == start.boot_id
                    && end.total_ns == start.total_ns
            }
            _ => false,
        };
        touches
            && self.complete
            && later.complete
            && self.reasons == later.reasons
            && (self.windows > 0) == (later.windows > 0)
            && (self.minutes > 0) == (later.minutes > 0)
    }

    /// Adds a later one. If it doesn't continue this one, the result is no longer `complete`,
    /// so only do that when there's no room for both.
    pub fn combine(&mut self, later: Self) {
        self.complete = self.continues_in(&later);
        self.reasons.extend(later.reasons);
        // The later one can start before this one, or end before it does.
        if is_before(&later.start, &self.start) {
            self.start = later.start;
        }
        if !is_before(&later.end, &self.end) {
            self.end = later.end;
        }
        for (total, more) in [
            (&mut self.combined, later.combined),
            (&mut self.windows, later.windows),
            (&mut self.minutes, later.minutes),
            (&mut self.failed_scans, later.failed_scans),
            (&mut self.skipped_scans, later.skipped_scans),
            (&mut self.too_big_scans, later.too_big_scans),
        ] {
            *total = total.saturating_add(more);
        }
    }
}

/// `false` if we can't tell.
fn is_before(time: &Option<Timestamp>, other: &Option<Timestamp>) -> bool {
    match (time, other) {
        (Some(time), Some(other)) => {
            time.boot_id.is_some()
                && time.boot_id == other.boot_id
                && time.total_ns < other.total_ns
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ring::Missed;
    use std::time::{Duration, SystemTime};

    const SECOND: u64 = 1_000_000_000;

    fn time(awake: u64, asleep: u64) -> Timestamp {
        Timestamp {
            awake_ns: awake * SECOND,
            total_ns: (awake + asleep) * SECOND,
            wall: SystemTime::UNIX_EPOCH + Duration::from_secs(awake + asleep),
            boot_id: Some("boot".to_string()),
        }
    }

    fn dropped(start: u64, end: u64) -> RecordingGap {
        RecordingGap {
            windows: 1,
            ..RecordingGap::new(Reason::QueueFull, Some(time(start, 0)), Some(time(end, 0)))
        }
    }

    #[test]
    fn knows_why_scans_are_missing() {
        let none = Missed::default();
        let missed = Missed {
            failed: 1,
            skipped: 2,
            too_big: 3,
            times: None,
        };
        let unknown = Timestamp {
            boot_id: None,
            ..time(12, 0)
        };
        let slept = [Reason::Slept];
        let both = [Reason::Slept, Reason::MissedScans];
        for (after, missed, expected) in [
            (time(12, 0), none, None),
            (time(12, 0), missed, Some(&[Reason::MissedScans][..])),
            // Late, even though nothing says that one was missed.
            (time(14, 0), none, Some(&[Reason::MissedScans])),
            (time(12, 60), none, Some(&slept)),
            (time(12, 60), missed, Some(&both)),
            (time(9, 0), none, Some(&[Reason::BadClock])),
            (unknown, none, Some(&[Reason::BadClock])),
        ] {
            let before = time(10, 0);
            let gap = crate::clock::gap(&before, &after);
            let found = RecordingGap::between_scans(&before, &Interval { gap, missed }, &after);
            let Some(expected) = expected else {
                assert_eq!(found, None);
                continue;
            };
            let found = found.unwrap();
            assert!(found.reasons.iter().eq(expected), "{found:?}");
            let scans = [found.failed_scans, found.skipped_scans, found.too_big_scans];
            assert_eq!(scans, [missed.failed, missed.skipped, missed.too_big]);
            assert_eq!((found.start, found.end), (Some(before), Some(after)));
        }
    }

    #[test]
    fn combining_never_claims_too_much() {
        // They touch and are the same kind, so together they say the same as before.
        let mut gap = dropped(0, 10);
        assert!(gap.continues_in(&dropped(10, 20)));
        gap.combine(dropped(10, 20));
        gap.combine(dropped(20, 30));
        assert!(gap.complete);
        assert_eq!((gap.combined, gap.windows), (3, 3));
        assert_eq!(
            (&gap.start, &gap.end),
            (&Some(time(0, 0)), &Some(time(30, 0)))
        );

        let mut slept = dropped(30, 40);
        slept.start = Some(time(30, 5));
        let mut other_boot = dropped(30, 40);
        other_boot.start.as_mut().unwrap().boot_id = Some("next boot".to_string());
        let mut minute = dropped(30, 40);
        (minute.windows, minute.minutes) = (0, 1);
        let mut stale = dropped(30, 40);
        stale.reasons = BTreeSet::from([Reason::Stale]);
        let mut unknown = dropped(30, 40);
        unknown.start = None;
        let mut unsure = dropped(30, 40);
        unsure.complete = false;
        // 10 seconds in between, asleep in between, and so on.
        let others = [
            dropped(40, 50),
            slept,
            other_boot,
            minute,
            stale,
            unknown,
            unsure,
        ];
        for later in others {
            assert!(!gap.continues_in(&later), "{later:?}");
            let mut both = gap.clone();
            both.combine(later.clone());
            assert!(!both.complete);
            assert!(both.reasons.is_superset(&gap.reasons));
            assert!(both.reasons.is_superset(&later.reasons));
            assert_eq!(both.combined, 4);
            assert_eq!(both.windows + both.minutes, 4);
            assert_eq!((&both.start, &both.end), (&gap.start, &later.end));
            // It can't become certain again.
            both.combine(dropped(50, 60));
            assert!(!both.complete);
        }

        // Unknown boots could be different ones.
        let mut before = dropped(0, 10);
        before.end.as_mut().unwrap().boot_id = None;
        let mut after = dropped(10, 20);
        after.start.as_mut().unwrap().boot_id = None;
        assert!(!before.continues_in(&after));
    }

    #[test]
    fn combining_covers_both_even_if_one_is_inside_the_other() {
        for (start, end) in [(10, 20), (0, 20), (10, 30), (0, 30)] {
            let mut both = dropped(start, end);
            both.combine(dropped(5, 25));
            assert!(!both.complete);
            let expected = (Some(time(start.min(5), 0)), Some(time(end.max(25), 0)));
            assert_eq!((both.start, both.end), expected);
        }
    }

    #[test]
    fn only_the_time_after_a_crash_is_inferred() {
        assert!(Reason::Unexplained.is_inferred());
        for seen in [Reason::Slept, Reason::Stopped, Reason::NotRunning] {
            assert!(!seen.is_inferred());
        }
    }
}
