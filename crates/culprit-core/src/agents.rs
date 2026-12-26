use crate::process::ProcessSample;

/// The coding agents we know, one name per line.
const AGENTS: &str = include_str!("agents.txt");

/// Which coding agent a program is.
///
/// Holds its place in the list, which can change between versions of Culprit. Anything saved
/// to disk has to use the name instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Agent(u8);

impl Agent {
    pub fn name(self) -> &'static str {
        AGENTS
            .lines()
            .nth(self.0.into())
            .expect("it came from the list")
    }
}

/// Finds which agent a process is running, if any.
///
/// Goes by the path because names can mislead: macOS calls Claude Code "2.1.269" when it
/// runs from `claude/versions/2.1.269`.
pub fn agent_of(process: &ProcessSample) -> Option<Agent> {
    let path = process.path.as_deref()?;
    // Installed through npm, some agents are called "claude.exe" even on a Mac.
    let path = path.trim_end_matches(".exe");
    let agent_at_end = |path: &str| {
        let (_, name) = path.rsplit_once('/')?;
        let position = AGENTS.lines().position(|agent| agent == name)?;
        Some(Agent(position.try_into().expect("the list is short")))
    };
    let mut versions = path.match_indices("/versions/");
    agent_at_end(path).or_else(|| versions.find_map(|(start, _)| agent_at_end(&path[..start])))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::process::ProcessId;

    fn agent_at(path: &str) -> Option<&'static str> {
        let agent = agent_of(&ProcessSample {
            id: ProcessId {
                pid: 60,
                started_at_us: 100,
            },
            started_awake_ns: None,
            parent_pid: 1,
            user_id: 501,
            name: "test".to_string(),
            path: Some(path.to_string()),
            zombie: false,
            footprint: None,
            cpu_ns: None,
            children_cpu_ns: None,
            scheduling: None,
        });
        agent.map(Agent::name)
    }

    #[test]
    fn spots_claude_however_it_was_installed() {
        for path in [
            "/opt/homebrew/bin/claude",
            "/Users/me/.local/share/claude/versions/2.1.269",
            "/opt/homebrew/lib/node_modules/@anthropic-ai/claude-code/bin/claude.exe",
        ] {
            assert_eq!(agent_at(path), Some("claude"));
        }
    }

    #[test]
    fn tells_every_agent_in_the_list_apart() {
        for name in AGENTS.lines() {
            assert_eq!(agent_at(&format!("/opt/homebrew/bin/{name}")), Some(name));
        }
    }

    #[test]
    fn ignores_lookalikes() {
        for path in [
            "/Applications/Claude.app/Contents/MacOS/Claude",
            "/Applications/Cursor.app/Contents/MacOS/Cursor",
            "/Users/me/code/claude/server",
            "/Users/me/bin/not-claude",
            "/Users/me/bin/claude-monitor",
        ] {
            assert_eq!(agent_at(path), None);
        }
    }
}
