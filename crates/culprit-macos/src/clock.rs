use culprit_core::clock::Timestamp;
use libc::{CLOCK_MONOTONIC_RAW, CLOCK_UPTIME_RAW, clock_gettime, clockid_t, timespec};
use std::ffi::CStr;
use std::ptr;
use std::time::SystemTime;

/// The awake and total clocks have to be read this close together.
const MAX_APART_NS: u64 = 1_000_000;

/// Reads the time on every clock, or returns `None` if the awake and total clocks can't be
/// read together. A sample without a time can't be compared with any other.
pub fn now() -> Option<Timestamp> {
    let (awake_ns, total_ns) = read_together()?;
    Some(Timestamp {
        awake_ns,
        total_ns,
        wall: SystemTime::now(),
        boot_id: read_boot_id(),
    })
}

/// Reads the awake and total clocks at the same moment.
///
/// On a busy Mac we can be paused between the two, which would look like sleep. Reading the
/// awake clock on both sides shows when that happened, and then we try again. It gives up
/// after 10 tries, so it can't hold up the collector.
fn read_together() -> Option<(u64, u64)> {
    for _ in 0..10 {
        let awake_ns = read_clock(CLOCK_UPTIME_RAW)?;
        let total_ns = read_clock(CLOCK_MONOTONIC_RAW)?;
        let awake_after = read_clock(CLOCK_UPTIME_RAW)?;
        if awake_after.saturating_sub(awake_ns) < MAX_APART_NS {
            return Some((awake_ns, total_ns));
        }
    }
    None
}

fn read_clock(clock: clockid_t) -> Option<u64> {
    let mut time = timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: macOS writes the time into `time`, which outlives the call.
    let result = unsafe { clock_gettime(clock, &mut time) };
    (result == 0).then_some(time.tv_sec as u64 * 1_000_000_000 + time.tv_nsec as u64)
}

fn read_boot_id() -> Option<String> {
    // The ID is 36 characters, plus a zero byte to mark the end.
    let mut text = [0_u8; 37];
    let mut size = text.len();
    // SAFETY: macOS writes at most `size` bytes into `text`, which is that big.
    let result = unsafe {
        libc::sysctlbyname(
            c"kern.bootsessionuuid".as_ptr(),
            text.as_mut_ptr().cast(),
            &mut size,
            ptr::null_mut(),
            0,
        )
    };
    if result != 0 {
        return None;
    }
    let id = CStr::from_bytes_until_nul(&text).ok()?.to_str().ok()?;
    // An empty ID would make every boot look the same.
    (!id.is_empty()).then(|| id.to_string())
}
