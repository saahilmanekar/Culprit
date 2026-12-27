use crate::clock;
use crate::ledger::{self, Amounts, Ledger};
use culprit_core::process::{
    ProcessId, ProcessLimits, ProcessSample, Reading, Scan, Scheduling, Source,
};
use libproc::kinfo::{KProcInfo, KinfoProc};
use libproc::pid_rusage::{RUsageInfoV4, pidrusage};
use libproc::proc_pid::{self, kproc_info_raw};
use mach2::kern_return::KERN_SUCCESS;
use mach2::mach_time::{mach_timebase_info, mach_timebase_info_data_t};
use std::collections::HashMap;
use std::ffi::CStr;
use std::num::NonZeroU32;
use std::time::{Duration, Instant};
use std::{io, ptr};

// SZOMB in macOS's <sys/proc.h>.
const ZOMBIE: i8 = 5;

/// How many processes to make room for. If there are more, we try the next size.
const LIST_SIZES: [usize; 4] = [1_000, 4_000, 16_000, 64_000];

/// Reads every running process. It learns whether `ledger` can be trusted as it goes, so keep
/// using the same one.
pub struct Scanner {
    ledger: Ledger,
}

impl Scanner {
    pub fn new() -> Self {
        let ledger = Ledger::open(ledger::CALL);
        Self { ledger }
    }

    pub fn scan(&mut self) -> io::Result<Scan> {
        scan_with(&mut self.ledger)
    }
}

impl Default for Scanner {
    fn default() -> Self {
        Self::new()
    }
}

/// Reads every running process, without `ledger`. Other users' processes have no readings.
pub fn scan() -> io::Result<Scan> {
    scan_with(&mut Ledger::unavailable())
}

fn scan_with(ledger: &mut Ledger) -> io::Result<Scan> {
    // This clock pauses during sleep, like the awake clock.
    let started = Instant::now();
    let time = clock::now().ok_or_else(|| io::Error::other("couldn't read the clocks"))?;
    let core_count = check_core_count(read_setting(c"hw.logicalcpu")?)?;
    let timebase = timebase();

    // List everything before reading any usage, so a child that's missing from the list has
    // already added its CPU to its parent's counter.
    let mut listed = list()?;
    sort_parents_first(&mut listed);

    let ledger_state = ledger.state();
    ledger.start_scan(started);
    let mut processes = Vec::new();
    let mut exited_during = Vec::new();
    for info in &listed {
        match read(info, timebase, ledger) {
            Some(sample) => processes.push(sample),
            None => exited_during.push(id_from(info)),
        }
    }
    ledger.finish_scan(started);
    Ok(Scan {
        time,
        took: started.elapsed(),
        core_count,
        processes,
        exited_during,
        ledger: ledger_state,
    })
}

/// Without a real core count, we couldn't tell possible CPU amounts from impossible ones.
fn check_core_count(count: u32) -> io::Result<NonZeroU32> {
    NonZeroU32::new(count).ok_or_else(|| io::Error::other("macOS said it has no cores"))
}

fn list() -> io::Result<Vec<KinfoProc>> {
    for room in LIST_SIZES {
        if let Some(listed) = list_up_to(room)? {
            return check_complete(listed);
        }
    }
    Err(io::Error::other("there are too many processes to list"))
}

/// We're always running, so a list without us can't be right. This also turns away an empty
/// one, which would look like every process had exited.
fn check_complete(listed: Vec<KinfoProc>) -> io::Result<Vec<KinfoProc>> {
    let own_pid = std::process::id() as i32;
    if listed.iter().any(|info| info.kp_proc.p_pid == own_pid) {
        Ok(listed)
    } else {
        Err(io::Error::other("macOS gave us an incomplete process list"))
    }
}

/// Lists every process with one call to macOS, or returns `None` if there are more than
/// `room`. Unlike libproc, sysctl also works for other users' processes.
fn list_up_to(room: usize) -> io::Result<Option<Vec<KinfoProc>>> {
    let mut query = [libc::CTL_KERN, libc::KERN_PROC, libc::KERN_PROC_ALL];
    let mut listed: Vec<KinfoProc> = Vec::with_capacity(room);
    let mut size = room * size_of::<KinfoProc>();
    // SAFETY: macOS writes at most `size` bytes into `listed`, which has that much room.
    let result = unsafe {
        libc::sysctl(
            query.as_mut_ptr(),
            query.len() as u32,
            listed.as_mut_ptr().cast(),
            &mut size,
            ptr::null_mut(),
            0,
        )
    };
    if result != 0 {
        let error = io::Error::last_os_error();
        return match error.raw_os_error() {
            Some(libc::ENOMEM) => Ok(None),
            _ => Err(error),
        };
    }
    if !size.is_multiple_of(size_of::<KinfoProc>()) {
        return Err(io::Error::other("macOS changed its process records"));
    }
    // SAFETY: macOS filled in `size` bytes, and any bytes are a valid `KinfoProc`.
    unsafe { listed.set_len(size / size_of::<KinfoProc>()) };
    Ok(Some(listed))
}

/// Puts parents before their children. If we read a child first, it could exit before we got
/// to its parent, and we'd see its CPU in both.
fn sort_parents_first(listed: &mut [KinfoProc]) {
    let parents: HashMap<i32, i32> = listed
        .iter()
        .map(|info| (info.kp_proc.p_pid, info.kp_eproc.e_ppid))
        .collect();
    listed.sort_by_cached_key(|info| {
        let mut pid = info.kp_proc.p_pid;
        let mut depth = 0;
        // kernel_task is its own parent.
        while let Some(&parent) = parents.get(&pid)
            && parent != pid
            && depth < parents.len()
        {
            pid = parent;
            depth += 1;
        }
        depth
    });
}

/// What this program has used since it started.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OwnUsage {
    pub cpu: Duration,
    /// In bytes, like the next two.
    pub footprint: u64,
    pub highest_footprint: u64,
    /// What it wrote to files. The SSD itself can write less or more than that. We don't use
    /// `ri_diskio_byteswritten`, because it misses what macOS writes to the disk later.
    pub logical_writes: u64,
}

pub fn own_usage() -> Option<OwnUsage> {
    let usage = pidrusage::<RUsageInfoV4>(std::process::id() as i32).ok()?;
    let ticks = usage.ri_user_time + usage.ri_system_time;
    Some(OwnUsage {
        cpu: Duration::from_nanos(ticks_to_ns(ticks, timebase())),
        footprint: usage.ri_phys_footprint,
        highest_footprint: usage.ri_lifetime_max_phys_footprint,
        logical_writes: usage.ri_logical_writes,
    })
}

/// The user this program runs as.
pub fn user_id() -> u32 {
    // SAFETY: this only returns a number, and it can't fail.
    unsafe { libc::geteuid() }
}

/// Reads how many processes macOS allows at once.
pub fn limits() -> io::Result<ProcessLimits> {
    Ok(ProcessLimits {
        total: read_setting(c"kern.maxproc")?,
        per_user: read_setting(c"kern.maxprocperuid")?,
    })
}

/// Reads a macOS setting that is a single 4-byte number.
pub(crate) fn read_setting(name: &CStr) -> io::Result<u32> {
    let mut value: u32 = 0;
    let mut size = size_of::<u32>();
    // SAFETY: macOS writes at most `size` bytes into `value`, which is that big.
    let result = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            (&raw mut value).cast(),
            &mut size,
            ptr::null_mut(),
            0,
        )
    };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(value)
}

fn id_from(info: &KinfoProc) -> ProcessId {
    let start = info.kp_proc.p_un;
    ProcessId {
        pid: info.kp_proc.p_pid,
        started_at_us: start.tv_sec as u64 * 1_000_000 + start.tv_usec as u64,
    }
}

/// Reads one process, or returns `None` if it has exited since it was listed.
fn read(
    info: &KinfoProc,
    timebase: mach_timebase_info_data_t,
    ledger: &mut Ledger,
) -> Option<ProcessSample> {
    let pid = info.kp_proc.p_pid;
    let usage = rusage(pid);
    let name = match &usage {
        // Asking for the full name would fail too.
        Err(error) if is_hidden(error) => None,
        _ => proc_pid::name(pid).ok(),
    };
    let name = match name {
        Some(mut name) => {
            // libproc reserves 4 KB for every name. Keeping all that for each process more than
            // doubled the daemon's memory.
            name.shrink_to_fit();
            name
        }
        // Other users' processes only give the short name, up to 16 characters.
        None => KProcInfo::from(info).comm,
    };

    let (started_awake_ns, footprint, cpu_ns, children_cpu_ns, scheduling) = match usage {
        Ok(usage) => {
            let own_ticks = usage.ri_user_time + usage.ri_system_time;
            let children_ticks = usage.ri_child_user_time + usage.ri_child_system_time;
            let low_priority_ticks = usage.ri_cpu_time_qos_background
                + usage.ri_cpu_time_qos_maintenance
                + usage.ri_cpu_time_qos_utility;
            let own_ns = ticks_to_ns(own_ticks, timebase);
            // Right away, so there's little time for anything to change in between.
            ledger.compare(
                id_from(info),
                Amounts {
                    footprint: usage.ri_phys_footprint,
                    cpu_ns: own_ns,
                },
            );
            (
                Some(ticks_to_ns(usage.ri_proc_start_abstime, timebase)),
                from_rusage(usage.ri_phys_footprint),
                from_rusage(own_ns),
                from_rusage(ticks_to_ns(children_ticks, timebase)),
                Some(Scheduling {
                    runnable_ns: ticks_to_ns(usage.ri_runnable_time, timebase),
                    low_priority_ns: ticks_to_ns(low_priority_ticks, timebase),
                }),
            )
        }
        Err(error) if is_hidden(&error) => {
            let (footprint, cpu_ns) = ledger.trusted(pid);
            let reading = |value| Reading {
                value,
                source: Source::Ledger,
            };
            (
                None,
                footprint.map(reading),
                cpu_ns.map(reading),
                None,
                None,
            )
        }
        Err(error) if still_there(&error, pid) => (None, None, None, None, None),
        Err(_) => return None,
    };

    Some(ProcessSample {
        id: id_from(info),
        started_awake_ns,
        parent_pid: info.kp_eproc.e_ppid,
        // The per-user process limit counts by real user ID.
        user_id: info.kp_eproc.e_pcred.p_ruid,
        name,
        path: proc_pid::pidpath(pid).ok(),
        zombie: info.kp_proc.p_stat == ZOMBIE,
        footprint,
        cpu_ns,
        children_cpu_ns,
        scheduling,
    })
}

/// Like libproc's `pidrusage`, but keeps macOS's error code.
fn rusage(pid: i32) -> io::Result<libc::rusage_info_v4> {
    // SAFETY: it only holds numbers, so all zeros is a valid value.
    let mut usage: libc::rusage_info_v4 = unsafe { std::mem::zeroed() };
    // SAFETY: with this version number, macOS writes one `rusage_info_v4` into `usage`.
    let result =
        unsafe { libc::proc_pid_rusage(pid, libc::RUSAGE_INFO_V4, (&raw mut usage).cast()) };
    if result == 0 {
        Ok(usage)
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Whether macOS won't let us see this process, because it's another user's.
fn is_hidden(error: &io::Error) -> bool {
    error.raw_os_error() == Some(libc::EPERM)
}

/// Whether a process is still running after we couldn't read its usage. If it's hidden, it has
/// to be there. For any other error we ask again, because it could mean anything.
fn still_there(error: &io::Error, pid: i32) -> bool {
    is_hidden(error) || kproc_info_raw(pid).is_ok()
}

fn from_rusage(value: u64) -> Option<Reading> {
    Some(Reading {
        value,
        source: Source::PidRusage,
    })
}

/// macOS reports CPU time in clock ticks, not nanoseconds.
/// One tick is `numer / denom` nanoseconds: 125/3 on Apple silicon, 1/1 on Intel.
pub(crate) fn timebase() -> mach_timebase_info_data_t {
    let mut timebase = mach_timebase_info_data_t::default();
    // SAFETY: macOS only writes the two numbers into the struct we pass in.
    let result = unsafe { mach_timebase_info(&mut timebase) };
    assert_eq!(result, KERN_SUCCESS, "macOS should report its timebase");
    timebase
}

fn ticks_to_ns(ticks: u64, timebase: mach_timebase_info_data_t) -> u64 {
    ticks * timebase.numer as u64 / timebase.denom as u64
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    #[test]
    fn a_list_that_does_not_fit_is_not_cut_short() {
        assert!(list_up_to(10).unwrap().is_none());
        assert!(list().unwrap().len() > 10);
    }

    // Skipping the second question depends on macOS using these errors.
    #[test]
    fn usage_errors_tell_hidden_and_gone_processes_apart() {
        let own_pid = std::process::id() as i32;
        assert!(rusage(own_pid).unwrap().ri_phys_footprint > 0);
        // launchd belongs to root.
        assert!(is_hidden(&rusage(1).unwrap_err()));

        let mut child = Command::new("true").spawn().unwrap();
        child.wait().unwrap();
        let gone = child.id() as i32;
        let error = rusage(gone).unwrap_err();
        assert!(!is_hidden(&error));
        assert!(!still_there(&error, gone));
    }

    #[test]
    fn any_other_usage_error_is_checked() {
        let own_pid = std::process::id() as i32;
        let mut child = Command::new("true").spawn().unwrap();
        child.wait().unwrap();
        for code in [libc::ESRCH, libc::EINVAL, libc::EIO] {
            let error = io::Error::from_raw_os_error(code);
            assert!(still_there(&error, own_pid));
            assert!(!still_there(&error, child.id() as i32));
        }
    }

    #[test]
    fn a_missing_or_zero_core_count_is_an_error() {
        assert!(read_setting(c"hw.no_such_setting").is_err());
        assert!(check_core_count(0).is_err());
        assert_eq!(check_core_count(10).unwrap().get(), 10);
    }

    #[test]
    fn an_empty_or_incomplete_list_is_an_error() {
        assert!(check_complete(Vec::new()).is_err());

        let mut listed = list().unwrap();
        let own_pid = std::process::id() as i32;
        listed.retain(|info| info.kp_proc.p_pid != own_pid);
        assert!(!listed.is_empty());
        assert!(check_complete(listed).is_err());
    }
}
