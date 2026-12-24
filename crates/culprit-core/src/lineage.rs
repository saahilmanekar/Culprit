use crate::agents::is_agent;
use crate::process::{ProcessId, ProcessSample};
use std::collections::HashMap;

/// What one session is using right now, added up over its running processes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionTotals {
    pub processes: usize,
    pub zombies: usize,
    /// Processes whose usage we could read. The totals only cover these.
    pub measured: usize,
    /// Bytes, or `None` if we couldn't read any process.
    pub footprint: Option<u64>,
    /// `None` if we couldn't read any process.
    pub cpu_ns: Option<u64>,
}

/// The processes from one scan, linked by who started whom.
pub struct ProcessTree {
    by_pid: HashMap<i32, ProcessSample>,
}

impl ProcessTree {
    pub fn new(samples: Vec<ProcessSample>) -> Self {
        let mut by_pid = HashMap::new();
        for sample in samples {
            by_pid.insert(sample.id.pid, sample);
        }
        Self { by_pid }
    }

    /// Finds the process that started `child`, if it's in the scan.
    pub fn parent_of(&self, child: &ProcessSample) -> Option<&ProcessSample> {
        let parent = self.by_pid.get(&child.parent_pid)?;

        // A real parent always starts before its child. If this one didn't, the PID was
        // reused mid-scan, or it's kernel_task, which macOS lists as its own parent.
        if parent.id.started_at_us < child.id.started_at_us {
            Some(parent)
        } else {
            None
        }
    }

    /// Everyone above `process`, starting with its parent and ending at the top.
    pub fn ancestors_of(&self, process: &ProcessSample) -> Vec<&ProcessSample> {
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
            if is_agent(ancestor) {
                return Some(ancestor.id);
            }
        }
        if is_agent(process) {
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
            if let Some(footprint) = process.footprint {
                totals.measured += 1;
                totals.footprint = Some(totals.footprint.unwrap_or(0) + footprint);
            }
            if let Some(cpu_ns) = process.cpu_ns {
                totals.cpu_ns = Some(totals.cpu_ns.unwrap_or(0) + cpu_ns);
            }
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
            parent_pid,
            user_id: 501,
            name: name.to_string(),
            path: None,
            zombie: false,
            footprint: None,
            cpu_ns: None,
        }
    }

    fn agent(pid: i32, parent_pid: i32, started_at_us: u64) -> ProcessSample {
        ProcessSample {
            path: Some("/opt/homebrew/bin/claude".to_string()),
            ..process("claude", pid, parent_pid, started_at_us)
        }
    }

    fn using(footprint: u64, cpu_ns: u64, process: ProcessSample) -> ProcessSample {
        ProcessSample {
            footprint: Some(footprint),
            cpu_ns: Some(cpu_ns),
            ..process
        }
    }

    #[test]
    fn finds_the_right_parent() {
        let launchd = process("launchd", 1, 0, 100);
        let zsh = process("zsh", 50, 1, 200);
        let claude = process("claude", 60, 50, 300);
        let node = process("node", 70, 60, 400);
        let tree = ProcessTree::new(vec![
            launchd.clone(),
            node.clone(),
            claude.clone(),
            zsh.clone(),
        ]);

        assert_eq!(tree.parent_of(&node), Some(&claude));
        assert_eq!(tree.parent_of(&claude), Some(&zsh));
        assert_eq!(tree.parent_of(&zsh), Some(&launchd));
    }

    #[test]
    fn rejects_a_parent_that_started_after_its_child() {
        let node = process("node", 70, 60, 400);
        let reused_pid = process("Safari", 60, 1, 500);
        let tree = ProcessTree::new(vec![node.clone(), reused_pid]);

        assert_eq!(tree.parent_of(&node), None);
    }

    #[test]
    fn kernel_task_has_no_parent() {
        let kernel_task = process("kernel_task", 0, 0, 100);
        let tree = ProcessTree::new(vec![kernel_task.clone()]);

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
        let tree = ProcessTree::new(vec![
            kernel_task.clone(),
            launchd.clone(),
            zsh.clone(),
            claude.clone(),
            node.clone(),
            unrelated,
        ]);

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
        let tree = ProcessTree::new(vec![launchd, claude.clone(), node.clone(), reused_pid]);

        assert_eq!(tree.ancestors_of(&node), [&claude]);
    }

    #[test]
    fn session_root_is_the_agent() {
        let launchd = process("launchd", 1, 0, 100);
        let terminal = process("Terminal", 40, 1, 200);
        let claude = agent(60, 40, 300);
        let zsh = process("zsh", 65, 60, 400);
        let node = process("node", 70, 65, 500);
        let tree = ProcessTree::new(vec![
            launchd,
            terminal.clone(),
            claude.clone(),
            zsh,
            node.clone(),
        ]);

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
        let tree = ProcessTree::new(vec![launchd, top.clone(), nested.clone(), node.clone()]);

        assert_eq!(tree.session_root_of(&node), Some(top.id));
        assert_eq!(tree.session_root_of(&nested), Some(top.id));
    }

    #[test]
    fn adds_up_a_session() {
        let claude = using(400, 10, agent(60, 1, 200));
        let zsh = using(5, 1, process("zsh", 65, 60, 300));
        let node = using(900, 30, process("node", 70, 65, 400));
        let chrome = using(3_000, 500, process("Google Chrome", 80, 1, 150));
        let tree = ProcessTree::new(vec![claude.clone(), zsh, node, chrome]);

        let expected = SessionTotals {
            processes: 3,
            zombies: 0,
            measured: 3,
            footprint: Some(1_305),
            cpu_ns: Some(41),
        };
        assert_eq!(
            tree.session_totals(),
            HashMap::from([(claude.id, expected)])
        );
    }

    #[test]
    fn sessions_stay_separate() {
        let first = using(400, 10, agent(60, 1, 200));
        let first_node = using(900, 30, process("node", 61, 60, 300));
        let second = using(500, 20, agent(70, 1, 250));
        let second_node = using(100, 5, process("node", 71, 70, 350));
        let tree = ProcessTree::new(vec![first.clone(), first_node, second.clone(), second_node]);

        let totals = tree.session_totals();
        assert_eq!(totals.len(), 2);
        assert_eq!(totals[&first.id].footprint, Some(1_300));
        assert_eq!(totals[&second.id].footprint, Some(600));
    }

    #[test]
    fn counts_zombies() {
        let claude = using(400, 10, agent(60, 1, 200));
        let zombie = ProcessSample {
            zombie: true,
            ..process("node", 70, 60, 300)
        };
        let tree = ProcessTree::new(vec![claude.clone(), zombie]);

        let totals = &tree.session_totals()[&claude.id];
        assert_eq!(totals.processes, 2);
        assert_eq!(totals.zombies, 1);
        assert_eq!(totals.measured, 1);
    }

    #[test]
    fn says_how_much_of_a_session_was_measured() {
        let claude = using(400, 10, agent(60, 1, 200));
        let zsh = using(5, 1, process("zsh", 65, 60, 300));
        let node = using(900, 30, process("node", 70, 65, 400));
        let git = using(20, 2, process("git", 75, 65, 500));
        let unreadable = process("sudo", 80, 65, 600);
        let tree = ProcessTree::new(vec![claude.clone(), zsh, node, git, unreadable]);

        let expected = SessionTotals {
            processes: 5,
            zombies: 0,
            measured: 4,
            footprint: Some(1_325),
            cpu_ns: Some(43),
        };
        assert_eq!(tree.session_totals()[&claude.id], expected);
    }

    #[test]
    fn unreadable_session_is_unknown_not_zero() {
        let claude = agent(60, 1, 200);
        let node = process("node", 70, 60, 300);
        let tree = ProcessTree::new(vec![claude.clone(), node]);

        let totals = &tree.session_totals()[&claude.id];
        assert_eq!(totals.processes, 2);
        assert_eq!(totals.measured, 0);
        assert_eq!(totals.footprint, None);
        assert_eq!(totals.cpu_ns, None);
    }
}
