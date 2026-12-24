use culprit_macos::process::{limits, scan};
use culprit_macos::system;
use std::time::Instant;

// Activity Monitor counts a megabyte as 1024 × 1024 bytes.
const MB: u64 = 1024 * 1024;

fn main() {
    let scan_started = Instant::now();
    let samples = scan()
        .expect("macOS should always list processes")
        .processes;
    let scan_time = scan_started.elapsed();
    println!("{} processes", samples.len());

    let own_pid = std::process::id() as i32;
    let mut own_cpu_ns = 0;
    let mut own_user = 0;
    let mut zombies = 0;
    let mut no_usage = 0;

    for sample in &samples {
        if sample.zombie {
            zombies += 1;
        }
        if sample.id.pid == own_pid {
            own_cpu_ns = sample.cpu_ns.map_or(0, |cpu| cpu.value);
            own_user = sample.user_id;
        }

        let (memory, cpu) = match (sample.footprint, sample.cpu_ns) {
            (Some(footprint), Some(cpu)) => (
                format!("{} MB", footprint.value / MB),
                format!("{:.1} s", cpu.value as f64 / 1e9),
            ),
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

    let system = system::read();
    let memory = system.memory.expect("macOS should report memory stats");
    let pages = memory.gauges;
    let app = (pages.internal - pages.purgeable) * memory.page_size;
    let wired = pages.wired * memory.page_size;
    let compressed = pages.compressor * memory.page_size;

    // These match Activity Monitor one by one. Its "Memory Used" is higher than their sum
    // because it also counts other memory, such as RAM reserved by macOS.
    println!(
        "app {} + wired {} + compressed {} = {} MB",
        app / MB,
        wired / MB,
        compressed / MB,
        (app + wired + compressed) / MB
    );

    println!(
        "pressure {:?}, swap used {:?} MB, load average {:?}, {:?} cores",
        system.pressure,
        system.swap_used.map(|bytes| bytes / MB),
        system.load_average,
        system.cores.map(|cores| cores.len())
    );

    println!(
        "scan took {} ms, spike had used {} ms of CPU by the end of it",
        scan_time.as_millis(),
        own_cpu_ns / 1_000_000
    );
}
