use crate::clock::{Gap, gap};
use crate::system::SystemSample;

/// How fast the Mac was moving memory around, in bytes per second.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MemoryRates {
    pub swap_in: f64,
    pub swap_out: f64,
    /// Measured before compression.
    pub compress: f64,
    pub decompress: f64,
}

/// Works out memory rates between two samples. `None` means we can't tell, which is different
/// from nothing moving.
pub fn memory_rates(before: &SystemSample, after: &SystemSample) -> Option<MemoryRates> {
    let Gap::Awake { awake_ns } = gap(&before.time, &after.time) else {
        return None;
    };
    let old = before.memory?;
    let new = after.memory?;

    let seconds = awake_ns as f64 / 1e9;
    let page_size = old.page_size as f64;
    let rate = |old: u64, new: u64| Some(new.checked_sub(old)? as f64 * page_size / seconds);
    let (old, new) = (old.counters, new.counters);
    Some(MemoryRates {
        swap_in: rate(old.swap_ins, new.swap_ins)?,
        swap_out: rate(old.swap_outs, new.swap_outs)?,
        compress: rate(old.compressions, new.compressions)?,
        decompress: rate(old.decompressions, new.decompressions)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::Timestamp;
    use crate::system::{Memory, MemoryCounters, MemoryGauges};
    use std::time::{Duration, SystemTime};

    const SECOND: u64 = 1_000_000_000;
    const PAGE: u64 = 16_384;

    /// A sample this many seconds after the Mac started, with no sleep.
    fn sample(seconds: u64, counters: MemoryCounters) -> SystemSample {
        SystemSample {
            time: Timestamp {
                awake_ns: seconds * SECOND,
                total_ns: seconds * SECOND,
                wall: SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000 + seconds),
                boot_id: Some("this boot".to_string()),
            },
            cores: None,
            memory: Some(Memory {
                page_size: PAGE,
                gauges: MemoryGauges {
                    free: 0,
                    active: 0,
                    inactive: 0,
                    wired: 0,
                    internal: 0,
                    purgeable: 0,
                    compressor: 0,
                    compressed_from: 0,
                },
                counters,
            }),
            swap_used: None,
            pressure: None,
            load_average: None,
        }
    }

    fn counters(
        swap_ins: u64,
        swap_outs: u64,
        compressions: u64,
        decompressions: u64,
    ) -> MemoryCounters {
        MemoryCounters {
            swap_ins,
            swap_outs,
            compressions,
            decompressions,
        }
    }

    /// Two samples 2 s apart, with every counter going up.
    fn pair() -> (SystemSample, SystemSample) {
        let before = sample(10, counters(1_000, 2_000, 3_000, 4_000));
        let after = sample(12, counters(1_002, 2_020, 3_200, 6_000));
        (before, after)
    }

    #[test]
    fn rates_are_bytes_per_second() {
        let (before, after) = pair();
        let expected = MemoryRates {
            swap_in: PAGE as f64,
            swap_out: 10.0 * PAGE as f64,
            compress: 100.0 * PAGE as f64,
            decompress: 1_000.0 * PAGE as f64,
        };
        assert_eq!(memory_rates(&before, &after), Some(expected));
    }

    #[test]
    fn no_rates_across_sleep_or_a_restart() {
        let (before, mut slept) = pair();
        slept.time.total_ns += 600 * SECOND;
        assert_eq!(memory_rates(&before, &slept), None);

        let (before, mut restarted) = pair();
        restarted.time.boot_id = Some("next boot".to_string());
        assert_eq!(memory_rates(&before, &restarted), None);
    }

    #[test]
    fn a_counter_going_backward_gives_no_rates() {
        let before = sample(10, counters(5, 5, 5, 5));
        for after in [
            counters(4, 6, 6, 6),
            counters(6, 4, 6, 6),
            counters(6, 6, 4, 6),
            counters(6, 6, 6, 4),
        ] {
            assert_eq!(memory_rates(&before, &sample(12, after)), None);
        }
    }

    #[test]
    fn a_missing_reading_is_not_a_rate_of_zero() {
        let (before, after) = pair();
        let mut unread = after.clone();
        unread.memory = None;
        assert_eq!(memory_rates(&before, &unread), None);
        assert_eq!(memory_rates(&unread, &after), None);
    }
}
