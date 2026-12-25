/// How many bytes macOS really sets aside when asked for this many.
pub fn allocated_size(bytes: usize) -> usize {
    // SAFETY: this only does arithmetic. It doesn't allocate or read any memory.
    unsafe { libc::malloc_good_size(bytes) }
}
