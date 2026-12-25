//! Checks that a replay gives the same results as live did, on simulated processes. That
//! doesn't mean live was right, which is what the child CPU simulation checks.

mod common;

use common::{MS, Trouble, World};
use culprit_core::child_cpu::FoundCpu;
use culprit_core::clock::{Gap, Timestamp};
use culprit_core::groups::{Group, Groups};
use culprit_core::history::{Added, History};
use culprit_core::process::Scan;
use culprit_core::replay::{Replay, ReplayKind, Replayed};
use culprit_core::ring::{Missed, RingError};
use culprit_core::sessions::Sessions;
use culprit_core::summaries::{Finished, Summaries, Summary, Workload};
use culprit_core::system::{CoreTicks, Pressure, SystemSample};
use std::collections::{HashMap, HashSet};
use std::num::NonZeroU32;
use std::time::SystemTime;

const SECOND: u64 = 1_000 * MS;

/// Live results so far, each with its scan.
type Live = Vec<(Scan, Added)>;

fn round_up(bytes: usize) -> usize {
    bytes.next_multiple_of(16)
}

fn bundle_id(folder: &str) -> Option<String> {
    (folder == "/Applications/Some.app").then(|| "com.example.some".to_string())
}

fn kinds_of_trouble() -> [(&'static str, Trouble); 8] {
    let none = Trouble::default();
    let everything = Trouble {
        skipped_scan: 20,
        sleep: 10,
        orphan: true,
        unreadable_child: 6,
        failed_reading: 5,
        missed_process: 5,
    };
    [
        ("normal", none),
        (
            "skipped scans",
            Trouble {
                skipped_scan: 30,
                ..none
            },
        ),
        ("sleep", Trouble { sleep: 20, ..none }),
        (
            "orphans",
            Trouble {
                orphan: true,
                ..none
            },
        ),
        (
            "unreadable children",
            Trouble {
                unreadable_child: 6,
                ..none
            },
        ),
        (
            "failed readings",
            Trouble {
                failed_reading: 10,
                ..none
            },
        ),
        (
            "missed processes",
            Trouble {
                missed_process: 5,
                ..none
            },
        ),
        ("everything", everything),
    ]
}

/// Checks a replay of what's in the ring against what live said about the same scans.
fn assert_same(history: &History, live: &Live, name: &str) {
    let replay = history.ring().replay();
    assert_eq!(replay.kind(), ReplayKind::Exact);
    let replayed: Vec<_> = replay.map(Result::unwrap).collect();

    let kept = history.ring().scans().count();
    let expected = &live[live.len() - kept..];
    for (stored, (scan, added)) in history.ring().scans().zip(expected) {
        let stored = stored.unwrap();
        assert_eq!(&stored.scan, scan, "{name}");
        assert_eq!(stored.groups, added.groups, "{name}");
    }
    // The first scan in the ring only gets a starting point, not a result.
    assert_eq!(replayed.len(), kept - 1);
    for (replayed, (scan, added)) in replayed.iter().zip(&expected[1..]) {
        assert_eq!(&replayed.scan, scan, "{name}");
        assert_eq!(replayed.groups, added.groups, "{name}");
        assert_eq!(Some(&replayed.usage), added.usage.as_ref(), "{name}");
    }
}

/// Runs random families with everything that can happen to a scan, and checks the replay after
/// every one of them.
#[test]
fn exact_replay_matches_live() {
    let (mut dropped, mut rejected, mut found, mut outlived) = (0, 0, 0, 0);
    let mut kinds = [0; 4];
    for (name, trouble) in kinds_of_trouble() {
        for seed in 0..8 {
            let mut world = World::new(seed, trouble);
            let mut history =
                History::with_limit(25_000 + seed as usize * 8_000, round_up, bundle_id);
            let mut live: Live = Vec::new();
            // Only told about accepted scans, so it shows if a rejected one changed anything.
            let (mut sessions, mut groups) = (Sessions::new(), Groups::new());
            let mut cores = 1_000;
            for _ in 0..60 {
                for _ in 0..[20, 20, 20, 100][world.random.below(4) as usize] {
                    world.step();
                }
                if world.random.chance(trouble.sleep) {
                    world.asleep_ns += 600 * SECOND;
                }
                let mut scan = world.scan();
                if world.random.chance(trouble.skipped_scan) {
                    history.add_skipped(&scan.time);
                    continue;
                }
                if world.random.chance(4) {
                    history.add_failed(None);
                    continue;
                }
                if world.random.chance(4) {
                    cores = 1_010 - cores;
                }
                scan.core_count = NonZeroU32::new(cores).unwrap();
                if world.random.chance(4) {
                    scan.time.boot_id = None;
                }

                // These all have to be turned away without live noticing.
                let mut bad = scan.clone();
                let wrong = match world.random.below(20) {
                    0 => {
                        bad.time.boot_id = Some("another boot".to_string());
                        // Without the last boot ID, nobody can tell it's another boot.
                        let last = live.last().map(|(scan, _)| &scan.time.boot_id);
                        last.is_some_and(|boot_id| boot_id.is_some())
                    }
                    1 => {
                        bad.time.awake_ns = 0;
                        !live.is_empty()
                    }
                    2 => {
                        let one = bad.processes[0].clone();
                        bad.processes = vec![one; 2_000];
                        true
                    }
                    _ => false,
                };
                if wrong {
                    let error = history.add_scan(bad).unwrap_err();
                    assert!(matches!(error, RingError::WrongTime | RingError::TooBig));
                    rejected += 1;
                }

                let added = history.add_scan(scan.clone()).unwrap();
                sessions = sessions.advance(&scan);
                let (next, expected) = groups.advance(&scan, &sessions, &bundle_id);
                groups = next;
                assert_eq!(added.groups, expected, "{name}");
                assert_eq!(history.sessions(), &sessions, "{name}");
                assert_eq!(history.groups(), &groups, "{name}");
                for group in expected.values() {
                    kinds[match group {
                        Group::Session(_) => 0,
                        Group::App(_) => 1,
                        Group::System => 2,
                        Group::Single(_) => 3,
                    }] += 1;
                }

                assert_eq!(added.usage.is_none(), live.is_empty());
                let results = added
                    .usage
                    .iter()
                    .flat_map(|usage| usage.found_cpu.values());
                found += results.flatten().count();
                live.push((scan, added));
                assert_same(&history, &live, name);

                let kept = &live[live.len() - history.ring().scans().count()..];
                let still_there = |id| {
                    let mut processes = kept.iter().flat_map(|(scan, _)| &scan.processes);
                    processes.any(|process| process.id == id)
                };
                let roots = expected.into_values().filter_map(|group| match group {
                    Group::Session(session) => Some(session.root),
                    _ => None,
                });
                let roots: HashSet<_> = roots.collect();
                outlived += roots.into_iter().filter(|root| !still_there(*root)).count();
            }
            dropped += live.len() - history.ring().scans().count();
        }
    }
    println!(
        "{dropped} scans dropped, {rejected} rejected, {found} child CPU results compared, \
         {outlived} sessions seen after their agent left the ring, \
         {kinds:?} processes in sessions, apps, the system and alone"
    );
    assert!(kinds.iter().all(|count| *count > 1_000));
    assert!(dropped > 500 && rejected > 100 && found > 10_000 && outlived > 10);
}

fn system_sample(scan: &Scan) -> SystemSample {
    SystemSample {
        time: scan.time.clone(),
        cores: None,
        memory: None,
        swap_used: None,
        pressure: None,
        load_average: None,
    }
}

#[test]
fn replay_matches_after_the_ring_empties() {
    for (name, trouble) in kinds_of_trouble() {
        let mut world = World::new(3, trouble);
        let mut history = History::new(round_up, bundle_id);
        let mut live: Live = Vec::new();
        for turn in 0..30 {
            for _ in 0..20 {
                world.step();
            }
            if turn == 15 {
                // Every scan fails for eleven minutes, while system samples carry on.
                for _ in 0..330 {
                    world.awake_ns += 2 * SECOND;
                    let failed = world.scan();
                    history.add_failed(Some(&failed.time));
                    history.add_system_sample(system_sample(&failed)).unwrap();
                }
                assert_eq!(history.ring().scans().count(), 0);
                assert_eq!(history.ring().replay().count(), 0);
                world.step();
            }
            let scan = world.scan();
            let added = history.add_scan(scan.clone()).unwrap();
            if turn == 15 {
                // Live still says how long it was, and how much is missing.
                let interval = added.usage.as_ref().unwrap().interval;
                assert!(!interval.is_continuous());
                assert_eq!(interval.missed.failed, 330);
                assert!(matches!(interval.gap, Gap::Awake { awake_ns } if awake_ns > 660 * SECOND));
            }
            live.push((scan, added));
            assert_same(&history, &live, name);
        }
    }
}

#[test]
fn cold_replay_only_credits_processes_that_started_later() {
    let (mut set_aside, mut credited) = (0, 0);
    for (name, trouble) in kinds_of_trouble() {
        for seed in 0..8 {
            let mut world = World::new(seed, trouble);
            let mut history = History::new(round_up, bundle_id);
            let mut live: Live = Vec::new();
            for _ in 0..60 {
                for _ in 0..20 {
                    world.step();
                }
                let scan = world.scan();
                let added = history.add_scan(scan.clone()).unwrap();
                live.push((scan, added));
            }

            for start in [0, 10, 30] {
                let replay = Replay::cold(history.ring().scans().skip(start));
                assert_eq!(replay.kind(), ReplayKind::Cold);
                let first = &live[start].0;
                let replayed: Vec<_> = replay.map(Result::unwrap).collect();
                assert_eq!(replayed.len(), live.len() - start - 1);
                for (replayed, (live_scan, added)) in replayed.iter().zip(&live[start + 1..]) {
                    let Replayed {
                        scan,
                        groups,
                        usage,
                    } = replayed;
                    let expected = added.usage.as_ref().unwrap();
                    assert_eq!(scan, live_scan, "{name}");
                    assert_eq!(groups, &added.groups, "{name}");
                    assert_eq!(usage.interval, expected.interval, "{name}");
                    assert_eq!(usage.average_cores, expected.average_cores, "{name}");
                    for process in &scan.processes {
                        let found = usage.found_cpu[&process.id];
                        let started = process.started_awake_ns;
                        if started.is_some_and(|started| started > first.time.awake_ns)
                            && !first.processes.iter().any(|p| p.id == process.id)
                        {
                            assert_eq!(found, expected.found_cpu[&process.id], "{name}");
                            credited += u64::from(matches!(found, Some(FoundCpu::Credited { .. })));
                        } else {
                            assert!(!matches!(found, Some(FoundCpu::Credited { .. })), "{name}");
                            set_aside += u64::from(found.is_some());
                        }
                    }
                }
            }
        }
    }
    println!("{credited} credited, {set_aside} set aside");
    assert!(credited > 1_000 && set_aside > 1_000);
}

/// What live and a replay say about the time between two scans.
fn interval_after(change: impl Fn(&mut Scan, &mut History)) -> (Gap, Missed, bool) {
    let mut world = World::new(1, Trouble::default());
    let mut history = History::new(round_up, bundle_id);
    history.add_scan(world.scan()).unwrap();
    world.awake_ns += 2 * SECOND;
    let mut next = world.scan();
    change(&mut next, &mut history);
    let live = history.add_scan(next).unwrap().usage.unwrap();
    let replayed = history.ring().replay().next().unwrap().unwrap();
    assert_eq!(live, replayed.usage);
    let interval = live.interval;
    (interval.gap, interval.missed, interval.is_continuous())
}

#[test]
fn only_a_normal_gap_is_continuous() {
    let awake = |awake_ns| Gap::Awake { awake_ns };
    let later = |ns: u64| {
        interval_after(move |scan, _| {
            scan.time.awake_ns += ns;
            scan.time.total_ns += ns;
        })
    };
    let none = Missed::default();
    assert_eq!(later(0), (awake(2 * SECOND), none, true));
    assert_eq!(later(SECOND), (awake(3 * SECOND), none, true));
    // Late, even though nobody noted a missed scan.
    assert_eq!(later(SECOND + 1), (awake(3 * SECOND + 1), none, false));

    let (gap, missed, continuous) = interval_after(|_, history| history.add_failed(None));
    assert_eq!(
        (gap, missed.failed, continuous),
        (awake(2 * SECOND), 1, false)
    );
    let (_, missed, continuous) = interval_after(|scan, history| history.add_skipped(&scan.time));
    assert_eq!((missed.skipped, continuous), (1, false));
    let (_, missed, continuous) = interval_after(|scan, history| {
        let mut too_big = scan.clone();
        too_big.processes = vec![too_big.processes[0].clone(); 200_000];
        assert_eq!(history.add_scan(too_big), Err(RingError::TooBig));
    });
    assert_eq!((missed.too_big, continuous), (1, false));

    let (gap, _, continuous) = interval_after(|scan, _| scan.time.total_ns += 60 * SECOND);
    assert!(matches!(gap, Gap::Slept { .. }) && !continuous);
    let (gap, _, continuous) = interval_after(|scan, _| scan.time.boot_id = None);
    assert_eq!((gap, continuous), (Gap::UnknownBoot, false));
}

/// Adds up a window again, one process at a time, without grouping anything.
fn assert_adds_up(summary: &Summary, live: &Live, name: &str) {
    let inside: Vec<_> = live
        .iter()
        .filter(|(scan, _)| {
            scan.time.awake_ns > summary.start.awake_ns
                && scan.time.awake_ns <= summary.end.awake_ns
        })
        .collect();
    assert_eq!(summary.steps as usize, inside.len(), "{name}");

    let (mut cpu_ns, mut cpu_taken, mut bytes, mut bytes_taken) = (0, 0, 0, 0);
    let (mut credited, mut set_aside, mut unknown, mut expected) = (0, 0, 0, 0);
    for (scan, added) in inside {
        let usage = added.usage.as_ref().unwrap();
        let Gap::Awake { awake_ns } = usage.interval.gap else {
            panic!("{name}: a broken step ended up in a window");
        };
        for process in &scan.processes {
            expected += 1;
            if let Some(cores) = usage.average_cores[&process.id] {
                cpu_ns += (cores * awake_ns as f64).round() as u64;
                cpu_taken += 1;
            }
            if let Some(footprint) = process.footprint {
                bytes += footprint.value;
                bytes_taken += 1;
            }
            match usage.found_cpu[&process.id] {
                Some(FoundCpu::Credited { ns, .. }) => credited += ns,
                Some(FoundCpu::SetAside { ns }) => set_aside += ns,
                None => unknown += 1,
            }
        }
    }

    let together = summary.other.iter().chain(&summary.unmeasured);
    let rest = summary.rest.iter().map(|rest| &rest.totals);
    let all = summary.workloads.values().chain(together).chain(rest);
    let total = |amount: fn(&Workload) -> u64| -> u64 { all.clone().map(amount).sum() };
    assert_eq!(total(|w| w.cpu.ns), cpu_ns, "{name}");
    assert_eq!(total(|w| w.cpu.readings.taken.into()), cpu_taken, "{name}");
    assert_eq!(
        total(|w| w.cpu.readings.expected.into()),
        expected,
        "{name}"
    );
    assert_eq!(total(|w| w.memory.sum), bytes, "{name}");
    assert_eq!(
        total(|w| w.memory.readings.taken.into()),
        bytes_taken,
        "{name}"
    );
    assert_eq!(
        total(|w| w.memory.readings.expected.into()),
        expected,
        "{name}"
    );
    assert_eq!(total(|w| w.found_cpu.credited_ns), credited, "{name}");
    assert_eq!(total(|w| w.found_cpu.set_aside_ns), set_aside, "{name}");
    assert_eq!(total(|w| w.found_cpu.unknown.into()), unknown, "{name}");
}

/// A sample whose numbers all depend on when it was taken.
fn busy_sample(world: &World) -> SystemSample {
    let ticks = world.awake_ns / (10 * MS);
    let busy = (ticks / 3 + ticks % 7) as u32;
    SystemSample {
        time: Timestamp {
            awake_ns: world.awake_ns,
            total_ns: world.awake_ns + world.asleep_ns,
            wall: SystemTime::UNIX_EPOCH,
            boot_id: Some("simulated".to_string()),
        },
        cores: Some(vec![CoreTicks {
            user: busy,
            system: 0,
            idle: ticks as u32 - busy,
            nice: 0,
        }]),
        memory: None,
        swap_used: Some(ticks),
        pressure: (!ticks.is_multiple_of(5)).then_some(Pressure::Warning),
        load_average: None,
    }
}

/// The same scans and samples, starting where one of live's windows started, have to give the same
/// summaries. That says nothing about whether the readings themselves were right.
#[test]
fn replay_gives_the_same_summaries_as_live() {
    let (mut compared, mut interrupted, mut dropped) = (0, 0, 0);
    let (mut together, mut unmeasured) = (0, 0);
    let (mut minutes, mut interrupted_minutes) = (0, 0);
    for (name, trouble) in kinds_of_trouble() {
        for seed in 0..4 {
            let mut world = World::new(seed, trouble);
            // Half of them have room for whole minutes, and the others drop most scans.
            let limit = if seed % 2 == 0 { 200_000 } else { 800_000 };
            let mut history = History::with_limit(limit, round_up, bundle_id);
            let mut live: Live = Vec::new();
            let mut live_summaries = Vec::new();
            let mut live_minutes: Vec<Summary> = Vec::new();
            for _ in 0..80 {
                for step in 0..100 {
                    world.step();
                    // About one a second, but never in time with the scans.
                    if step % 90 == 50 {
                        let sample = busy_sample(&world);
                        history.add_system_sample(sample).unwrap();
                    }
                }
                if world.random.chance(trouble.sleep / 4) {
                    world.asleep_ns += 600 * SECOND;
                }
                let scan = world.scan();
                if world.random.chance(trouble.skipped_scan) {
                    history.add_skipped(&scan.time);
                    continue;
                }
                let added = history.add_scan(scan.clone()).unwrap();
                let (summary, minute) = (added.summary.clone(), added.minute.clone());
                live.push((scan, added));
                if let Some(summary) = summary {
                    assert_adds_up(&summary, &live, name);
                    together += u32::from(summary.other.is_some());
                    unmeasured += u32::from(summary.unmeasured.is_some());
                    interrupted += u32::from(summary.interrupted_by.is_some());
                    live_summaries.push(summary);
                }
                if let Some(minute) = minute {
                    assert_adds_up(&minute, &live, name);
                    live_minutes.push(minute);
                }
            }

            let stored: Vec<_> = history.ring().scans().map(Result::unwrap).collect();
            let replayed: Vec<_> = history.ring().replay().map(Result::unwrap).collect();
            dropped += live.len() - stored.len();
            let positions: HashMap<_, _> = (0..)
                .zip(&stored)
                .map(|(index, stored)| (stored.scan.time.awake_ns, index))
                .collect();
            for (index, first) in live_summaries.iter().enumerate() {
                let Some(&start) = positions.get(&first.start.awake_ns) else {
                    continue;
                };
                let opening = &stored[start];
                let mut samples = history.ring().system_samples().peekable();
                let mut before = |scan: &Scan| {
                    let time = scan.time.awake_ns;
                    let next = || samples.next_if(|sample| sample.time.awake_ns <= time);
                    std::iter::from_fn(next).cloned().collect::<Vec<_>>()
                };
                // Live compared the first sample in the window with this one.
                let Some(last_sample) = before(&opening.scan).pop() else {
                    continue;
                };
                let mut summaries = Summaries::new();
                summaries.add_system_sample(last_sample);
                let opened = summaries.add_scan(&opening.scan, &opening.groups, None);
                assert_eq!(opened, Finished::default());
                let (mut again, mut minutes_again) = (Vec::new(), Vec::new());
                for r in &replayed[start..] {
                    for sample in before(&r.scan) {
                        summaries.add_system_sample(sample);
                    }
                    let ended = summaries.add_scan(&r.scan, &r.groups, Some(&r.usage));
                    again.extend(ended.window);
                    minutes_again.extend(ended.minute);
                }
                assert_eq!(again, live_summaries[index..], "{name}");
                compared += again.len();
                // Minutes only match from where one of live's minutes started.
                let minute = live_minutes.iter().position(|m| m.start == first.start);
                if let Some(minute) = minute {
                    let expected = &live_minutes[minute..];
                    assert_eq!(minutes_again, expected, "{name}");
                    minutes += expected.len();
                    let cut_short = expected.iter().filter(|m| m.interrupted_by.is_some());
                    interrupted_minutes += cut_short.count();
                }
            }
        }
    }
    println!(
        "{compared} summaries compared, {interrupted} interrupted, {together} with small \
         processes, {unmeasured} with unmeasured ones, {dropped} scans dropped. {minutes} \
         minutes compared, {interrupted_minutes} interrupted"
    );
    assert!(together > 20 && unmeasured > 20);
    assert!(compared > 100 && interrupted > 5 && dropped > 100);
    assert!(minutes > 20 && interrupted_minutes > 5 && minutes > interrupted_minutes + 5);
}
