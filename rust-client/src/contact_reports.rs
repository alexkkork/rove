//! Periodic touch reports for the parts this client simulates.
//!
//! A Roblox client does not send each contact change as it happens: it
//! collects them and reports about ten times a second. Each report carries
//! one record per (part, other) pair summarising what happened since the
//! previous report, as at most three events, and the server fires those
//! events in one frame. Measured on a real client (Sober, observer place,
//! 8 Dec): reports 0.083-0.134 s apart (6 or 7 frames at 60 FPS), and for a
//! part flipping in and out of a box every frame the server saw
//! end+begin+end, begin+end+begin, end+begin and begin+end records, never
//! one event per frame.
use rove_client_core::replication_out::{contact_state_batch, Guid};
use std::collections::{BTreeMap, BTreeSet};

/// Seconds between two touch reports.
pub(crate) const REPORT_INTERVAL: f64 = 0.1;
pub(crate) const MAX_RECORDS_PER_PACKET: usize = 64;

#[derive(Default, Debug)]
pub(crate) struct ContactReports {
    /// Pairs in contact as of the last report.
    reported: BTreeSet<(Guid, Guid)>,
    /// Contact changes since the last report, per pair, in first-seen order.
    pending: Vec<((Guid, Guid), Changes)>,
    index: BTreeMap<(Guid, Guid), usize>,
    next_at: Option<f64>,
    pub reports: u64,
    pub records: u64,
}

#[derive(Clone, Copy, Debug)]
struct Changes {
    start: bool,
    now: bool,
    flips: usize,
}

impl Changes {
    fn new(start:bool) -> Self { Self {start,now:start,flips:0} }

    fn append(&mut self, first:bool, count:usize) {
        if count==0 { return; }
        self.flips += count-usize::from(first==self.now);
        self.now = first ^ (count%2==0);
    }

    fn summary(self) -> Option<(u8, bool)> {
        let Self { start, now, flips } = self;
        let state = match (flips, start) {
            (0, _) => return None,
            (1, false) => 0,
            (1, true) => 3,
            (n, false) if n % 2 == 0 => 4,
            (_, false) => 2,
            (n, true) if n % 2 == 0 => 1,
            (_, true) => 5,
        };
        Some((state, now))
    }
}

#[cfg(test)]
fn summarise(start:bool, changes:&[bool]) -> Option<(u8,bool)> {
    let mut run = Changes::new(start);
    for &change in changes { run.append(change,1); }
    run.summary()
}

impl ContactReports {
    /// Contact changes from one physical step, in order (true = began).
    #[allow(dead_code)]
    pub fn push(&mut self, transitions: &[(Guid, Guid, bool)]) {
        for &(a, b, began) in transitions {
            self.push_run(a,b,began,1);
        }
    }

    /// Keep one fixed-size summary per pair even for repeated rebounds.
    pub fn push_run(&mut self,a:Guid,b:Guid,first:bool,count:usize) {
        if count==0 { return; }
        let key = (a,b);
        let at = *self.index.entry(key).or_insert_with(|| {
            self.pending.push((key,Changes::new(self.reported.contains(&key))));
            self.pending.len()-1
        });
        self.pending[at].1.append(first,count);
    }

    /// Forgets a pair's reported contact without reporting an end (the part
    /// streamed out, was recreated or is no longer this client's).
    /// Changes not yet reported are still reported.
    pub fn forget(&mut self, keep: impl Fn(&(Guid, Guid)) -> bool) {
        let index = &self.index;
        self.reported.retain(|pair| keep(pair) || index.contains_key(pair));
    }

    /// The report packets due at `now` (none between reports or when nothing
    /// changed).
    pub fn flush(&mut self, now: f64) -> Result<Vec<Vec<u8>>, impl std::fmt::Debug> {
        if self.pending.is_empty() {
            // Idle: the next change is reported at once, then the reports
            // follow every REPORT_INTERVAL while changes keep coming.
            if self.next_at.is_some_and(|due| now >= due) {
                self.next_at = None;
            }
            return Ok(Vec::new());
        }
        let due = *self.next_at.get_or_insert(now);
        if now < due {
            return Ok(Vec::new());
        }
        // The next report waits a full interval from this one (no catch-up),
        // so at 60 FPS reports come 6 or 7 frames apart, as on a real client.
        self.next_at = Some(now + REPORT_INTERVAL);
        self.index.clear();
        let mut records = Vec::new();
        for ((a, b), changes) in std::mem::take(&mut self.pending) {
            let Some((state, after)) = changes.summary() else { continue };
            if after {
                self.reported.insert((a, b));
            } else {
                self.reported.remove(&(a, b));
            }
            records.push((a, b, state));
        }
        if records.is_empty() {
            return Ok(Vec::new());
        }
        self.reports += 1;
        self.records += records.len() as u64;
        records.chunks(MAX_RECORDS_PER_PACKET).map(contact_state_batch).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const P: Guid = (1, 7);
    const Q: Guid = (1, 8);
    fn states(packet: &[u8]) -> Vec<u8> {
        // 134, then per record: two 5-byte guids and a state byte, then a null guid.
        packet[1..packet.len() - 1].chunks(11).map(|r| r[10]).collect()
    }

    #[test]
    fn changes_between_reports_collapse_to_at_most_three_events() {
        assert_eq!(summarise(false, &[true]), Some((0, true)));
        assert_eq!(summarise(true, &[false]), Some((3, false)));
        assert_eq!(summarise(false, &[true, false]), Some((4, false)));
        assert_eq!(summarise(false, &[true, false, true]), Some((2, true)));
        assert_eq!(summarise(false, &[true, false, true, false, true, false]), Some((4, false)));
        assert_eq!(summarise(true, &[false, true]), Some((1, true)));
        assert_eq!(summarise(true, &[false, true, false, true, false]), Some((5, false)));
        assert_eq!(summarise(true, &[true]), None);
        assert_eq!(summarise(false, &[]), None);
    }

    #[test]
    fn a_part_flipping_every_frame_is_reported_ten_times_a_second() {
        let mut reports = ContactReports::default();
        let mut packets = Vec::new();
        let mut inside = false;
        for frame in 0..60 {
            inside = !inside;
            reports.push(&[(P, Q, inside)]);
            let now = frame as f64 / 60.;
            for packet in reports.flush(now).unwrap() {
                packets.push((frame, states(&packet)));
            }
        }
        // The first change goes out at once, then one report every 5 to 7
        // frames (a real client's reports came 0.083-0.134 s apart).
        assert_eq!(packets[0], (0, vec![0]));
        assert!((9..=11).contains(&packets.len()), "{packets:?}");
        for pair in packets.windows(2) {
            assert!((5..=7).contains(&(pair[1].0 - pair[0].0)), "{packets:?}");
        }
        for (_, s) in &packets[1..] {
            assert_eq!(s.len(), 1);
            assert!(matches!(s[0], 1 | 2 | 4 | 5), "{packets:?}");
        }
    }

    #[test]
    fn nothing_is_sent_between_reports_or_without_changes() {
        let mut reports = ContactReports::default();
        assert!(reports.flush(1.0).unwrap().is_empty());
        reports.push(&[(P, Q, true)]);
        assert_eq!(reports.flush(1.05).unwrap().iter().map(|p| states(p)).collect::<Vec<_>>(), vec![vec![0]]);
        reports.push(&[(P, Q, false)]);
        assert!(reports.flush(1.1).unwrap().is_empty(), "the next report is due at 1.15");
        assert_eq!(reports.flush(1.16).unwrap().iter().map(|p| states(p)).collect::<Vec<_>>(), vec![vec![3]]);
        reports.push(&[(P, Q, false)]);
        assert!(reports.flush(1.3).unwrap().is_empty(), "already apart: nothing changed");
    }
}
