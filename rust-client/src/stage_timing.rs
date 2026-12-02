//! Bounded aggregate timings; no samples or payloads are retained.
use std::time::Instant;
#[derive(Default, serde::Serialize)]
pub(crate) struct StageTiming {
    calls: u64,
    total_us: u64,
    max_us: u64,
}
impl StageTiming {
    pub(crate) fn observe(&mut self, started: Instant) {
        let us = started.elapsed().as_micros().min(u64::MAX as u128) as u64;
        self.calls += 1;
        self.total_us = self.total_us.saturating_add(us);
        self.max_us = self.max_us.max(us);
    }
}

/// First-occurrence milestones of a join (Unix milliseconds), so a report shows
/// where the time from join to running game scripts went. Bounded: one entry
/// per static name.
#[derive(Default, serde::Serialize)]
pub(crate) struct Milestones(std::collections::BTreeMap<&'static str, u64>);
impl Milestones {
    pub(crate) fn mark(&mut self, name: &'static str) {
        self.0.entry(name).or_insert_with(unix_ms);
    }
}
pub(crate) fn unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}
