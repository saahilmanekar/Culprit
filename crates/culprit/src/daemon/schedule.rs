use std::time::{Duration, Instant};

/// One turn a second. Every second one has a scan too, starting with the first.
///
/// `Instant` stands still while the Mac sleeps, so waking up isn't late.
pub struct Schedule {
    start: Instant,
    /// The number of the next turn, which is also how many seconds after the start it is.
    next: u64,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Turn {
    pub with_scan: bool,
    /// Turns before this one that were a second late or more. They're left out, never made up
    /// for.
    pub missed: u64,
    /// How many of those had a scan.
    pub missed_scans: u64,
}

impl Schedule {
    pub fn new(now: Instant) -> Self {
        Self {
            start: now,
            next: 0,
        }
    }

    pub fn next(&self) -> Instant {
        self.start + Duration::from_secs(self.next)
    }

    /// Which turn to do now, once its time has come.
    pub fn take_turn(&mut self, now: Instant) -> Turn {
        let newest = now.duration_since(self.start).as_secs().max(self.next);
        let missed = self.next..newest;
        self.next = newest + 1;
        Turn {
            with_scan: has_scan(newest),
            missed: newest - missed.start,
            missed_scans: missed.filter(|&turn| has_scan(turn)).count() as u64,
        }
    }
}

fn has_scan(turn: u64) -> bool {
    turn.is_multiple_of(2)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn late_turns_are_left_out_and_never_made_up_for() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let turn = |with_scan, missed, missed_scans| Turn {
            with_scan,
            missed,
            missed_scans,
        };
        let mut schedule = Schedule::new(start);
        for (now, expected, next) in [
            (0, turn(true, 0, 0), 1_000),
            (1_005, turn(false, 0, 0), 2_000),
            // Late, but by less than a second.
            (2_999, turn(true, 0, 0), 3_000),
            (3_010, turn(false, 0, 0), 4_000),
            // Turn 4 is exactly a second late, so it's 5's turn.
            (5_000, turn(false, 1, 1), 6_000),
            // Held up for a long time: 6 to 19 are left out, and it goes on as before.
            (20_400, turn(true, 14, 7), 21_000),
            (21_000, turn(false, 0, 0), 22_000),
            // Woken up a little early.
            (21_999, turn(true, 0, 0), 23_000),
        ] {
            assert_eq!(schedule.take_turn(at(now)), expected, "at {now} ms");
            assert_eq!(schedule.next(), at(next), "after {now} ms");
        }
    }
}
