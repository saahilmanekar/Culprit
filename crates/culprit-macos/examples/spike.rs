use culprit_core::process::ProcessId;
use libproc::kinfo::KProcInfo;
use libproc::pid_rusage::{RUsageInfoV0, pidrusage};
use libproc::proc_pid::{self, kproc_info_raw};
use libproc::processes::{ProcFilter, pids_by_type};
use mach2::host_info::HOST_VM_INFO64_COUNT;
use mach2::kern_return::KERN_SUCCESS;
use mach2::mach_host::host_statistics64;
use mach2::mach_init::mach_host_self;
use mach2::mach_time::{mach_timebase_info, mach_timebase_info_data_t};
use mach2::vm_page_size::vm_page_size;
use mach2::vm_statistics::vm_statistics64_data_t;
use std::time::Instant;

// SZOMB in macOS's <sys/proc.h>.
const ZOMBIE: i8 = 5;
// HOST_VM_INFO64 in macOS's <mach/host_info.h>. mach2 doesn't define it.
const HOST_VM_INFO64: i32 = 4;
// Activity Monitor counts a megabyte as 1024 × 1024 bytes.
const MB: u64 = 1024 * 1024;

/// macOS reports CPU time in clock ticks, not nanoseconds.
/// One tick is `numer / denom` nanoseconds: 125/3 on Apple silicon, 1/1 on Intel.
fn timebase() -> mach_timebase_info_data_t {
    let mut timebase = mach_timebase_info_data_t::default();
    // SAFETY: macOS only writes the two numbers into the struct we pass in.
    let result = unsafe { mach_timebase_info(&mut timebase) };
    assert_eq!(result, KERN_SUCCESS, "macOS should report its timebase");
    timebase
}

/// Total CPU time a process has used, in nanoseconds.
fn cpu_ns(usage: &RUsageInfoV0, timebase: mach_timebase_info_data_t) -> u64 {
    let ticks = usage.ri_user_time + usage.ri_system_time;
    ticks * timebase.numer as u64 / timebase.denom as u64
}

/// System-wide memory counters, in pages, and the page size in bytes.
fn vm_stats() -> (vm_statistics64_data_t, u64) {
    let mut stats = vm_statistics64_data_t::default();
    let mut count = HOST_VM_INFO64_COUNT;
    // SAFETY: macOS writes at most `count` integers into `stats`, which holds that many.
    let result = unsafe {
        host_statistics64(
            mach_host_self(),
            HOST_VM_INFO64,
            (&raw mut stats).cast(),
            &mut count,
        )
    };
    assert_eq!(result, KERN_SUCCESS, "macOS should report memory stats");
    // SAFETY: macOS sets the page size before the program starts and never changes it.
    let page_size = unsafe { vm_page_size } as u64;
    (stats, page_size)
}

fn main() {
    let timebase = timebase();
    let scan_started = Instant::now();
    let pids = pids_by_type(ProcFilter::All).expect("macOS should always list processes");
    println!("{} processes", pids.len());

    let mut unreadable = 0;
    let mut zombies = 0;
    let mut no_usage = 0;
    let mut visible_bytes = 0;

    for pid in pids {
        // The process may have exited since we listed it.
        let info = match kproc_info_raw(pid as i32) {
            Ok(info) => info,
            Err(_) => {
                unreadable += 1;
                continue;
            }
        };

        let name = match proc_pid::name(pid as i32) {
            Ok(name) => name,
            // Other users' processes only give the short name, up to 16 characters.
            Err(_) => KProcInfo::from(&info).comm,
        };

        let start = info.kp_proc.p_un;
        let id = ProcessId {
            pid: info.kp_proc.p_pid,
            started_at_us: start.tv_sec as u64 * 1_000_000 + start.tv_usec as u64,
        };
        let parent = info.kp_eproc.e_ppid;
        let zombie = info.kp_proc.p_stat == ZOMBIE;
        if zombie {
            zombies += 1;
        }

        let (memory, cpu) = match pidrusage::<RUsageInfoV0>(pid as i32) {
            Ok(usage) => {
                // Footprint is the memory figure Activity Monitor shows in its Memory column.
                visible_bytes += usage.ri_phys_footprint;
                (
                    format!("{} MB", usage.ri_phys_footprint / MB),
                    format!("{:.1} s", cpu_ns(&usage, timebase) as f64 / 1e9),
                )
            }
            Err(_) => {
                no_usage += 1;
                (String::from("unavailable"), String::from("unavailable"))
            }
        };

        println!(
            "{:>6}  parent {:>6}  started {}  zombie {:<5}  memory {:>11}  cpu {:>11}  {name}",
            id.pid, parent, id.started_at_us, zombie, memory, cpu
        );
    }
    let scan_time = scan_started.elapsed();

    println!("unreadable: {unreadable}, zombies: {zombies}");
    println!("memory and CPU unavailable for {no_usage} processes");

    let (stats, page_size) = vm_stats();
    let app = (stats.internal_page_count - stats.purgeable_count) as u64 * page_size;
    let wired = stats.wire_count as u64 * page_size;
    let compressed_stored = stats.compressor_page_count as u64 * page_size;
    let compressed_original = stats.total_uncompressed_pages_in_compressor * page_size;

    // Activity Monitor's "Memory Used".
    println!(
        "memory used {} MB: app {} + wired {} + compressed {}",
        (app + wired + compressed_stored) / MB,
        app / MB,
        wired / MB,
        compressed_stored / MB
    );

    // Footprint counts compressed memory at its original size, so compare against that.
    let process_memory = app + compressed_original;
    let unattributed = process_memory.saturating_sub(visible_bytes);
    println!(
        "visible {} of {} MB of process memory ({:.0}%), unattributed {} MB",
        visible_bytes / MB,
        process_memory / MB,
        visible_bytes as f64 / process_memory as f64 * 100.0,
        unattributed / MB
    );

    // Our own process is always readable.
    let own = pidrusage::<RUsageInfoV0>(std::process::id() as i32).expect("we can read ourselves");
    println!(
        "scan took {} ms, spike used {} ms of CPU in total",
        scan_time.as_millis(),
        cpu_ns(&own, timebase) / 1_000_000
    );
}
