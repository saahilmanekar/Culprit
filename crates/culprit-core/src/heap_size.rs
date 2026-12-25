/// Works out how much memory a container keeps, including the room it isn't using yet.
///
/// Memory is handed out in rounded-up sizes, and the rounding depends on the system. That's the
/// only part that does, so it's passed in as a function.
#[derive(Debug, Clone, Copy)]
pub struct HeapSize {
    allocated_size: fn(usize) -> usize,
}

impl HeapSize {
    pub fn new(allocated_size: fn(usize) -> usize) -> Self {
        Self { allocated_size }
    }

    /// A list with room for this many items. An empty one doesn't use any memory.
    pub fn list<T>(self, capacity: usize) -> usize {
        match capacity * size_of::<T>() {
            0 => 0,
            bytes => (self.allocated_size)(bytes),
        }
    }

    pub fn text(self, text: &str) -> usize {
        self.list::<u8>(text.len())
    }

    /// Text in an `Arc<str>`, which has two counters in front of it.
    pub fn shared_text(self, text: &str) -> usize {
        let bytes = 2 * size_of::<usize>() + text.len();
        self.list::<u8>(bytes.next_multiple_of(align_of::<usize>()))
    }

    /// A `HashMap` with room for this many items. Rust doesn't tell us how much memory one
    /// uses, so this follows how it's built: a power of two slots, at most 7/8 of them used,
    /// and an extra byte for each slot plus up to 16 at the end.
    pub fn map<K, V>(self, capacity: usize) -> usize {
        if capacity == 0 {
            return 0;
        }
        let slots = (capacity * 8).div_ceil(7).next_power_of_two();
        self.list::<u8>(slots * (size_of::<(K, V)>() + 1) + 16)
    }
}
