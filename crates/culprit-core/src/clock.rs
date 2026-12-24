use std::time::SystemTime;

/// Anything shorter isn't counted as sleep, because the awake and total clocks can't be read
/// at exactly the same moment. On an overloaded Mac (Apple silicon, macOS 15.7) they were less
/// than 1 ms apart. Real sleep and other versions of macOS haven't been tested yet.
const SHORTEST_SLEEP_NS: u64 = 100_000_000;

/// When a sample was taken, on three different clocks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Timestamp {
    /// Nanoseconds the Mac has been awake since it started. It pauses during sleep, so this
    /// is the one to use for rates.
    pub awake_ns: u64,
    /// Nanoseconds since the Mac started, including sleep. Only for noticing sleep.
    pub total_ns: u64,
    /// The normal date and time. Only for showing to people, because it can jump when macOS
    /// or the user corrects it.
    pub wall: SystemTime,
    /// Different every time the Mac starts. `None` if macOS wouldn't tell us.
    pub boot_id: Option<String>,
}

/// What happened between two samples.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gap {
    /// The Mac stayed awake, so the samples can be compared. `awake_ns` is never zero.
    Awake { awake_ns: u64 },
    /// The Mac slept for part of the gap, so it isn't a normal stretch of time. `awake_ns`
    /// can be zero.
    Slept { awake_ns: u64, asleep_ns: u64 },
    /// The Mac restarted, so all its counters started over.
    Restarted,
    /// A boot ID is missing, so we can't tell whether the Mac restarted.
    UnknownBoot,
    /// No time passed, or a clock went backward.
    Invalid,
}

/// Works out what happened between two samples. It never looks at the wall clock.
pub fn gap(before: &Timestamp, after: &Timestamp) -> Gap {
    let (Some(old_boot), Some(new_boot)) = (&before.boot_id, &after.boot_id) else {
        return Gap::UnknownBoot;
    };
    if old_boot != new_boot {
        return Gap::Restarted;
    }

    let (Some(awake_ns), Some(total_ns)) = (
        after.awake_ns.checked_sub(before.awake_ns),
        after.total_ns.checked_sub(before.total_ns),
    ) else {
        return Gap::Invalid;
    };

    if awake_ns.saturating_sub(total_ns) >= SHORTEST_SLEEP_NS {
        // Awake for longer than the whole gap, which can't happen.
        return Gap::Invalid;
    }
    let asleep_ns = total_ns.saturating_sub(awake_ns);
    if asleep_ns >= SHORTEST_SLEEP_NS {
        return Gap::Slept {
            awake_ns,
            asleep_ns,
        };
    }
    if awake_ns == 0 {
        return Gap::Invalid;
    }
    Gap::Awake { awake_ns }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    const MS: u64 = 1_000_000;
    const SECOND: u64 = 1_000 * MS;
    const MINUTE: u64 = 60 * SECOND;

    /// The Mac has been on for two hours and slept for one of them.
    fn start() -> Timestamp {
        Timestamp {
            awake_ns: 60 * MINUTE,
            total_ns: 120 * MINUTE,
            wall: SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000),
            boot_id: Some("first boot".to_string()),
        }
    }

    fn later(awake_ns: u64, asleep_ns: u64) -> Timestamp {
        let mut time = start();
        time.awake_ns += awake_ns;
        time.total_ns += awake_ns + asleep_ns;
        time.wall += Duration::from_nanos(awake_ns + asleep_ns);
        time
    }

    #[test]
    fn normal_gap_is_not_sleep() {
        let expected = Gap::Awake {
            awake_ns: 2 * SECOND,
        };
        assert_eq!(gap(&start(), &later(2 * SECOND, 0)), expected);
    }

    #[test]
    fn sleep_is_reported_separately_from_awake_time() {
        let expected = Gap::Slept {
            awake_ns: 2 * SECOND,
            asleep_ns: 10 * MINUTE,
        };
        assert_eq!(gap(&start(), &later(2 * SECOND, 10 * MINUTE)), expected);
    }

    #[test]
    fn small_clock_differences_are_not_sleep() {
        let after = later(SECOND, 99 * MS);
        assert_eq!(gap(&start(), &after), Gap::Awake { awake_ns: SECOND });

        // The same difference the other way around.
        let mut after = later(SECOND, 0);
        after.total_ns -= 99 * MS;
        assert_eq!(gap(&start(), &after), Gap::Awake { awake_ns: SECOND });

        let expected = Gap::Slept {
            awake_ns: SECOND,
            asleep_ns: 100 * MS,
        };
        assert_eq!(gap(&start(), &later(SECOND, 100 * MS)), expected);
    }

    #[test]
    fn changing_the_wall_clock_makes_no_difference() {
        let day = Duration::from_secs(24 * 60 * 60);
        let normal = later(2 * SECOND, 0);
        for wall in [normal.wall + day, normal.wall - day] {
            let after = Timestamp {
                wall,
                ..normal.clone()
            };
            let expected = Gap::Awake {
                awake_ns: 2 * SECOND,
            };
            assert_eq!(gap(&start(), &after), expected);
        }
    }

    #[test]
    fn different_boots_are_never_compared() {
        // The clocks alone would look like a normal gap.
        let mut after = later(2 * SECOND, 0);
        after.boot_id = Some("second boot".to_string());
        assert_eq!(gap(&start(), &after), Gap::Restarted);
    }

    #[test]
    fn missing_boot_id_is_never_the_same_boot() {
        let known = later(2 * SECOND, 0);
        let mut unknown = known.clone();
        unknown.boot_id = None;
        let mut unknown_start = start();
        unknown_start.boot_id = None;

        assert_eq!(gap(&start(), &unknown), Gap::UnknownBoot);
        assert_eq!(gap(&unknown_start, &known), Gap::UnknownBoot);
        assert_eq!(gap(&unknown_start, &unknown), Gap::UnknownBoot);
    }

    #[test]
    fn impossible_times_are_invalid() {
        assert_eq!(gap(&start(), &start()), Gap::Invalid);
        assert_eq!(gap(&later(SECOND, 0), &start()), Gap::Invalid);

        let mut awake_went_back = later(SECOND, 0);
        awake_went_back.awake_ns = start().awake_ns - 1;
        assert_eq!(gap(&start(), &awake_went_back), Gap::Invalid);

        let mut total_went_back = later(10 * MS, 0);
        total_went_back.total_ns = start().total_ns - 1;
        assert_eq!(gap(&start(), &total_went_back), Gap::Invalid);

        let mut awake_longer_than_the_gap = later(SECOND, 0);
        awake_longer_than_the_gap.awake_ns += MINUTE;
        assert_eq!(gap(&start(), &awake_longer_than_the_gap), Gap::Invalid);
    }
}
