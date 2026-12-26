use culprit_macos::process::{OwnUsage, own_usage};
use std::time::{Duration, Instant};

const MINUTE: Duration = Duration::from_secs(60);
const REPORT_EVERY: Duration = Duration::from_secs(10 * 60);

/// Measures what Culprit itself uses, so we can tell whether it stays lightweight.
pub struct Report {
    /// Since the last line.
    recent: Period,
    total: Period,
    minute: (Instant, OwnUsage),
}

/// What happened since it began.
struct Period {
    began: Instant,
    before: OwnUsage,
    /// The highest average over a minute, in cores.
    busiest_minute: Option<f64>,
    turns: u64,
    missed: u64,
    /// Samples and scans that gave an error or made no sense.
    failed: u64,
    /// How many scans took less than 1 ms, less than 2 ms, and so on. The last one also has all
    /// the slower ones. It never grows, unlike a list of every scan.
    scans: [u32; 201],
}

impl Report {
    pub fn new(now: Instant) -> Self {
        let usage = own_usage().unwrap_or_default();
        Self {
            recent: Period::new(now, usage),
            total: Period::new(now, usage),
            minute: (now, usage),
        }
    }

    pub fn missed(&mut self, turns: u64) {
        for period in [&mut self.recent, &mut self.total] {
            period.turns += turns;
            period.missed += turns;
        }
    }

    pub fn failed(&mut self) {
        self.recent.failed += 1;
        self.total.failed += 1;
    }

    pub fn scanned(&mut self, took: Duration) {
        for period in [&mut self.recent, &mut self.total] {
            let last = period.scans.len() - 1;
            period.scans[(took.as_millis() as usize).min(last)] += 1;
        }
    }

    /// Returns a line to show every 10 minutes.
    pub fn finish_turn(&mut self, now: Instant) -> Option<String> {
        self.recent.turns += 1;
        self.total.turns += 1;
        let (began, before) = self.minute;
        if now - began < MINUTE {
            return None;
        }
        let usage = own_usage()?;
        let cores = cores(before, usage, now - began);
        for period in [&mut self.recent, &mut self.total] {
            period.busiest_minute = Some(period.busiest_minute.unwrap_or(0.0).max(cores));
        }
        self.minute = (now, usage);

        // The minutes end a bit late, so ten of them are never too short.
        if now - self.recent.began < REPORT_EVERY {
            return None;
        }
        let line = self.recent.line(now, usage);
        self.recent = Period::new(now, usage);
        Some(line)
    }

    pub fn total(&self, now: Instant) -> String {
        match own_usage() {
            Some(usage) => format!("In total: {}", self.total.line(now, usage)),
            None => "Culprit couldn't measure what it used.".into(),
        }
    }
}

impl Period {
    fn new(now: Instant, usage: OwnUsage) -> Self {
        Self {
            began: now,
            before: usage,
            busiest_minute: None,
            turns: 0,
            missed: 0,
            failed: 0,
            scans: [0; 201],
        }
    }

    fn line(&self, now: Instant, usage: OwnUsage) -> String {
        let mb = |bytes: u64| bytes as f64 / 1e6;
        let took = now - self.began;
        let busiest = self.busiest_minute.map_or(String::new(), |cores| {
            format!(" (busiest minute {:.2}%)", cores * 100.0)
        });
        format!(
            "{:.1} min awake, CPU {:.2}% of a core{busiest}, memory {:.1} MB (highest ever \
             {:.1}), wrote {:.2} MB to files, scans p95 {} and p99 {}, missed {} of {} turns, \
             {} failed",
            took.as_secs_f64() / 60.0,
            cores(self.before, usage, took) * 100.0,
            mb(usage.footprint),
            mb(usage.highest_footprint),
            mb(usage
                .logical_writes
                .saturating_sub(self.before.logical_writes)),
            self.scan_time(95),
            self.scan_time(99),
            self.missed,
            self.turns,
            self.failed,
        )
    }

    /// At least this many percent of the scans were faster than what it says.
    fn scan_time(&self, percent: u64) -> String {
        let all: u64 = self.scans.iter().map(|&count| u64::from(count)).sum();
        let mut faster = 0;
        for (ms, &count) in self.scans.iter().enumerate() {
            faster += u64::from(count);
            if all > 0 && faster * 100 >= all * percent {
                let last = self.scans.len() - 1;
                return if ms < last {
                    format!("under {} ms", ms + 1)
                } else {
                    format!("over {last} ms")
                };
            }
        }
        "unknown".into()
    }
}

fn cores(before: OwnUsage, after: OwnUsage, took: Duration) -> f64 {
    let cpu = after.cpu.saturating_sub(before.cpu);
    cpu.as_secs_f64() / took.as_secs_f64().max(0.001)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_every_ten_minutes_and_a_total() {
        let start = Instant::now();
        let mut report = Report::new(start);
        let mut lines = Vec::new();
        for turn in 1..=1_300 {
            if turn == 700 {
                report.missed(3);
                report.failed();
            }
            // 1% of the scans are slow, but all in the first ten minutes.
            let slow = turn <= 13;
            report.scanned(Duration::from_millis(if slow { 5_000 } else { 9 }));
            lines.extend(report.finish_turn(start + Duration::from_secs(turn)));
        }
        assert_eq!(lines.len(), 2);
        for (line, expected) in lines.iter().zip([
            "p95 under 10 ms and p99 over 200 ms, missed 0 of 600 turns, 0 failed",
            "p95 under 10 ms and p99 under 10 ms, missed 3 of 603 turns, 1 failed",
        ]) {
            assert!(line.starts_with("10.0 min awake"), "{line}");
            assert!(line.contains("busiest minute"), "{line}");
            assert!(line.ends_with(expected), "{line}");
        }
        let total = report.total(start + Duration::from_secs(1_300));
        assert!(
            total.ends_with("missed 3 of 1303 turns, 1 failed"),
            "{total}"
        );
    }
}
