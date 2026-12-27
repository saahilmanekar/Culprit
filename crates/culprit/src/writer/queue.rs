use culprit_core::gaps::{Reason, RecordingGap};
use culprit_core::store::{MOST_GAPS, MOST_MINUTES, MOST_WINDOWS};
use culprit_core::summaries::{Finished, Summary};
use std::collections::{BTreeSet, VecDeque};

/// How many rows can wait, together with the ones being saved right now. Each summary counts as
/// one more. This limits how much there is, not how many bytes it takes.
pub(super) const MOST_ROWS: usize = 10_000;
/// The same for summaries, because even one without rows takes memory. With a normal number of
/// rows, the other limit comes first.
pub(super) const MOST_SUMMARIES: usize = 900;
/// How many gaps can wait inside the open window. Windows are so short that there are never
/// this many in practice.
pub(super) const MOST_HELD: usize = 8;
/// Together with those, all gaps fit in one save.
pub(super) const MOST_WAITING: usize = MOST_GAPS - MOST_HELD;

#[derive(Debug)]
enum Item {
    Window(Summary),
    Minute(Summary),
    Gap(RecordingGap),
}

/// What still has to be saved, in the order it happened. Only ever kept in memory.
///
/// After a crash, the next start records the time since the newest thing that was saved. So
/// nothing may be saved before something older, or that would be lost without a trace.
#[derive(Debug)]
pub(super) struct Queue {
    items: VecDeque<Item>,
    /// Gaps inside the window that's still open. They have to wait for that window.
    held: Vec<RecordingGap>,
    rows: usize,
    summaries: usize,
    rows_being_saved: usize,
    summaries_being_saved: usize,
    /// `MOST_ROWS`, or less in tests.
    pub most_rows: usize,
}

/// What goes into one save.
#[derive(Debug, Default)]
pub(super) struct Batch {
    pub windows: Vec<Summary>,
    pub minutes: Vec<Summary>,
    pub gaps: Vec<RecordingGap>,
    order: Vec<Kind>,
    rows: usize,
}

#[derive(Debug, Clone, Copy)]
enum Kind {
    Window,
    Minute,
    Gap,
}

impl Default for Queue {
    fn default() -> Self {
        Self {
            items: VecDeque::new(),
            held: Vec::new(),
            rows: 0,
            summaries: 0,
            rows_being_saved: 0,
            summaries_being_saved: 0,
            most_rows: MOST_ROWS,
        }
    }
}

impl Queue {
    /// Takes what one scan finished, and the gap before that scan if there was one.
    pub fn add(&mut self, finished: Finished, gap: Option<RecordingGap>) {
        let Finished { window, minute } = finished;
        // Everything except missed scans ends the open window, even if it was still empty.
        let only_missed = BTreeSet::from([Reason::MissedScans]);
        let broken = gap.as_ref().is_some_and(|gap| gap.reasons != only_missed);
        let ended = broken || window.is_some() || minute.is_some();

        self.held.extend(gap);
        join_last(&mut self.held, MOST_HELD);
        if ended {
            let summaries = [window.map(Item::Window), minute.map(Item::Minute)];
            for summary in summaries.into_iter().flatten() {
                self.rows += summary.rows();
                self.summaries += 1;
                self.items.push_back(summary);
            }
            for gap in std::mem::take(&mut self.held) {
                self.push_gap(gap);
            }
        }
        self.limit();
    }

    fn push_gap(&mut self, gap: RecordingGap) {
        match self.items.back_mut() {
            Some(Item::Gap(last)) if last.continues_in(&gap) => last.combine(gap),
            _ => self.items.push_back(Item::Gap(gap)),
        }
    }

    /// Takes the oldest items, as many as fit in one save. They count toward the limit until
    /// `saved` or `put_back`.
    pub fn take(&mut self, most: usize) -> Batch {
        let mut batch = Batch::default();
        while batch.len() < most
            && let Some(item) = self.items.pop_front_if(|item| batch.has_room(item))
        {
            batch.push(item);
        }
        self.rows -= batch.rows;
        self.rows_being_saved = batch.rows;
        self.summaries -= batch.summaries();
        self.summaries_being_saved = batch.summaries();
        batch
    }

    pub fn saved(&mut self) {
        self.rows_being_saved = 0;
        self.summaries_being_saved = 0;
    }

    pub fn put_back(&mut self, batch: Batch) {
        self.saved();
        self.rows += batch.rows;
        self.summaries += batch.summaries();
        for item in batch.into_items_backward() {
            self.items.push_front(item);
        }
        self.limit();
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Includes the ones being saved.
    pub fn rows(&self) -> usize {
        self.rows + self.rows_being_saved
    }

    /// The same.
    pub fn summaries(&self) -> usize {
        self.summaries + self.summaries_being_saved
    }

    /// Without the ones being saved.
    pub fn gaps(&self) -> usize {
        self.items.iter().filter(|item| item.is_gap()).count() + self.held.len()
    }

    pub fn held(&self) -> &[RecordingGap] {
        &self.held
    }

    /// Drops the oldest summaries until the rest fits, and puts gaps in their place.
    fn limit(&mut self) {
        while (self.rows() > self.most_rows || self.summaries() > MOST_SUMMARIES)
            && let Some(at) = self.items.iter().position(|item| !item.is_gap())
            && let Some(oldest) = self.items.remove(at)
        {
            self.rows -= oldest.rows();
            self.summaries -= 1;
            let Some(lost) = oldest.lost(Reason::QueueFull) else {
                continue;
            };
            // Windows and minutes that follow each other take turns here, so it isn't always
            // the last one.
            let mut earlier = self.items.iter_mut().take(at).filter_map(Item::as_gap);
            match earlier.rfind(|gap| gap.continues_in(&lost)) {
                Some(gap) => gap.combine(lost),
                None => self.items.insert(at, Item::Gap(lost)),
            }
        }

        while self.items.iter().filter(|item| item.is_gap()).count() > MOST_WAITING {
            self.join_last_two();
        }
    }

    /// The newer gap moves to where the older one is. That says something is missing up to the
    /// newer one's end, so a crash right after saving it hides nothing in between.
    fn join_last_two(&mut self) {
        let Some(last) = self.items.iter().rposition(Item::is_gap) else {
            return;
        };
        let Some(Item::Gap(newer)) = self.items.remove(last) else {
            return;
        };
        let older = self.items.iter_mut().rev().find_map(Item::as_gap);
        if let Some(older) = older {
            older.combine(newer);
        }
    }
}

/// Joins the last gap with the one before it if nothing is lost by that, or if there are too many.
fn join_last(gaps: &mut Vec<RecordingGap>, most: usize) {
    if let [.., older, newer] = &gaps[..]
        && (gaps.len() > most || older.continues_in(newer))
        && let (Some(newer), Some(older)) = (gaps.pop(), gaps.last_mut())
    {
        older.combine(newer);
    }
}

impl Item {
    fn is_gap(&self) -> bool {
        matches!(self, Self::Gap(_))
    }

    fn as_gap(&mut self) -> Option<&mut RecordingGap> {
        match self {
            Self::Gap(gap) => Some(gap),
            Self::Window(_) | Self::Minute(_) => None,
        }
    }

    fn rows(&self) -> usize {
        match self {
            Self::Window(summary) | Self::Minute(summary) => rows(summary),
            Self::Gap(_) => 0,
        }
    }

    /// What to record if it can't be saved. `None` if it's a gap itself.
    fn lost(&self, reason: Reason) -> Option<RecordingGap> {
        match self {
            Self::Window(window) => Some(RecordingGap::lost_window(window, reason)),
            Self::Minute(minute) => Some(RecordingGap::lost_minute(minute, reason)),
            Self::Gap(_) => None,
        }
    }
}

pub(super) fn rows(summary: &Summary) -> usize {
    let together = [
        summary.other.is_some(),
        summary.unmeasured.is_some(),
        summary.rest.is_some(),
    ];
    1 + summary.workloads.len() + together.into_iter().filter(|there| *there).count()
}

impl Batch {
    pub fn len(&self) -> usize {
        self.order.len()
    }

    pub fn is_empty(&self) -> bool {
        self.order.is_empty()
    }

    fn summaries(&self) -> usize {
        self.windows.len() + self.minutes.len()
    }

    /// The gap to save instead, if this is a single summary that can't be saved.
    pub fn refused(&mut self, reason: Reason) -> Option<Self> {
        if self.len() != 1 {
            return None;
        }
        let window = self.windows.pop().map(Item::Window);
        let summary = window.or_else(|| self.minutes.pop().map(Item::Minute))?;
        let mut instead = Self::default();
        instead.push(Item::Gap(summary.lost(reason)?));
        Some(instead)
    }

    fn has_room(&self, item: &Item) -> bool {
        match item {
            Item::Window(_) => self.windows.len() < MOST_WINDOWS,
            Item::Minute(_) => self.minutes.len() < MOST_MINUTES,
            Item::Gap(_) => self.gaps.len() < MOST_GAPS,
        }
    }

    fn push(&mut self, item: Item) {
        self.rows += item.rows();
        let kind = match item {
            Item::Window(window) => {
                self.windows.push(window);
                Kind::Window
            }
            Item::Minute(minute) => {
                self.minutes.push(minute);
                Kind::Minute
            }
            Item::Gap(gap) => {
                self.gaps.push(gap);
                Kind::Gap
            }
        };
        self.order.push(kind);
    }

    fn into_items_backward(mut self) -> impl Iterator<Item = Item> {
        self.order
            .into_iter()
            .rev()
            .filter_map(move |kind| match kind {
                Kind::Window => self.windows.pop().map(Item::Window),
                Kind::Minute => self.minutes.pop().map(Item::Minute),
                Kind::Gap => self.gaps.pop().map(Item::Gap),
            })
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use culprit_core::clock::Timestamp;
    use culprit_core::groups::{AppId, Group};
    use culprit_core::summaries::{MacUse, Workload};
    use std::collections::HashMap;
    use std::time::{Duration, SystemTime};

    /// Seconds after the start of a made-up recording. The Mac slept for a while before it.
    pub fn at(second: u64) -> Timestamp {
        let since_boot = 1_000 + second;
        Timestamp {
            awake_ns: since_boot * 1_000_000_000,
            total_ns: (since_boot + 500) * 1_000_000_000,
            wall: SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000 + second),
            boot_id: Some("one".into()),
        }
    }

    /// Counts as `apps` + 1 rows.
    pub fn summary(start: u64, end: u64, apps: usize) -> Summary {
        let app = |n| Group::App(AppId::Bundle(format!("com.example.app{n}").into()));
        Summary {
            start: at(start),
            end: at(end),
            windows: 1,
            steps: 5,
            continuous_steps: 5,
            longest_step_ns: 2_000_000_000,
            slow_scans: 0,
            missed: Default::default(),
            interrupted_by: None,
            workloads: (0..apps).map(|n| (app(n), Workload::default())).collect(),
            names: HashMap::new(),
            other: None,
            unmeasured: None,
            rest: None,
            mac: MacUse::default(),
            contention: Default::default(),
            ledger: Default::default(),
        }
    }

    pub fn window(start: u64, apps: usize) -> Finished {
        Finished {
            window: Some(summary(start, start + 10, apps)),
            minute: None,
        }
    }

    pub fn gap(reason: Reason, start: u64, end: u64) -> RecordingGap {
        RecordingGap::new(reason, Some(at(start)), Some(at(end)))
    }

    /// Adds this many minutes, with six windows each, and returns all that's in the queue then.
    fn minutes(queue: &mut Queue, minutes: std::ops::Range<u64>, apps: usize) {
        for minute in minutes {
            for n in 0..6 {
                let start = minute * 60 + n * 10;
                let mut finished = window(start, apps);
                finished.minute = (n == 5).then(|| summary(minute * 60, start + 10, apps));
                queue.add(finished, None);
            }
        }
    }

    fn waiting(queue: &Queue) -> Vec<String> {
        let show = |item: &Item| match item {
            Item::Window(summary) => format!("window {}", second(&summary.start)),
            Item::Minute(summary) => format!("minute {}", second(&summary.start)),
            Item::Gap(gap) => {
                let [start, end] = [&gap.start, &gap.end].map(|time| time.as_ref().map(second));
                format!("gap {}-{}", start.unwrap(), end.unwrap())
            }
        };
        queue.items.iter().map(show).collect()
    }

    fn second(time: &Timestamp) -> u64 {
        time.awake_ns / 1_000_000_000 - 1_000
    }

    fn gaps(queue: &Queue) -> Vec<&RecordingGap> {
        let gaps = queue.items.iter().filter_map(|item| match item {
            Item::Gap(gap) => Some(gap),
            _ => None,
        });
        gaps.collect()
    }

    #[test]
    fn dropped_summaries_become_one_exact_gap() {
        let mut queue = Queue::default();
        // Each summary counts as 100, so a minute as 700 and 14 minutes as 9,800.
        minutes(&mut queue, 0..14, 99);
        assert_eq!((queue.rows(), queue.gaps()), (9_800, 0));

        // Three more push out the oldest ones, which are two minutes and five windows.
        minutes(&mut queue, 14..17, 99);
        assert_eq!(queue.rows(), 10_000);
        assert_eq!(
            waiting(&queue)[..4],
            ["gap 0-170", "gap 0-120", "window 170", "minute 120"]
        );
        let expected = RecordingGap {
            windows: 17,
            combined: 17,
            ..gap(Reason::QueueFull, 0, 170)
        };
        assert_eq!(*gaps(&queue)[0], expected);
        let expected = RecordingGap {
            minutes: 2,
            combined: 2,
            ..gap(Reason::QueueFull, 0, 120)
        };
        assert_eq!(*gaps(&queue)[1], expected);

        // Sleep in between is a gap of its own, and the ones around it don't claim that time.
        let mut queue = Queue::default();
        queue.add(window(0, 10), None);
        queue.add(Finished::default(), Some(gap(Reason::Slept, 10, 500)));
        queue.add(window(500, 10), None);
        queue.add(window(510, 9_999), None);
        assert_eq!(
            waiting(&queue),
            ["gap 0-10", "gap 10-500", "gap 500-510", "window 510"]
        );
        // Not even the newest one stays if it's too big.
        queue.add(window(520, 10_000), None);
        assert_eq!(waiting(&queue), ["gap 0-10", "gap 10-500", "gap 500-530"]);
        assert_eq!(queue.rows(), 0);
    }

    #[test]
    fn empty_summaries_are_limited_too() {
        let mut queue = Queue::default();
        for n in 0..5_000 {
            queue.add(window(n * 10, 0), None);
            assert!(queue.summaries() <= MOST_SUMMARIES);
        }
        assert_eq!(
            (queue.rows(), queue.summaries(), queue.gaps()),
            (900, 900, 1)
        );
        let lost = RecordingGap {
            windows: 4_100,
            combined: 4_100,
            ..gap(Reason::QueueFull, 0, 41_000)
        };
        assert_eq!(*gaps(&queue)[0], lost);

        // The ones being saved count as well, and still do once they're back.
        let batch = queue.take(usize::MAX);
        assert_eq!((batch.len(), queue.summaries()), (13, 900));
        for n in 5_000..5_100 {
            queue.add(window(n * 10, 0), None);
            assert_eq!(queue.summaries(), 900);
        }
        queue.put_back(batch);
        assert_eq!(queue.summaries(), 900);
        // They still fit, so none of them was dropped.
        assert_eq!(waiting(&queue)[..2], ["gap 0-41000", "window 41000"]);
        queue.take(usize::MAX);
        queue.saved();
        assert_eq!(queue.summaries(), 888);

        // Minutes count too, wherever they are.
        let mut few = Queue::default();
        minutes(&mut few, 0..1, 0);
        assert_eq!(few.summaries(), 7);
        few.take(usize::MAX);
        assert_eq!(few.summaries(), 7);
        few.saved();
        assert_eq!(few.summaries(), 0);

        // It never sets aside room for more than this and the gaps.
        assert!(queue.items.capacity() <= 1_024);
    }

    #[test]
    fn what_is_being_saved_counts_too() {
        let mut queue = Queue::default();
        for start in 0..100 {
            queue.add(window(start * 10, 99), None);
        }
        let batch = queue.take(usize::MAX);
        assert_eq!((batch.len(), queue.rows()), (12, 10_000));

        // There's only room again once it's saved. Until then, the oldest ones after it go.
        queue.add(window(1_000, 99), None);
        assert_eq!(queue.rows(), 10_000);
        assert_eq!(waiting(&queue)[..2], ["gap 120-130", "window 130"]);

        // Back in front, in the same order as before.
        queue.put_back(batch);
        assert_eq!(queue.rows(), 10_000);
        assert_eq!(waiting(&queue)[..2], ["window 0", "window 10"]);
        assert_eq!(
            waiting(&queue)[11..14],
            ["window 110", "gap 120-130", "window 130"]
        );
        queue.take(usize::MAX);
        queue.saved();
        assert_eq!(queue.rows(), 8_800);
    }

    #[test]
    fn a_batch_goes_back_in_the_same_order() {
        let mut queue = Queue::default();
        let slept = |start| Some(gap(Reason::Slept, start, start + 5));
        queue.add(Finished::default(), slept(0));
        minutes(&mut queue, 1..2, 1);
        queue.add(Finished::default(), slept(120));
        minutes(&mut queue, 3..5, 1);
        let before = waiting(&queue);
        let batch = queue.take(usize::MAX);
        // Twelve windows, two minutes and two gaps fit.
        let counts = [&batch.windows, &batch.minutes].map(Vec::len);
        assert_eq!((counts, batch.gaps.len()), ([12, 2], 2));
        assert_eq!(waiting(&queue)[0], before[16]);
        queue.put_back(batch);
        assert_eq!(waiting(&queue), before);

        // Sleep can end minutes early, but only two fit.
        let mut queue = Queue::default();
        for start in [0, 100, 200] {
            let mut finished = window(start, 1);
            finished.minute = Some(summary(start, start + 10, 1));
            queue.add(finished, None);
        }
        let batch = queue.take(usize::MAX);
        assert_eq!((batch.windows.len(), batch.minutes.len()), (3, 2));
        assert_eq!(waiting(&queue), ["minute 200"]);
    }

    #[test]
    fn a_gap_waits_for_the_window_it_is_in() {
        let mut queue = Queue::default();
        let missed = |start| Some(gap(Reason::MissedScans, start, start + 4));
        // Saved now, a crash would leave the time before 2 without a trace.
        queue.add(Finished::default(), missed(2));
        assert!(queue.is_empty());
        assert_eq!((queue.gaps(), queue.held().len()), (1, 1));
        // The two that touch become one.
        queue.add(Finished::default(), missed(20));
        queue.add(Finished::default(), missed(24));
        assert_eq!(queue.held().len(), 2);
        queue.add(window(0, 1), None);
        assert_eq!(waiting(&queue), ["window 0", "gap 2-6", "gap 20-28"]);
        assert_eq!(queue.held(), []);

        // Sleep right after a window closed ends the next one before it had anything in it.
        queue.add(Finished::default(), Some(gap(Reason::Slept, 30, 90)));
        assert_eq!(waiting(&queue)[3..], ["gap 30-90"]);
        // The Mac woke up only for a moment, so it's still the same gap.
        queue.add(Finished::default(), Some(gap(Reason::Slept, 90, 95)));
        assert_eq!(waiting(&queue)[3..], ["gap 30-95"]);
        assert!(gaps(&queue)[2].complete);
        // Missed scans and sleep in one interval end the window too.
        let mut both = gap(Reason::Slept, 100, 130);
        both.reasons.insert(Reason::MissedScans);
        queue.add(Finished::default(), Some(both));
        assert_eq!(waiting(&queue)[4..], ["gap 100-130"]);
    }

    #[test]
    fn too_many_gaps_are_joined_and_say_so() {
        let mut queue = Queue::default();
        for n in 0..200 {
            // Something was recorded between any two of them.
            queue.add(window(n * 20, 1), None);
            let reason = match n {
                100 => Reason::BadClock,
                _ => Reason::Slept,
            };
            queue.add(
                Finished::default(),
                Some(gap(reason, n * 20 + 10, n * 20 + 20)),
            );
        }
        let gaps = gaps(&queue);
        assert_eq!(gaps.len(), MOST_WAITING);
        // The oldest are still exact, and the last one stands for the rest.
        assert!(
            gaps[..MOST_WAITING - 1]
                .iter()
                .all(|gap| gap.complete && gap.combined == 1)
        );
        let last = gaps[MOST_WAITING - 1];
        assert!(!last.complete);
        assert_eq!(last.combined, 200 - MOST_WAITING as u32 + 1);
        assert_eq!(
            last.reasons,
            BTreeSet::from([Reason::Slept, Reason::BadClock])
        );
        assert_eq!(
            (last.start.clone(), last.end.clone()),
            (Some(at(1_110)), Some(at(4_000)))
        );
        // It comes before the windows inside it. Otherwise a crash could hide a gap.
        assert_eq!(waiting(&queue)[111..113], ["gap 1110-4000", "window 1120"]);

        // The same inside one window that never ends.
        let mut queue = Queue::default();
        for n in 0..20 {
            let missed = gap(Reason::MissedScans, n * 20, n * 20 + 4);
            queue.add(Finished::default(), Some(missed));
        }
        assert_eq!(queue.held().len(), MOST_HELD);
        let last = &queue.held()[MOST_HELD - 1];
        assert_eq!((last.complete, last.combined), (false, 13));
        assert_eq!(last.end, Some(at(384)));
        // They fit in one save together with the stop, however many wait.
        const { assert!(MOST_WAITING + MOST_HELD <= MOST_GAPS) };
    }
}
