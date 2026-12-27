use crate::agents::{Agent, agent_of};
use crate::clock::{Gap, Timestamp, gap};
use crate::heap_size::HeapSize;
use crate::process::{ProcessId, Scan};
use std::collections::{HashMap, HashSet};

/// A coding-agent session, named after the agent that started it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Session {
    pub root: ProcessId,
    /// What the root was running when the session started. Every member carries it, so it's
    /// still known once the root is gone.
    pub agent: Agent,
}

/// Remembers which coding-agent session each process belongs to.
///
/// macOS forgets who started a process once its parent exits, so looking at one scan isn't
/// enough. A session is named after its root, the agent that started it.
///
/// It holds at most the processes of the last two scans, and the roots of their sessions.
///
/// Known limits:
/// - A process has no session if its parent started and exited between two scans.
/// - Missing from two scans in a row counts as finished, but it isn't proof. A process that
///   comes back after that only gets its session again if its parent still has it.
/// - An agent that starts while a finished root still looks alive joins the old session.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Sessions {
    last_scan: Option<Timestamp>,
    /// By PID. An entry goes away as soon as its PID belongs to another process.
    known: HashMap<i32, Known>,
    roots: HashMap<ProcessId, Root>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Known {
    id: ProcessId,
    session: Option<Session>,
    /// True from the first time we saw it run an agent.
    was_agent: bool,
    /// The last scan didn't have it.
    missing: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Root {
    agent: Agent,
    state: RootState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RootState {
    Running,
    /// Missing from one scan, which could just be a bad scan.
    Missing,
    Finished,
}

/// Who has each PID in a scan, and whether it's still running.
type Listed = HashMap<i32, (ProcessId, bool)>;

impl Sessions {
    pub fn new() -> Self {
        Self::default()
    }

    /// What to remember after the next scan, including the sessions in it.
    ///
    /// This one doesn't change, so a scan that gets rejected can't leave anything behind. The
    /// new one is only as big as it needs to be, even right after a lot of processes exited.
    #[must_use]
    pub fn advance(&self, scan: &Scan) -> Self {
        let gap = self.last_scan.as_ref().map(|last| gap(last, &scan.time));
        if !matches!(gap, None | Some(Gap::Awake { .. } | Gap::Slept { .. })) {
            return Self::new().advance(scan);
        }

        let mut listed = Listed::with_capacity(scan.processes.len() + scan.exited_during.len());
        for process in &scan.processes {
            listed.insert(process.id.pid, (process.id, !process.zombie));
        }
        for id in &scan.exited_during {
            listed.insert(id.pid, (*id, false));
        }

        let mut roots: HashMap<_, _> = self
            .roots
            .iter()
            .map(|(id, root)| (*id, root.after(*id, &listed)))
            .collect();

        // Anything missing for the second time in a row is left out.
        let missing: Vec<_> = self
            .known
            .values()
            .filter(|known| !known.missing && !listed.contains_key(&known.id.pid))
            .collect();
        let mut known = HashMap::with_capacity(scan.processes.len() + missing.len());
        for process in missing {
            let missing = Known {
                missing: true,
                ..*process
            };
            known.insert(process.id.pid, missing);
        }

        // Parents first, so their session is known by the time we get to their children.
        let mut processes: Vec<_> = scan.processes.iter().collect();
        processes.sort_by_key(|process| process.id.started_at_us);
        for process in processes {
            let id = process.id;
            let before = self.known.get(&id.pid).filter(|before| before.id == id);
            let was_agent = before.is_some_and(|before| before.was_agent);
            let inherited = before.and_then(|before| before.session).or_else(|| {
                let parent = known
                    .get(&process.parent_pid)
                    .or_else(|| self.exited_parent(process.parent_pid, &listed))?;
                // A real parent always starts before its child.
                let is_older = parent.id.started_at_us < id.started_at_us;
                parent.session.filter(|_| is_older)
            });

            let new_agent = agent_of(process).filter(|_| !was_agent);
            let can_start =
                inherited.is_none_or(|session| roots[&session.root].state == RootState::Finished);
            if let Some(agent) = new_agent.filter(|_| can_start) {
                let state = RootState::Running;
                roots.entry(id).or_insert(Root { agent, state });
            }
            let session = match roots.get(&id) {
                Some(Root { agent, .. }) => Some(Session {
                    root: id,
                    agent: *agent,
                }),
                None => inherited,
            };

            let now = Known {
                id,
                session,
                was_agent: was_agent || new_agent.is_some(),
                missing: false,
            };
            known.insert(id.pid, now);
        }

        let in_use: HashSet<_> = known
            .values()
            .filter_map(|known| known.session)
            .map(|session| session.root)
            .collect();
        Self {
            last_scan: Some(scan.time.clone()),
            known,
            roots: roots
                .into_iter()
                .filter(|(root, _)| in_use.contains(root))
                .collect(),
        }
    }

    /// The session of a process in the last two scans.
    pub fn session_of(&self, process: ProcessId) -> Option<Session> {
        let known = self.known.get(&process.pid)?;
        known.session.filter(|_| known.id == process)
    }

    /// Finds a parent that exited during the scan, after its child was listed.
    fn exited_parent(&self, pid: i32, listed: &Listed) -> Option<&Known> {
        let known = self.known.get(&pid)?;
        let (id, _) = listed.get(&pid)?;
        (*id == known.id).then_some(known)
    }

    /// How much memory this keeps, where `allocated_size` is the same as for the ring.
    pub fn retained_bytes(&self, allocated_size: fn(usize) -> usize) -> usize {
        let heap_size = HeapSize::new(allocated_size);
        let boot_id = self.last_scan.as_ref().and_then(|t| t.boot_id.as_deref());
        size_of::<Self>()
            + heap_size.map::<i32, Known>(self.known.capacity())
            + heap_size.map::<ProcessId, Root>(self.roots.capacity())
            + heap_size.text(boot_id.unwrap_or(""))
    }
}

impl Root {
    /// What we think of a root after the next scan.
    fn after(self, root: ProcessId, listed: &Listed) -> Self {
        let state = match listed.get(&root.pid) {
            Some((id, running)) if *id == root && *running => RootState::Running,
            Some(_) => RootState::Finished,
            None if self.state == RootState::Running => RootState::Missing,
            None => RootState::Finished,
        };
        Self { state, ..self }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::process::LedgerState;
    use crate::process::ProcessSample;
    use std::num::NonZeroU32;
    use std::time::{Duration, SystemTime};

    /// The session root of every process that has one.
    type SessionRoots = HashMap<ProcessId, ProcessId>;

    const CLAUDE: &str = "/opt/homebrew/bin/claude";
    const ZSH: &str = "/bin/zsh";
    const NODE: &str = "/opt/homebrew/bin/node";

    fn process(path: &str, pid: i32, parent_pid: i32, started_at_us: u64) -> ProcessSample {
        ProcessSample {
            id: ProcessId { pid, started_at_us },
            started_awake_ns: None,
            parent_pid,
            user_id: 501,
            name: "test".to_string(),
            path: Some(path.to_string()),
            zombie: false,
            footprint: None,
            cpu_ns: None,
            children_cpu_ns: None,
            scheduling: None,
        }
    }

    fn claude() -> ProcessSample {
        process(CLAUDE, 60, 1, 100)
    }

    /// Started by `claude`.
    fn shell() -> ProcessSample {
        process(ZSH, 70, 60, 200)
    }

    /// The shell after `claude` exited.
    fn leftover_shell() -> ProcessSample {
        process(ZSH, 70, 1, 200)
    }

    /// An agent started from the shell.
    fn new_agent() -> ProcessSample {
        process(CLAUDE, 90, 70, 900)
    }

    /// Feeds in scans that are 2 s apart.
    struct Feed {
        sessions: Sessions,
        time: Timestamp,
    }

    impl Feed {
        fn new() -> Self {
            Self {
                sessions: Sessions::new(),
                time: Timestamp {
                    awake_ns: 0,
                    total_ns: 0,
                    wall: SystemTime::UNIX_EPOCH,
                    boot_id: Some("first boot".to_string()),
                },
            }
        }

        /// Has already seen `claude` and its shell.
        fn with_session() -> Self {
            let mut feed = Self::new();
            feed.scan(&[claude(), shell()]);
            feed
        }

        fn scan(&mut self, processes: &[ProcessSample]) -> SessionRoots {
            self.scan_with_exits(processes, &[])
        }

        fn scan_with_exits(
            &mut self,
            processes: &[ProcessSample],
            exited_during: &[ProcessId],
        ) -> SessionRoots {
            self.time.awake_ns += 2_000_000_000;
            self.time.total_ns += 2_000_000_000;
            self.sessions = self.sessions.advance(&Scan {
                time: self.time.clone(),
                took: Duration::from_millis(5),
                core_count: NonZeroU32::new(8).unwrap(),
                processes: processes.to_vec(),
                exited_during: exited_during.to_vec(),
                ledger: LedgerState::default(),
            });
            let ids = processes.iter().map(|process| process.id);
            ids.filter_map(|id| Some((id, self.sessions.session_of(id)?.root)))
                .collect()
        }
    }

    #[test]
    fn a_session_outlives_its_agent_and_shell() {
        let mut feed = Feed::new();
        let node = process(NODE, 80, 70, 300);
        // The order they're listed in doesn't matter.
        let sessions = feed.scan(&[node, shell(), claude(), process(ZSH, 50, 1, 50)]);
        let ours = [
            claude().id,
            shell().id,
            ProcessId {
                pid: 80,
                started_at_us: 300,
            },
        ];
        assert_eq!(sessions, ours.map(|id| (id, claude().id)).into());

        let leftover = process(NODE, 80, 1, 300);
        for turn in 0..5 {
            let child = process(NODE, 81 + turn, 80, 400 + turn as u64);
            let sessions = feed.scan(&[leftover.clone(), child.clone()]);
            assert_eq!(sessions[&leftover.id], claude().id);
            assert_eq!(sessions[&child.id], claude().id);
        }
    }

    #[test]
    fn a_process_keeps_its_session_when_its_program_changes() {
        let mut feed = Feed::with_session();
        let changed = process(NODE, 70, 1, 200);
        assert_eq!(
            feed.scan(std::slice::from_ref(&changed))[&changed.id],
            claude().id
        );
    }

    #[test]
    fn a_reused_pid_never_inherits_a_session() {
        let mut feed = Feed::with_session();
        // Both PIDs now belong to something else, and the second one has a child.
        let other = process(NODE, 60, 1, 500);
        let other_shell = process(ZSH, 70, 1, 500);
        let child = process(NODE, 80, 70, 600);
        assert!(feed.scan(&[other, other_shell, child]).is_empty());
    }

    #[test]
    fn nested_agents_stay_with_the_top_one() {
        let mut feed = Feed::with_session();
        let sessions = feed.scan(&[claude(), shell(), new_agent()]);
        assert_eq!(sessions[&new_agent().id], claude().id);

        for _ in 0..3 {
            let sessions = feed.scan(&[leftover_shell(), new_agent()]);
            assert_eq!(sessions[&new_agent().id], claude().id);
        }
    }

    #[test]
    fn an_agent_under_a_finished_session_starts_its_own() {
        let zombie = ProcessSample {
            path: None,
            zombie: true,
            ..claude()
        };
        let reused_pid = process(NODE, 60, 1, 500);
        let family = [leftover_shell(), new_agent()];
        // Each way for the root to be finished, in the scan where the new agent appears.
        let with = |other: ProcessSample| [vec![other], family.to_vec()].concat();
        let scans = [
            (with(zombie), vec![]),
            (with(reused_pid.clone()), vec![]),
            (family.to_vec(), vec![claude().id]),
            (family.to_vec(), vec![reused_pid.id]),
        ];
        for (processes, exited) in scans {
            let sessions = Feed::with_session().scan_with_exits(&processes, &exited);
            assert_eq!(sessions[&leftover_shell().id], claude().id);
            assert_eq!(sessions[&new_agent().id], new_agent().id);
        }

        let mut feed = Feed::with_session();
        feed.scan(&[leftover_shell()]);
        let sessions = feed.scan(&family);
        assert_eq!(sessions[&leftover_shell().id], claude().id);
        assert_eq!(sessions[&new_agent().id], new_agent().id);
    }

    #[test]
    fn a_shell_that_becomes_an_agent_counts_as_a_new_one() {
        let replaced = |parent| process(CLAUDE, 70, parent, 200);

        let mut feed = Feed::with_session();
        let sessions = feed.scan(&[claude(), replaced(60)]);
        assert_eq!(sessions[&replaced(60).id], claude().id);
        // It was already an agent when the session finished, so nothing changes.
        feed.scan(&[replaced(1)]);
        assert_eq!(feed.scan(&[replaced(1)])[&replaced(1).id], claude().id);

        let mut feed = Feed::with_session();
        let job = process(NODE, 80, 70, 300);
        feed.scan(&[leftover_shell(), job.clone()]);
        feed.scan(&[leftover_shell(), job.clone()]);
        let new_job = process(NODE, 81, 70, 950);
        let sessions = feed.scan(&[replaced(1), job.clone(), new_job.clone()]);
        assert_eq!(sessions[&replaced(1).id], replaced(1).id);
        assert_eq!(sessions[&job.id], claude().id);
        assert_eq!(sessions[&new_job.id], replaced(1).id);
    }

    #[test]
    fn one_missed_scan_changes_nothing() {
        let mut feed = Feed::with_session();
        // Without its root, a session still takes in new agents.
        let sessions = feed.scan(&[shell(), new_agent()]);
        assert_eq!(sessions[&new_agent().id], claude().id);

        // Without the shell, its new child still finds the session.
        let child = process(NODE, 80, 70, 1_000);
        let sessions = feed.scan(&[claude(), child.clone()]);
        assert_eq!(sessions[&child.id], claude().id);

        // The shell is back, and its parent can't help it. Missing it again later is fine too,
        // because only two misses in a row count.
        for _ in 0..2 {
            let sessions = feed.scan(&[leftover_shell(), child.clone()]);
            assert_eq!(sessions[&leftover_shell().id], claude().id);
            feed.scan(std::slice::from_ref(&child));
        }
    }

    #[test]
    fn a_parent_that_exits_during_the_scan_still_passes_on_its_session() {
        let mut feed = Feed::with_session();
        let child = process(NODE, 80, 70, 300);
        let sessions = feed.scan_with_exits(&[claude(), child.clone()], &[shell().id]);
        assert_eq!(sessions[&child.id], claude().id);
        // It's certainly gone now, so its PID can't be the parent of anything newer.
        let unrelated = process(NODE, 81, 70, 400);
        assert_eq!(
            feed.scan(std::slice::from_ref(&unrelated))
                .get(&unrelated.id),
            None
        );
    }

    #[test]
    fn a_missing_parent_is_only_used_if_it_must_be_the_same_process() {
        let child = |started_at_us| process(NODE, 80, 70, started_at_us);
        let session_of = |processes: &[ProcessSample], exited: &[ProcessId], child: ProcessId| {
            let sessions = Feed::with_session().scan_with_exits(processes, exited);
            sessions.get(&child).copied()
        };
        let reused_pid = process(ZSH, 70, 1, 500);

        let newer = child(600);
        assert_eq!(
            session_of(&[claude(), newer.clone()], &[], newer.id),
            Some(claude().id)
        );
        // It started before the shell did, or at the same moment.
        for older in [child(150), child(200)] {
            assert_eq!(session_of(&[claude(), older.clone()], &[], older.id), None);
        }
        // Another process has the shell's PID, even if it exited during the scan.
        let scan = [claude(), reused_pid.clone(), newer.clone()];
        assert_eq!(session_of(&scan, &[], newer.id), None);
        let scan = [claude(), newer.clone()];
        assert_eq!(session_of(&scan, &[reused_pid.id], newer.id), None);

        // Missing for the second time.
        let mut feed = Feed::with_session();
        feed.scan(&[claude()]);
        assert_eq!(feed.scan(&[claude(), newer.clone()]).get(&newer.id), None);
    }

    #[test]
    fn a_missing_root_that_comes_back_is_running_again() {
        for scans_missed in 1..=3 {
            let mut feed = Feed::with_session();
            for _ in 0..scans_missed {
                feed.scan(&[shell()]);
            }
            // Its path can't be read, but its session still remembers it.
            let unreadable = ProcessSample {
                path: None,
                ..claude()
            };
            let sessions = feed.scan(&[unreadable, shell()]);
            assert_eq!(sessions[&claude().id], claude().id);
            // One more miss isn't enough to finish it again.
            let sessions = feed.scan(&[shell(), new_agent()]);
            assert_eq!(sessions[&new_agent().id], claude().id);
        }
    }

    #[test]
    fn an_agent_keeps_the_session_it_started_when_the_old_root_comes_back() {
        let mut feed = Feed::with_session();
        feed.scan(&[shell()]);
        feed.scan(&[shell(), new_agent()]);
        let sessions = feed.scan(&[claude(), shell(), new_agent()]);
        assert_eq!(sessions[&shell().id], claude().id);
        assert_eq!(sessions[&new_agent().id], new_agent().id);
    }

    #[test]
    fn a_session_keeps_the_agent_that_started_it() {
        let codex = |parent| process("/opt/homebrew/bin/codex", 60, parent, 100);
        let agent_of = |feed: &Feed, process: &ProcessSample| {
            let session = feed.sessions.session_of(process.id).unwrap();
            assert_eq!(session.root, codex(1).id);
            session.agent.name()
        };
        let mut feed = Feed::new();
        feed.scan(&[codex(1), shell(), new_agent()]);
        for process in [codex(1), shell(), new_agent()] {
            assert_eq!(agent_of(&feed, &process), "codex");
        }

        // The root runs another agent, goes away, and comes back.
        feed.scan(&[claude(), shell(), new_agent()]);
        assert_eq!(agent_of(&feed, &claude()), "codex");
        for _ in 0..5 {
            feed.scan(&[leftover_shell(), new_agent()]);
            assert_eq!(agent_of(&feed, &shell()), "codex");
            assert_eq!(agent_of(&feed, &new_agent()), "codex");
        }
        feed.scan(&[claude(), leftover_shell()]);
        assert_eq!(agent_of(&feed, &claude()), "codex");

        // A newer process in the session has the shell's PID now.
        let reused_pid = process(ZSH, 70, 60, 5_000);
        feed.scan(&[claude(), reused_pid.clone()]);
        assert_eq!(agent_of(&feed, &reused_pid), "codex");
        assert_eq!(feed.sessions.session_of(shell().id), None);
    }

    #[test]
    fn a_restart_forgets_everything_but_sleep_does_not() {
        // The same PID and start time, so only the boot can tell them apart.
        let mut feed = Feed::with_session();
        feed.time.total_ns += 3_600_000_000_000;
        assert_eq!(feed.scan(&[leftover_shell()]).len(), 1);

        for boot_id in [Some("second boot".to_string()), None] {
            let mut feed = Feed::with_session();
            feed.time.boot_id = boot_id;
            assert!(feed.scan(&[leftover_shell()]).is_empty());
            assert!(feed.sessions.roots.is_empty());
        }
    }

    #[test]
    fn only_the_last_two_scans_are_remembered() {
        let mut feed = Feed::with_session();
        for turn in 0..500 {
            // Every scan has 100 new processes, and a new agent with a child of its own.
            let first = 1_000 + turn * 102;
            let started = first as u64;
            let mut processes: Vec<_> = (0..100)
                .map(|i| process(NODE, first + i, 70, started + i as u64))
                .collect();
            processes.push(leftover_shell());
            processes.push(process(CLAUDE, first + 100, 1, started + 100));
            processes.push(process(NODE, first + 101, first + 100, started + 101));
            assert_eq!(feed.scan(&processes).len(), 103);
            assert!(feed.sessions.known.len() <= 2 * 103);
            assert!(feed.sessions.roots.len() <= 3);
        }
        feed.scan(&[]);
        feed.scan(&[]);
        assert!(feed.sessions.known.is_empty());
        assert!(feed.sessions.roots.is_empty());
    }

    #[test]
    fn a_burst_of_processes_does_not_leave_unused_room() {
        let bytes = |feed: &Feed| feed.sessions.retained_bytes(|bytes| bytes);
        let family = |count: i32| -> Vec<_> {
            let children = (0..count).map(|i| process(CLAUDE, 1_000 + i, 1, 300 + i as u64));
            [claude(), shell()].into_iter().chain(children).collect()
        };
        let mut feed = Feed::new();
        for _ in 0..2 {
            feed.scan(&family(500));
        }
        let normal = bytes(&feed);

        feed.scan(&family(8_000));
        assert!(bytes(&feed) > 8 * normal);
        // The burst is still remembered for one more scan.
        feed.scan(&family(500));
        assert!(bytes(&feed) > 8 * normal);
        for _ in 0..3 {
            let sessions = feed.scan(&family(500));
            assert_eq!(sessions[&shell().id], claude().id);
            assert_eq!(bytes(&feed), normal);
        }
    }
}
