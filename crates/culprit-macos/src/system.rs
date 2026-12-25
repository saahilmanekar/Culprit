use crate::clock;
use crate::process::read_setting;
use culprit_core::system::{
    CoreTicks, Memory, MemoryCounters, MemoryGauges, Pressure, SystemSample,
};
use libc::PROCESSOR_CPU_LOAD_INFO;
use mach2::host_info::HOST_VM_INFO64_COUNT;
use mach2::kern_return::KERN_SUCCESS;
use mach2::mach_host::{host_processor_info, host_statistics64};
use mach2::mach_init::mach_host_self;
use mach2::traps::mach_task_self;
use mach2::vm::mach_vm_deallocate;
use mach2::vm_page_size::vm_page_size;
use mach2::vm_statistics::vm_statistics64;
use std::mem::{offset_of, size_of, size_of_val};
use std::{ptr, slice};

// HOST_VM_INFO64 in macOS's <mach/host_info.h>. mach2 doesn't define it.
const HOST_VM_INFO64: i32 = 4;

/// Reads how the whole Mac is doing. Don't call it more than about twice a second, because
/// macOS then starts repeating old memory statistics.
///
/// Returns `None` if the clocks can't be read. Anything else that fails is only missing from
/// the sample.
pub fn read() -> Option<SystemSample> {
    Some(SystemSample {
        time: clock::now()?,
        cores: read_cores(),
        memory: read_memory(),
        swap_used: read_swap_used(),
        pressure: read_setting(c"kern.memorystatus_vm_pressure_level")
            .ok()
            .and_then(pressure_from),
        load_average: read_load_average(),
    })
}

fn read_cores() -> Option<Vec<CoreTicks>> {
    let mut core_count = 0;
    let mut ticks = ptr::null_mut();
    let mut tick_count = 0;
    // SAFETY: on success, macOS points `ticks` at `tick_count` integers it allocated for us.
    let result = unsafe {
        host_processor_info(
            mach_host_self(),
            PROCESSOR_CPU_LOAD_INFO,
            &mut core_count,
            &mut ticks,
            &mut tick_count,
        )
    };
    if result != KERN_SUCCESS {
        return None;
    }

    // SAFETY: see above. We copy the integers out before giving the memory back, and don't
    // use it again.
    unsafe {
        let all_ticks = slice::from_raw_parts(ticks, tick_count as usize);
        let cores = cores_from(all_ticks);
        mach_vm_deallocate(
            mach_task_self(),
            ticks as u64,
            size_of_val(all_ticks) as u64,
        );
        Some(cores)
    }
}

/// macOS lists the ticks in one long row: user, system, idle and nice for the first core,
/// then the same for the next.
fn cores_from(all_ticks: &[i32]) -> Vec<CoreTicks> {
    let mut cores = Vec::new();
    let (per_core, _) = all_ticks.as_chunks::<4>();
    for &[user, system, idle, nice] in per_core {
        // macOS hands these over as signed, but they're unsigned counters.
        cores.push(CoreTicks {
            user: user as u32,
            system: system as u32,
            idle: idle as u32,
            nice: nice as u32,
        });
    }
    cores
}

fn read_memory() -> Option<Memory> {
    let mut stats = vm_statistics64::default();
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
    // Older versions of macOS fill in fewer fields and leave the rest at zero, so check it
    // got past the last one we use, which comes right before `swapped_count`.
    let filled_in = count as usize * size_of::<i32>();
    if result != KERN_SUCCESS || filled_in < offset_of!(vm_statistics64, swapped_count) {
        return None;
    }
    // SAFETY: macOS sets the page size before the program starts and never changes it.
    let page_size = unsafe { vm_page_size } as u64;
    Some(memory_from(&stats, page_size))
}

fn memory_from(stats: &vm_statistics64, page_size: u64) -> Memory {
    Memory {
        page_size,
        gauges: MemoryGauges {
            free: stats.free_count.into(),
            active: stats.active_count.into(),
            inactive: stats.inactive_count.into(),
            wired: stats.wire_count.into(),
            internal: stats.internal_page_count.into(),
            purgeable: stats.purgeable_count.into(),
            compressor: stats.compressor_page_count.into(),
            compressed_from: stats.total_uncompressed_pages_in_compressor,
        },
        counters: MemoryCounters {
            swap_ins: stats.swapins,
            swap_outs: stats.swapouts,
            compressions: stats.compressions,
            decompressions: stats.decompressions,
        },
    }
}

fn read_swap_used() -> Option<u64> {
    // SAFETY: `xsw_usage` only holds numbers, so all zeros is a valid value.
    let mut swap: libc::xsw_usage = unsafe { std::mem::zeroed() };
    let mut size = size_of::<libc::xsw_usage>();
    // SAFETY: macOS writes at most `size` bytes into `swap`, which is that big.
    let result = unsafe {
        libc::sysctlbyname(
            c"vm.swapusage".as_ptr(),
            (&raw mut swap).cast(),
            &mut size,
            ptr::null_mut(),
            0,
        )
    };
    (result == 0).then_some(swap.xsu_used)
}

/// The numbers are from macOS's <dispatch/source.h>.
fn pressure_from(level: u32) -> Option<Pressure> {
    match level {
        1 => Some(Pressure::Normal),
        2 => Some(Pressure::Warning),
        4 => Some(Pressure::Critical),
        _ => None,
    }
}

fn read_load_average() -> Option<f64> {
    let mut last_minute = 0.0;
    // SAFETY: we ask for one number, and there's room for one.
    let filled_in = unsafe { libc::getloadavg(&mut last_minute, 1) };
    (filled_in == 1).then_some(last_minute)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn puts_core_ticks_in_the_right_fields() {
        // -1 is how the largest unsigned counter looks as a signed number.
        let cores = cores_from(&[1, 2, 3, 4, 5, 6, -1, 8]);

        let first = CoreTicks {
            user: 1,
            system: 2,
            idle: 3,
            nice: 4,
        };
        let second = CoreTicks {
            user: 5,
            system: 6,
            idle: u32::MAX,
            nice: 8,
        };
        assert_eq!(cores, [first, second]);
    }

    #[test]
    fn puts_memory_in_the_right_fields() {
        let stats = vm_statistics64 {
            free_count: 1,
            active_count: 2,
            inactive_count: 3,
            wire_count: 4,
            internal_page_count: 5,
            purgeable_count: 6,
            compressor_page_count: 7,
            total_uncompressed_pages_in_compressor: 8,
            swapins: 9,
            swapouts: 10,
            compressions: 11,
            decompressions: 12,
            ..Default::default()
        };

        let expected = Memory {
            page_size: 16_384,
            gauges: MemoryGauges {
                free: 1,
                active: 2,
                inactive: 3,
                wired: 4,
                internal: 5,
                purgeable: 6,
                compressor: 7,
                compressed_from: 8,
            },
            counters: MemoryCounters {
                swap_ins: 9,
                swap_outs: 10,
                compressions: 11,
                decompressions: 12,
            },
        };
        assert_eq!(memory_from(&stats, 16_384), expected);
    }

    #[test]
    fn unknown_pressure_is_unavailable_not_normal() {
        assert_eq!(pressure_from(1), Some(Pressure::Normal));
        assert_eq!(pressure_from(2), Some(Pressure::Warning));
        assert_eq!(pressure_from(4), Some(Pressure::Critical));
        assert_eq!(pressure_from(0), None);
        assert_eq!(pressure_from(3), None);
    }
}
