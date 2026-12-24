use culprit_core::process::{ProcessId, ProcessLimits, ProcessSample, Reading, Source};
use libproc::kinfo::KProcInfo;
use libproc::pid_rusage::{RUsageInfoV1, pidrusage};
use libproc::proc_pid::{self, kproc_info_raw};
use libproc::processes::{ProcFilter, pids_by_type};
use mach2::kern_return::KERN_SUCCESS;
use mach2::mach_time::{mach_timebase_info, mach_timebase_info_data_t};
use std::ffi::CStr;
use std::{io, ptr};

// SZOMB in macOS's <sys/proc.h>.
const ZOMBIE: i8 = 5;

/// Reads every running process. Processes that exit during the scan are left out.
pub fn scan() -> io::Result<Vec<ProcessSample>> {
    let timebase = timebase();
    let pids = pids_by_type(ProcFilter::All)?;

    let mut samples = Vec::new();
    for pid in pids {
        if let Some(sample) = read(pid as i32, timebase) {
            samples.push(sample);
        }
    }
    Ok(samples)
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

/// Reads one process, or returns `None` if it has already exited.
fn read(pid: i32, timebase: mach_timebase_info_data_t) -> Option<ProcessSample> {
    // sysctl works for every process, unlike the libproc calls below.
    let info = kproc_info_raw(pid).ok()?;

    let name = match proc_pid::name(pid) {
        Ok(name) => name,
        // Other users' processes only give the short name, up to 16 characters.
        Err(_) => KProcInfo::from(&info).comm,
    };

    let (started_awake_ns, footprint, cpu_ns, children_cpu_ns) =
        match pidrusage::<RUsageInfoV1>(pid) {
            Ok(usage) => {
                let own_ticks = usage.ri_user_time + usage.ri_system_time;
                let children_ticks = usage.ri_child_user_time + usage.ri_child_system_time;
                (
                    Some(ticks_to_ns(usage.ri_proc_start_abstime, timebase)),
                    from_rusage(usage.ri_phys_footprint),
                    from_rusage(ticks_to_ns(own_ticks, timebase)),
                    from_rusage(ticks_to_ns(children_ticks, timebase)),
                )
            }
            Err(_) => (None, None, None, None),
        };

    let start = info.kp_proc.p_un;
    Some(ProcessSample {
        id: ProcessId {
            pid,
            started_at_us: start.tv_sec as u64 * 1_000_000 + start.tv_usec as u64,
        },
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
    })
}

fn from_rusage(value: u64) -> Option<Reading> {
    Some(Reading {
        value,
        source: Source::PidRusage,
    })
}

/// macOS reports CPU time in clock ticks, not nanoseconds.
/// One tick is `numer / denom` nanoseconds: 125/3 on Apple silicon, 1/1 on Intel.
fn timebase() -> mach_timebase_info_data_t {
    let mut timebase = mach_timebase_info_data_t::default();
    // SAFETY: macOS only writes the two numbers into the struct we pass in.
    let result = unsafe { mach_timebase_info(&mut timebase) };
    assert_eq!(result, KERN_SUCCESS, "macOS should report its timebase");
    timebase
}

fn ticks_to_ns(ticks: u64, timebase: mach_timebase_info_data_t) -> u64 {
    ticks * timebase.numer as u64 / timebase.denom as u64
}
