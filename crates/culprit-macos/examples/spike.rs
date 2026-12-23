use culprit_macos::process::{limits, scan};
use mach2::host_info::HOST_VM_INFO64_COUNT;
use mach2::kern_return::KERN_SUCCESS;
use mach2::mach_host::host_statistics64;
use mach2::mach_init::mach_host_self;
use mach2::vm_page_size::vm_page_size;
use mach2::vm_statistics::vm_statistics64_data_t;
use std::time::Instant;

// HOST_VM_INFO64 in macOS's <mach/host_info.h>. mach2 doesn't define it.
const HOST_VM_INFO64: i32 = 4;
// Activity Monitor counts a megabyte as 1024 × 1024 bytes.
const MB: u64 = 1024 * 1024;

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
    let scan_started = Instant::now();
    let samples = scan().expect("macOS should always list processes");
    let scan_time = scan_started.elapsed();
    println!("{} processes", samples.len());

    let own_pid = std::process::id() as i32;
    let mut own_cpu_ns = 0;
    let mut own_user = 0;
    let mut zombies = 0;
    let mut no_usage = 0;
    let mut visible_bytes = 0;

    for sample in &samples {
        if sample.zombie {
            zombies += 1;
        }
        if sample.id.pid == own_pid {
            own_cpu_ns = sample.cpu_ns.unwrap_or_default();
            own_user = sample.user_id;
        }

        let (memory, cpu) = match (sample.footprint, sample.cpu_ns) {
            (Some(bytes), Some(cpu_ns)) => {
                visible_bytes += bytes;
                (
                    format!("{} MB", bytes / MB),
                    format!("{:.1} s", cpu_ns as f64 / 1e9),
                )
            }
            _ => {
                no_usage += 1;
                (String::from("unavailable"), String::from("unavailable"))
            }
        };

        println!(
            "{:>6}  parent {:>6}  started {}  zombie {:<5}  memory {:>11}  cpu {:>11}  {}",
            sample.id.pid,
            sample.parent_pid,
            sample.id.started_at_us,
            sample.zombie,
            memory,
            cpu,
            sample.name
        );
    }

    println!("zombies: {zombies}");

    let limits = limits().expect("macOS should report its process limits");
    let mut own_processes = 0;
    for sample in &samples {
        if sample.user_id == own_user {
            own_processes += 1;
        }
    }
    println!(
        "processes: {} of {} in total, {own_processes} of {} for this user",
        samples.len(),
        limits.total,
        limits.per_user
    );
    println!("memory and CPU unavailable for {no_usage} processes");

    let (stats, page_size) = vm_stats();
    let app = (stats.internal_page_count - stats.purgeable_count) as u64 * page_size;
    let wired = stats.wire_count as u64 * page_size;
    let compressed_stored = stats.compressor_page_count as u64 * page_size;
    let compressed_original = stats.total_uncompressed_pages_in_compressor * page_size;

    // These match Activity Monitor one by one. Its "Memory Used" is higher than their sum
    // because it also counts other memory, such as RAM reserved by macOS.
    println!(
        "app {} + wired {} + compressed {} = {} MB",
        app / MB,
        wired / MB,
        compressed_stored / MB,
        (app + wired + compressed_stored) / MB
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

    println!(
        "scan took {} ms, spike had used {} ms of CPU by the end of it",
        scan_time.as_millis(),
        own_cpu_ns / 1_000_000
    );
}
