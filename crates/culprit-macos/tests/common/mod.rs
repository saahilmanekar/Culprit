use culprit_core::process::Scan;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};

/// A process started for a test. It's stopped along with everything it started when this is
/// dropped, which also happens if the test panics.
pub struct Helper {
    pub child: Child,
}

impl Helper {
    pub fn start(command: &mut Command) -> Self {
        // Its own group lets us stop the processes it starts too.
        let child = command.process_group(0).spawn().unwrap();
        Self { child }
    }

    /// Keeps one core busy. If the test run itself is killed, nothing gets dropped, so macOS
    /// stops this one after 10 s of CPU time.
    #[allow(dead_code, reason = "not every test file needs it")]
    pub fn busy() -> Self {
        Self::start(
            Command::new("sh")
                .args(["-c", "ulimit -t 10; exec yes"])
                .stdout(Stdio::null()),
        )
    }
}

impl Drop for Helper {
    fn drop(&mut self) {
        // SAFETY: this only sends a signal. The group can't be anyone else's, because we
        // haven't collected its first process yet.
        unsafe { libc::kill(-(self.child.id() as i32), libc::SIGKILL) };
        let _ = self.child.wait();
    }
}

/// What the ring gives back for a scan. It only keeps what was worked out from the scheduling.
#[allow(dead_code, reason = "not every test file needs it")]
pub fn as_stored(mut scan: Scan) -> Scan {
    for process in &mut scan.processes {
        process.scheduling = None;
    }
    scan
}
