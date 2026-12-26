//! Smooth motion between pulls.
//!
//! The stream sends poses about ten times a second. The view draws a little
//! behind the newest pose (about one pull interval plus jitter) and blends
//! between the two poses around that time: position by lerp, rotation by
//! normalised lerp on the short arc. Big jumps (teleports, respawns) snap.

use rove_scene_format::Pose;
use std::collections::HashMap;

/// Samples kept per moving part.
const SAMPLES: usize = 4;
/// A move longer than this between two pulls is a teleport: snap to it.
pub const SNAP_STUDS: f32 = 60.0;
/// A track whose newest sample is this much older than the draw time is done
/// moving (the scene's pose is its last sample), so it is dropped.
const IDLE_MS: f64 = 1500.0;

#[derive(Clone, Debug, Default)]
struct Track {
    samples: Vec<(f64, Pose)>,
}

impl Track {
    fn push(&mut self, t: f64, pose: Pose) {
        if let Some(last) = self.samples.last_mut() {
            if t <= last.0 {
                // Same time (a seek, or several frames applied at once): the newest wins.
                last.1 = pose;
                return;
            }
        }
        if self.samples.len() == SAMPLES {
            self.samples.remove(0);
        }
        self.samples.push((t, pose));
    }

    fn at(&self, t: f64) -> Option<Pose> {
        let (first, last) = (self.samples.first()?, self.samples.last()?);
        if t <= first.0 {
            return Some(first.1);
        }
        if t >= last.0 {
            return Some(last.1);
        }
        for pair in self.samples.windows(2) {
            let ((t0, a), (t1, b)) = (pair[0], pair[1]);
            if t >= t0 && t < t1 {
                let u = ((t - t0) / (t1 - t0)) as f32;
                return Some(blend(&a, &b, u));
            }
        }
        Some(last.1)
    }
}

/// `a` to `b` by `u` (0..1): lerp the position, nlerp the rotation on the short arc.
pub fn blend(a: &Pose, b: &Pose, u: f32) -> Pose {
    let u = u.clamp(0.0, 1.0);
    let mut position = [0.0f32; 3];
    for k in 0..3 {
        position[k] = a.position[k] + (b.position[k] - a.position[k]) * u;
    }
    let (qa, mut qb) = (a.rotation, b.rotation);
    let dot: f32 = (0..4).map(|k| qa[k] * qb[k]).sum();
    if dot < 0.0 {
        qb = qb.map(|v| -v);
    }
    let mut q = [0.0f32; 4];
    for k in 0..4 {
        q[k] = qa[k] + (qb[k] - qa[k]) * u;
    }
    Pose { position, rotation: rove_scene_format::quat::normalize(q) }
}

fn distance(a: &[f32; 3], b: &[f32; 3]) -> f32 {
    ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2) + (a[2] - b[2]).powi(2)).sqrt()
}

/// Pose histories of the parts (and the client's camera) that are moving.
#[derive(Clone, Debug)]
pub struct Interp {
    tracks: HashMap<u32, Track>,
    camera: Track,
    last_frame: Option<f64>,
    /// Average time between frames that carried motion (ms).
    interval: f64,
    /// A fixed delay instead of the measured one (tests, recordings).
    pub fixed_delay: Option<f64>,
}

impl Default for Interp {
    fn default() -> Self {
        Interp { tracks: HashMap::new(), camera: Track::default(), last_frame: None, interval: 100.0, fixed_delay: None }
    }
}

impl Interp {
    pub fn new() -> Self {
        Self::default()
    }

    /// Forget all motion (a reset or a new generation).
    pub fn clear(&mut self) {
        self.tracks.clear();
        self.camera = Track::default();
    }

    /// How far behind the newest poses the view draws (ms).
    pub fn delay(&self) -> f64 {
        self.fixed_delay.unwrap_or_else(|| (self.interval * 1.25 + 15.0).clamp(40.0, 400.0))
    }

    /// The time to draw for a clock of `now`.
    pub fn draw_time(&self, now: f64) -> f64 {
        now - self.delay()
    }

    /// A frame with motion arrived at `t`: learn the pull interval.
    pub fn frame_arrived(&mut self, t: f64) {
        if let Some(last) = self.last_frame {
            let gap = t - last;
            if gap > 1.0 && gap < 2000.0 {
                self.interval += (gap - self.interval) * 0.15;
            }
        }
        self.last_frame = Some(t);
    }

    /// The average pull interval measured so far (ms).
    pub fn interval(&self) -> f64 {
        self.interval
    }

    /// A part moved from `old` (its pose before this frame, if the view had
    /// it) to `new` at `t`.
    pub fn moved(&mut self, id: u32, t: f64, old: Option<Pose>, new: Pose) {
        let interval = self.interval.max(16.0);
        let track = self.tracks.entry(id).or_default();
        moved(track, interval, t, old, new);
    }

    /// The client's camera moved.
    pub fn camera_moved(&mut self, t: f64, old: Option<Pose>, new: Pose) {
        let interval = self.interval.max(16.0);
        moved(&mut self.camera, interval, t, old, new);
    }

    /// A part left (or was re-sent whole): drop its history.
    pub fn forget(&mut self, id: u32) {
        self.tracks.remove(&id);
    }

    /// Where a moving part is at draw time `t` (`None`: not moving, use the scene's pose).
    pub fn pose(&self, id: u32, t: f64) -> Option<Pose> {
        self.tracks.get(&id)?.at(t)
    }

    /// The client's camera at draw time `t`.
    pub fn camera(&self, t: f64) -> Option<Pose> {
        self.camera.at(t)
    }

    /// Drop the tracks of parts that stopped moving before `t`.
    pub fn prune(&mut self, t: f64) {
        self.tracks.retain(|_, tr| tr.samples.last().is_some_and(|s| s.0 > t - IDLE_MS));
    }

    /// Parts moving now.
    pub fn moving(&self) -> usize {
        self.tracks.len()
    }
}

fn moved(track: &mut Track, interval: f64, t: f64, old: Option<Pose>, new: Pose) {
    if track.samples.is_empty() {
        if let Some(old) = old {
            // It stood still until this pull: start the blend one interval earlier.
            track.push(t - interval, old);
        }
    }
    if let Some(last) = track.samples.last() {
        if distance(&last.1.position, &new.position) > SNAP_STUDS {
            track.samples.clear();
        }
    }
    track.push(t, new);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(x: f32) -> Pose {
        Pose { position: [x, 0.0, 0.0], rotation: [0.0, 0.0, 0.0, 1.0] }
    }

    #[test]
    fn a_moving_part_is_drawn_between_its_last_two_poses() {
        let mut ip = Interp::new();
        ip.moved(1, 1000.0, Some(at(0.0)), at(10.0));
        // It stood at 0 until one interval (100 ms) before the pull.
        assert_eq!(ip.pose(1, 850.0).unwrap().position[0], 0.0);
        assert!((ip.pose(1, 950.0).unwrap().position[0] - 5.0).abs() < 1e-4);
        assert_eq!(ip.pose(1, 1200.0).unwrap().position[0], 10.0);
        ip.moved(1, 1100.0, Some(at(10.0)), at(20.0));
        assert!((ip.pose(1, 1075.0).unwrap().position[0] - 17.5).abs() < 1e-4);
        assert!(ip.pose(2, 1000.0).is_none(), "parts that never moved use the scene's pose");
    }

    #[test]
    fn teleports_snap_instead_of_sliding() {
        let mut ip = Interp::new();
        ip.moved(1, 1000.0, Some(at(0.0)), at(5.0));
        ip.moved(1, 1100.0, Some(at(5.0)), at(500.0));
        assert_eq!(ip.pose(1, 1050.0).unwrap().position[0], 500.0);
    }

    #[test]
    fn rotations_take_the_short_way_and_stay_unit() {
        let a = Pose { position: [0.0; 3], rotation: [0.0, 0.0, 0.0, 1.0] };
        let s = std::f32::consts::FRAC_1_SQRT_2;
        // 90 degrees about Y, given with the opposite sign (same rotation).
        let b = Pose { position: [0.0; 3], rotation: [0.0, -s, 0.0, -s] };
        let mid = blend(&a, &b, 0.5);
        let len: f32 = mid.rotation.iter().map(|v| v * v).sum::<f32>().sqrt();
        assert!((len - 1.0).abs() < 1e-5);
        // Halfway is 45 degrees, not the long way round.
        let angle = 2.0 * mid.rotation[3].abs().acos();
        assert!((angle - std::f32::consts::FRAC_PI_4).abs() < 1e-3, "{angle}");
    }

    #[test]
    fn the_delay_follows_the_pull_interval_and_idle_tracks_are_dropped() {
        let mut ip = Interp::new();
        for k in 0..40 {
            ip.frame_arrived(k as f64 * 200.0);
        }
        assert!((ip.interval() - 200.0).abs() < 5.0);
        assert!(ip.delay() > 240.0 && ip.delay() < 280.0, "{}", ip.delay());
        ip.fixed_delay = Some(50.0);
        assert_eq!(ip.draw_time(1000.0), 950.0);
        ip.moved(3, 1000.0, None, at(1.0));
        assert_eq!(ip.moving(), 1);
        ip.prune(1000.0 + IDLE_MS + 1.0);
        assert_eq!(ip.moving(), 0);
    }

    #[test]
    fn frames_applied_at_once_keep_only_the_newest_pose() {
        let mut ip = Interp::new();
        for x in 0..10 {
            ip.moved(1, 500.0, Some(at(x as f32)), at(x as f32 + 1.0));
        }
        assert_eq!(ip.pose(1, 500.0).unwrap().position[0], 10.0);
    }
}
