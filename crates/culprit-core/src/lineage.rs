use crate::agents::agent_of;
use crate::process::{ProcessId, ProcessSample, Reading, Source};
use std::collections::HashMap;

/// A sum over the processes we could read.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Total {
    /// `None` if we couldn't read any of them.
    pub amount: Option<u64>,
    /// How many processes the amount covers.
    pub measured: usize,
    /// How many of those `ledger` measured. If it's only some, the amount is a mix.
    pub from_ledger: usize,
}

impl Total {
    fn add(&mut self, reading: Option<Reading>) {
        if let Some(reading) = reading {
            self.amount = Some(self.amount.unwrap_or(0) + reading.value);
            self.measured += 1;
            self.from_ledger += usize::from(reading.source == Source::Ledger);
        }
    }
}

/// What one session is using right now, added up over its running processes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionTotals {
    pub processes: usize,
    pub zombies: usize,
    /// Bytes.
    pub footprint: Total,
    /// Only what the processes used themselves, not `children_cpu_ns`.
    pub cpu_ns: Total,
}

/// The processes from one scan, linked by who started whom.
///
/// It only borrows them, because copying every name and path would briefly take a lot of memory.
pub struct ProcessTree<'a> {
    by_pid: HashMap<i32, &'a ProcessSample>,
}

impl<'a> ProcessTree<'a> {
    pub fn new(samples: impl IntoIterator<Item = &'a ProcessSample>) -> Self {
        let samples = samples.into_iter();
        Self {
            by_pid: samples.map(|sample| (sample.id.pid, sample)).collect(),
        }
    }

    /// Finds the process that started `child`, if it's in the scan.
    pub fn parent_of(&self, child: &ProcessSample) -> Option<&'a ProcessSample> {
        let parent = *self.by_pid.get(&child.parent_pid)?;

        // A real parent always starts before its child. If this one didn't, the PID was
        // reused mid-scan, or it's kernel_task, which macOS lists as its own parent.
        if parent.id.started_at_us < child.id.started_at_us {
            Some(parent)
        } else {
            None
        }
    }

    /// Everyone above `process`, starting with its parent and ending at the top.
    pub fn ancestors_of(&self, process: &ProcessSample) -> Vec<&'a ProcessSample> {
        let mut ancestors = Vec::new();
        let mut current = process;
        while let Some(parent) = self.parent_of(current) {
            ancestors.push(parent);
            current = parent;
        }
        ancestors
    }

    /// Finds the coding agent whose session `process` belongs to, if there is one.
    pub fn session_root_of(&self, process: &ProcessSample) -> Option<ProcessId> {
        // Agents can start other agents, so the one closest to the top owns the session.
        for ancestor in self.ancestors_of(process).into_iter().rev() {
            if agent_of(ancestor).is_some() {
                return Some(ancestor.id);
            }
        }
        if agent_of(process).is_some() {
            Some(process.id)
        } else {
            None
        }
    }

    /// Adds up what each session is using, listed by its root.
    pub fn session_totals(&self) -> HashMap<ProcessId, SessionTotals> {
        let mut sessions: HashMap<ProcessId, SessionTotals> = HashMap::new();
        for process in self.by_pid.values() {
            let Some(root) = self.session_root_of(process) else {
                continue;
            };
            let totals = sessions.entry(root).or_default();
            totals.processes += 1;
            if process.zombie {
                totals.zombies += 1;
            }
            totals.footprint.add(process.footprint);
            totals.cpu_ns.add(process.cpu_ns);
        }
        sessions
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn process(name: &str, pid: i32, parent_pid: i32, started_at_us: u64) -> ProcessSample {
        ProcessSample {
            id: ProcessId { pid, started_at_us },
            started_awake_ns: None,
            parent_pid,
            user_id: 501,
            name: name.to_string(),
            path: None,
            zombie: false,
            footprint: None,
            cpu_ns: None,
            children_cpu_ns: None,
            scheduling: None,
        }
    }

    fn agent(pid: i32, parent_pid: i32, started_at_us: u64) -> ProcessSample {
        ProcessSample {
            path: Some("/opt/homebrew/bin/claude".to_string()),
            ..process("claude", pid, parent_pid, started_at_us)
        }
    }

    fn reading(value: u64) -> Option<Reading> {
        Some(Reading {
            value,
            source: Source::PidRusage,
        })
    }

    fn using(footprint: u64, cpu_ns: u64, process: ProcessSample) -> ProcessSample {
        ProcessSample {
            footprint: reading(footprint),
            cpu_ns: reading(cpu_ns),
            ..process
        }
    }

    #[test]
    fn finds_the_right_parent() {
        let launchd = process("launchd", 1, 0, 100);
        let zsh = process("zsh", 50, 1, 200);
        let claude = process("claude", 60, 50, 300);
        let node = process("node", 70, 60, 400);
        let tree = ProcessTree::new([&launchd, &node, &claude, &zsh]);

        assert_eq!(tree.parent_of(&node), Some(&claude));
        assert_eq!(tree.parent_of(&claude), Some(&zsh));
        assert_eq!(tree.parent_of(&zsh), Some(&launchd));
    }

    #[test]
    fn rejects_a_parent_that_started_after_its_child() {
        let node = process("node", 70, 60, 400);
        let reused_pid = process("Safari", 60, 1, 500);
        let tree = ProcessTree::new([&node, &reused_pid]);

        assert_eq!(tree.parent_of(&node), None);
    }

    #[test]
    fn kernel_task_has_no_parent() {
        let kernel_task = process("kernel_task", 0, 0, 100);
        let tree = ProcessTree::new([&kernel_task]);

        assert_eq!(tree.parent_of(&kernel_task), None);
    }

    #[test]
    fn lists_ancestors_from_parent_to_top() {
        let kernel_task = process("kernel_task", 0, 0, 50);
        let launchd = process("launchd", 1, 0, 100);
        let zsh = process("zsh", 50, 1, 200);
        let claude = process("claude", 60, 50, 300);
        let node = process("node", 70, 60, 400);
        let unrelated = process("Safari", 80, 1, 150);
        let tree = ProcessTree::new([&kernel_task, &launchd, &zsh, &claude, &node, &unrelated]);

        assert_eq!(
            tree.ancestors_of(&node),
            [&claude, &zsh, &launchd, &kernel_task]
        );
    }

    #[test]
    fn ancestors_stop_at_a_reused_pid() {
        let launchd = process("launchd", 1, 0, 100);
        let claude = process("claude", 60, 50, 300);
        let node = process("node", 70, 60, 400);
        let reused_pid = process("Safari", 50, 1, 500);
        let tree = ProcessTree::new([&launchd, &claude, &node, &reused_pid]);

        assert_eq!(tree.ancestors_of(&node), [&claude]);
    }

    #[test]
    fn session_root_is_the_agent() {
        let launchd = process("launchd", 1, 0, 100);
        let terminal = process("Terminal", 40, 1, 200);
        let claude = agent(60, 40, 300);
        let zsh = process("zsh", 65, 60, 400);
        let node = process("node", 70, 65, 500);
        let tree = ProcessTree::new([&launchd, &terminal, &claude, &zsh, &node]);

        assert_eq!(tree.session_root_of(&node), Some(claude.id));
        assert_eq!(tree.session_root_of(&claude), Some(claude.id));
        assert_eq!(tree.session_root_of(&terminal), None);
    }

    #[test]
    fn nested_agents_belong_to_the_top_one() {
        let launchd = process("launchd", 1, 0, 100);
        let top = agent(60, 1, 200);
        let nested = agent(70, 60, 300);
        let node = process("node", 80, 70, 400);
        let tree = ProcessTree::new([&launchd, &top, &nested, &node]);

        assert_eq!(tree.session_root_of(&node), Some(top.id));
        assert_eq!(tree.session_root_of(&nested), Some(top.id));
    }

    #[test]
    fn adds_up_a_session() {
        let claude = using(400, 10, agent(60, 1, 200));
        let zsh = using(5, 1, process("zsh", 65, 60, 300));
        let node = using(900, 30, process("node", 70, 65, 400));
        let chrome = using(3_000, 500, process("Google Chrome", 80, 1, 150));
        let tree = ProcessTree::new([&claude, &zsh, &node, &chrome]);

        let expected = SessionTotals {
            processes: 3,
            zombies: 0,
            footprint: Total {
                amount: Some(1_305),
                measured: 3,
                from_ledger: 0,
            },
            cpu_ns: Total {
                amount: Some(41),
                measured: 3,
                from_ledger: 0,
            },
        };
        assert_eq!(
            tree.session_totals(),
            HashMap::from([(claude.id, expected)])
        );
    }

    #[test]
    fn a_total_says_how_much_of_it_came_from_ledger() {
        let claude = using(400, 10, agent(60, 1, 200));
        let mut sudo = using(900, 30, process("sudo", 65, 60, 300));
        sudo.footprint.as_mut().unwrap().source = Source::Ledger;
        sudo.cpu_ns = None;
        let tree = ProcessTree::new([&claude, &sudo]);

        let totals = &tree.session_totals()[&claude.id];
        let mixed = Total {
            amount: Some(1_300),
            measured: 2,
            from_ledger: 1,
        };
        assert_eq!(totals.footprint, mixed);
        assert_eq!((totals.cpu_ns.measured, totals.cpu_ns.from_ledger), (1, 0));
    }

    #[test]
    fn sessions_stay_separate() {
        let first = using(400, 10, agent(60, 1, 200));
        let first_node = using(900, 30, process("node", 61, 60, 300));
        let second = using(500, 20, agent(70, 1, 250));
        let second_node = using(100, 5, process("node", 71, 70, 350));
        let tree = ProcessTree::new([&first, &first_node, &second, &second_node]);

        let totals = tree.session_totals();
        assert_eq!(totals.len(), 2);
        assert_eq!(totals[&first.id].footprint.amount, Some(1_300));
        assert_eq!(totals[&second.id].footprint.amount, Some(600));
    }

    #[test]
    fn counts_zombies() {
        let claude = using(400, 10, agent(60, 1, 200));
        let zombie = ProcessSample {
            zombie: true,
            ..process("node", 70, 60, 300)
        };
        let tree = ProcessTree::new([&claude, &zombie]);

        let totals = &tree.session_totals()[&claude.id];
        assert_eq!(totals.processes, 2);
        assert_eq!(totals.zombies, 1);
        assert_eq!(totals.footprint.measured, 1);
    }

    #[test]
    fn says_how_much_of_a_session_was_measured() {
        let claude = using(400, 10, agent(60, 1, 200));
        let zsh = using(5, 1, process("zsh", 65, 60, 300));
        let node = using(900, 30, process("node", 70, 65, 400));
        let git = using(20, 2, process("git", 75, 65, 500));
        let unreadable = process("sudo", 80, 65, 600);
        let tree = ProcessTree::new([&claude, &zsh, &node, &git, &unreadable]);

        let expected = SessionTotals {
            processes: 5,
            zombies: 0,
            footprint: Total {
                amount: Some(1_325),
                measured: 4,
                from_ledger: 0,
            },
            cpu_ns: Total {
                amount: Some(43),
                measured: 4,
                from_ledger: 0,
            },
        };
        assert_eq!(tree.session_totals()[&claude.id], expected);
    }

    #[test]
    fn unreadable_session_is_unknown_not_zero() {
        let claude = agent(60, 1, 200);
        let node = process("node", 70, 60, 300);
        let tree = ProcessTree::new([&claude, &node]);

        let totals = &tree.session_totals()[&claude.id];
        assert_eq!(totals.processes, 2);
        assert_eq!(totals.footprint.amount, None);
        assert_eq!(totals.footprint.measured, 0);
        assert_eq!(totals.cpu_ns.amount, None);
        assert_eq!(totals.cpu_ns.measured, 0);
    }

    #[test]
    fn counts_memory_and_cpu_separately() {
        let claude = using(400, 10, agent(60, 1, 200));
        let no_cpu = ProcessSample {
            cpu_ns: None,
            ..using(900, 0, process("node", 70, 60, 300))
        };
        let also_no_cpu = ProcessSample {
            cpu_ns: None,
            ..using(50, 0, process("git", 75, 60, 350))
        };
        let no_memory = ProcessSample {
            footprint: None,
            ..using(0, 30, process("zsh", 80, 60, 400))
        };
        let tree = ProcessTree::new([&claude, &no_cpu, &also_no_cpu, &no_memory]);

        let totals = &tree.session_totals()[&claude.id];
        assert_eq!(totals.footprint.amount, Some(1_350));
        assert_eq!(totals.footprint.measured, 3);
        assert_eq!(totals.cpu_ns.amount, Some(40));
        assert_eq!(totals.cpu_ns.measured, 2);
    }

    #[test]
    fn zero_is_different_from_unavailable() {
        let zero_memory = ProcessSample {
            footprint: reading(0),
            ..agent(60, 1, 200)
        };
        let zero_cpu = ProcessSample {
            cpu_ns: reading(0),
            ..agent(70, 1, 300)
        };
        let tree = ProcessTree::new([&zero_memory, &zero_cpu]);

        let zero = Total {
            amount: Some(0),
            measured: 1,
            from_ledger: 0,
        };
        let unavailable = Total {
            amount: None,
            measured: 0,
            from_ledger: 0,
        };
        let totals = tree.session_totals();
        assert_eq!(totals[&zero_memory.id].footprint, zero);
        assert_eq!(totals[&zero_memory.id].cpu_ns, unavailable);
        assert_eq!(totals[&zero_cpu.id].footprint, unavailable);
        assert_eq!(totals[&zero_cpu.id].cpu_ns, zero);
    }

    #[test]
    fn childrens_cpu_stays_out_of_the_total() {
        let claude = ProcessSample {
            children_cpu_ns: reading(5_000),
            scheduling: None,
            ..using(400, 10, agent(60, 1, 200))
        };
        let tree = ProcessTree::new([&claude]);

        assert_eq!(tree.session_totals()[&claude.id].cpu_ns.amount, Some(10));
    }
}
