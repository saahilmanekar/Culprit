use crate::child_cpu::ChildCpu;
use crate::clock::Timestamp;
use crate::process::Scan;
use crate::ring::{Ring, RingError};
use crate::system::SystemSample;
use crate::usage::{Usage, measure};

/// The ring together with the live accounting.
///
/// Scans only reach the accounting once the ring has accepted them, so a replay sees exactly
/// what live did. The live part isn't covered by the ring's memory limit.
#[derive(Debug)]
pub struct History {
    ring: Ring,
    children: ChildCpu,
    last_scan: Option<Scan>,
}

impl History {
    /// See `Ring::new`.
    pub fn new(allocated_size: fn(usize) -> usize) -> Self {
        Self::with(Ring::new(allocated_size))
    }

    /// See `Ring::with_limit`.
    pub fn with_limit(retained_limit: usize, allocated_size: fn(usize) -> usize) -> Self {
        Self::with(Ring::with_limit(retained_limit, allocated_size))
    }

    /// The ring has to be empty, or live would have missed what's in it.
    fn with(ring: Ring) -> Self {
        Self {
            ring,
            children: ChildCpu::new(),
            last_scan: None,
        }
    }

    /// Stores a scan and works out what was used since the last one that was accepted. The
    /// first scan has nothing to compare with, so it gives `None`.
    pub fn add_scan(&mut self, scan: Scan) -> Result<Option<Usage>, RingError> {
        let missed = self.ring.missed_since();
        self.ring.add_scan(&scan)?;

        let usage = match &self.last_scan {
            Some(last) => Some(measure(last, missed, &scan, &mut self.children)),
            None => {
                self.children.update(&scan);
                None
            }
        };
        self.last_scan = Some(scan);
        Ok(usage)
    }

    /// See `Ring::add_failed`.
    pub fn add_failed(&mut self, time: Option<&Timestamp>) {
        self.ring.add_failed(time);
    }

    /// See `Ring::add_skipped`.
    pub fn add_skipped(&mut self, time: &Timestamp) {
        self.ring.add_skipped(time);
    }

    pub fn add_system_sample(&mut self, sample: SystemSample) -> Result<(), RingError> {
        self.ring.add_system_sample(sample)
    }

    /// For reading only, so nothing can be stored without the accounting seeing it.
    pub fn ring(&self) -> &Ring {
        &self.ring
    }
}
