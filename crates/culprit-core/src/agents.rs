use crate::process::ProcessSample;

/// The coding agents we know, one name per line.
const AGENTS: &str = include_str!("agents.txt");

/// Goes by the path because names can mislead: macOS calls Claude Code "2.1.269" when it
/// runs from `claude/versions/2.1.269`.
pub fn is_agent(process: &ProcessSample) -> bool {
    let Some(path) = &process.path else {
        return false;
    };
    // Installed through npm, some agents are called "claude.exe" even on a Mac.
    let path = path.trim_end_matches(".exe");
    AGENTS.lines().any(|agent| {
        path.ends_with(&format!("/{agent}")) || path.contains(&format!("/{agent}/versions/"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::process::ProcessId;

    fn runs_an_agent(path: &str) -> bool {
        is_agent(&ProcessSample {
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
        })
    }

    #[test]
    fn spots_claude_however_it_was_installed() {
        assert!(runs_an_agent("/opt/homebrew/bin/claude"));
        assert!(runs_an_agent(
            "/Users/me/.local/share/claude/versions/2.1.269"
        ));
        assert!(runs_an_agent(
            "/opt/homebrew/lib/node_modules/@anthropic-ai/claude-code/bin/claude.exe"
        ));
    }

    #[test]
    fn ignores_lookalikes() {
        assert!(!runs_an_agent(
            "/Applications/Claude.app/Contents/MacOS/Claude"
        ));
        assert!(!runs_an_agent(
            "/Applications/Cursor.app/Contents/MacOS/Cursor"
        ));
        assert!(!runs_an_agent("/Users/me/code/claude/server"));
        assert!(!runs_an_agent("/Users/me/bin/not-claude"));
    }
}
