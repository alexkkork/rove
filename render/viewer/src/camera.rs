//! The view's camera: Follow (behind your character, smooth), Orbit (drag
//! around a point, wheel to zoom), Fly (WASD, Q/E down/up, drag to look,
//! Shift faster) and Game (the client's own camera, smoothed).
//!
//! Roblox's axes: Y up, right-handed, a camera looks along -Z. Yaw 0 looks
//! toward -Z; positive pitch looks up.

use glam::{Mat4, Quat, Vec3};

/// The near plane, studs (the far plane is at infinity: reverse Z).
pub const NEAR: f32 = 0.3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CameraMode {
    Follow,
    Orbit,
    Fly,
    Game,
}

impl CameraMode {
    pub fn parse(s: &str) -> Option<CameraMode> {
        Some(match s {
            "follow" => CameraMode::Follow,
            "orbit" => CameraMode::Orbit,
            "fly" => CameraMode::Fly,
            "game" => CameraMode::Game,
            _ => return None,
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            CameraMode::Follow => "follow",
            CameraMode::Orbit => "orbit",
            CameraMode::Fly => "fly",
            CameraMode::Game => "game",
        }
    }
}

/// What the camera can look at this frame.
#[derive(Clone, Copy, Debug, Default)]
pub struct Subject {
    /// The local character's root (or the stream's focus point).
    pub target: Option<Vec3>,
    /// Which way the character faces (yaw, radians).
    pub facing: Option<f32>,
    /// Whether the character is moving.
    pub moving: bool,
    /// The client's camera: position, rotation and vertical field of view (degrees).
    pub game: Option<(Vec3, Quat, f32)>,
}

/// One pointer event, in canvas CSS pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Pointer {
    pub kind: PointerKind,
    pub x: f32,
    pub y: f32,
    pub dx: f32,
    pub dy: f32,
    /// Buttons held (1 left, 2 right, 4 middle), as `PointerEvent.buttons`.
    pub buttons: u32,
    /// Wheel delta (`WheelEvent.deltaY`, pixels; ~100 per notch).
    pub wheel: f32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PointerKind {
    Down,
    Up,
    #[default]
    Move,
    Wheel,
}

impl PointerKind {
    pub fn parse(s: &str) -> Option<PointerKind> {
        Some(match s {
            "down" => PointerKind::Down,
            "up" => PointerKind::Up,
            "move" => PointerKind::Move,
            "wheel" => PointerKind::Wheel,
            _ => return None,
        })
    }
}

mod keys {
    pub const FORWARD: u32 = 1;
    pub const BACK: u32 = 2;
    pub const LEFT: u32 = 4;
    pub const RIGHT: u32 = 8;
    pub const UP: u32 = 16;
    pub const DOWN: u32 = 32;
    pub const FAST: u32 = 64;
}

fn key_bit(code: &str) -> u32 {
    match code {
        "KeyW" | "ArrowUp" => keys::FORWARD,
        "KeyS" | "ArrowDown" => keys::BACK,
        "KeyA" | "ArrowLeft" => keys::LEFT,
        "KeyD" | "ArrowRight" => keys::RIGHT,
        "KeyE" | "Space" => keys::UP,
        "KeyQ" => keys::DOWN,
        "ShiftLeft" | "ShiftRight" => keys::FAST,
        _ => 0,
    }
}

/// `a` toward `b` at `rate` per second, independent of frame rate.
fn damp(rate: f32, dt: f32) -> f32 {
    1.0 - (-rate * dt).exp()
}

fn wrap_angle(a: f32) -> f32 {
    let tau = std::f32::consts::TAU;
    (a + std::f32::consts::PI).rem_euclid(tau) - std::f32::consts::PI
}

/// The look direction for a yaw and pitch.
pub fn forward(yaw: f32, pitch: f32) -> Vec3 {
    Vec3::new(-yaw.sin() * pitch.cos(), pitch.sin(), -yaw.cos() * pitch.cos())
}

/// The yaw of a rotation's look vector (its -Z axis).
pub fn yaw_of(rotation: Quat) -> f32 {
    let look = rotation * Vec3::NEG_Z;
    (-look.x).atan2(-look.z)
}

#[derive(Clone, Debug)]
pub struct Camera {
    pub mode: CameraMode,
    pub eye: Vec3,
    pub yaw: f32,
    pub pitch: f32,
    /// Vertical field of view, radians.
    pub fov_y: f32,
    /// Distance from the target (Follow and Orbit).
    pub distance: f32,
    /// The point Follow and Orbit look at (smoothed).
    pub target: Vec3,
    /// Orbit around this point instead of the subject (a selected part).
    pub orbit_centre: Option<Vec3>,
    /// Fly speed, studs per second (Shift: x4).
    pub fly_speed: f32,
    pub aspect: f32,
    look: Vec3,
    up: Vec3,
    velocity: Vec3,
    keys: u32,
    drag: Option<u32>,
    last_input: f64,
    fresh: bool,
}

impl Default for Camera {
    fn default() -> Self {
        Camera {
            mode: CameraMode::Follow,
            eye: Vec3::new(0.0, 20.0, 30.0),
            yaw: 0.0,
            pitch: -0.32,
            fov_y: 70f32.to_radians(),
            distance: 18.0,
            target: Vec3::ZERO,
            orbit_centre: None,
            fly_speed: 40.0,
            aspect: 16.0 / 9.0,
            look: Vec3::NEG_Z,
            up: Vec3::Y,
            velocity: Vec3::ZERO,
            keys: 0,
            drag: None,
            last_input: f64::NEG_INFINITY,
            fresh: true,
        }
    }
}

impl Camera {
    pub fn new() -> Camera {
        Camera::default()
    }

    /// Jump straight to the next pose instead of easing into it (a new scene).
    pub fn snap(&mut self) {
        self.fresh = true;
    }

    pub fn set_mode(&mut self, mode: CameraMode) {
        if mode == self.mode {
            return;
        }
        if self.mode == CameraMode::Game {
            // Leave the client's camera where it was looking.
            self.yaw = yaw_of_look(self.look);
            self.pitch = self.look.y.clamp(-1.0, 1.0).asin();
            self.target = self.eye + self.look * self.distance;
        }
        if mode == CameraMode::Fly {
            self.velocity = Vec3::ZERO;
        }
        self.mode = mode;
    }

    /// Moves the camera for a frame `dt` seconds long at `now` (ms).
    pub fn update(&mut self, dt: f32, now: f64, subject: &Subject) {
        let dt = dt.clamp(0.0, 0.25);
        let fresh = std::mem::take(&mut self.fresh);
        let mode = if self.mode == CameraMode::Game && subject.game.is_none() { CameraMode::Follow } else { self.mode };
        match mode {
            CameraMode::Follow | CameraMode::Orbit => {
                let goal = match mode {
                    CameraMode::Orbit => self.orbit_centre.or(subject.target),
                    _ => subject.target,
                }
                .unwrap_or(self.target);
                self.target = if fresh { goal } else { self.target.lerp(goal, damp(12.0, dt)) };
                if mode == CameraMode::Follow {
                    if let Some(facing) = subject.facing {
                        if fresh {
                            self.yaw = facing;
                        } else if subject.moving && now - self.last_input > 2500.0 {
                            // Swing round behind the character as it walks.
                            self.yaw += wrap_angle(facing - self.yaw) * damp(1.6, dt);
                        }
                    }
                }
                self.look = forward(self.yaw, self.pitch);
                self.up = Vec3::Y;
                self.eye = self.target - self.look * self.distance;
            }
            CameraMode::Fly => {
                let f = forward(self.yaw, self.pitch);
                let right = Vec3::new(self.yaw.cos(), 0.0, -self.yaw.sin());
                let k = |bit: u32| if self.keys & bit != 0 { 1.0 } else { 0.0 };
                let dir = f * (k(keys::FORWARD) - k(keys::BACK)) + right * (k(keys::RIGHT) - k(keys::LEFT)) + Vec3::Y * (k(keys::UP) - k(keys::DOWN));
                let speed = self.fly_speed * if self.keys & keys::FAST != 0 { 4.0 } else { 1.0 };
                self.velocity = self.velocity.lerp(dir.normalize_or_zero() * speed, damp(10.0, dt));
                self.eye += self.velocity * dt;
                self.look = f;
                self.up = Vec3::Y;
                self.target = self.eye + f * self.distance.min(60.0);
            }
            CameraMode::Game => {
                let (position, rotation, fov) = subject.game.unwrap_or((self.eye, Quat::IDENTITY, 70.0));
                let look = rotation * Vec3::NEG_Z;
                let up = rotation * Vec3::Y;
                let fov = fov.clamp(1.0, 120.0).to_radians();
                if fresh {
                    (self.eye, self.look, self.up, self.fov_y) = (position, look, up, fov);
                } else {
                    let k = damp(18.0, dt);
                    self.eye = self.eye.lerp(position, k);
                    self.look = self.look.lerp(look, k).normalize_or(look);
                    self.up = self.up.lerp(up, k).normalize_or(up);
                    self.fov_y += (fov - self.fov_y) * k;
                }
                return;
            }
        }
        if self.fov_y != 70f32.to_radians() {
            self.fov_y += (70f32.to_radians() - self.fov_y) * damp(8.0, dt);
        }
    }

    pub fn pointer(&mut self, p: &Pointer, now: f64) {
        match p.kind {
            PointerKind::Down => {
                self.drag = Some(p.buttons);
                self.last_input = now;
            }
            PointerKind::Up => self.drag = None,
            PointerKind::Move => {
                let Some(buttons) = self.drag else { return };
                let buttons = if p.buttons != 0 { p.buttons } else { buttons };
                if self.mode == CameraMode::Game {
                    return;
                }
                self.last_input = now;
                if self.mode == CameraMode::Orbit && buttons & 4 != 0 {
                    // Middle drag pans.
                    let right = Vec3::new(self.yaw.cos(), 0.0, -self.yaw.sin());
                    let up = right.cross(forward(self.yaw, self.pitch));
                    let k = self.distance * 0.0016;
                    let centre = self.orbit_centre.unwrap_or(self.target);
                    self.orbit_centre = Some(centre - right * p.dx * k + up * p.dy * k);
                    return;
                }
                self.yaw = wrap_angle(self.yaw - p.dx * 0.0055);
                self.pitch = (self.pitch - p.dy * 0.0055).clamp(-1.5, 1.5);
            }
            PointerKind::Wheel => {
                self.last_input = now;
                let steps = p.wheel / 100.0;
                if self.mode == CameraMode::Fly {
                    self.fly_speed = (self.fly_speed * 1.15f32.powf(-steps)).clamp(2.0, 600.0);
                } else {
                    self.distance = (self.distance * 1.12f32.powf(steps)).clamp(2.0, 2500.0);
                }
            }
        }
    }

    pub fn key(&mut self, code: &str, down: bool) {
        let bit = key_bit(code);
        if down {
            self.keys |= bit;
        } else {
            self.keys &= !bit;
        }
    }

    /// Whether a drag (or a held key) is moving the camera.
    pub fn busy(&self) -> bool {
        self.drag.is_some() || self.keys != 0
    }

    pub fn view(&self) -> Mat4 {
        Mat4::look_to_rh(self.eye, self.look, self.up)
    }

    pub fn projection(&self) -> Mat4 {
        Mat4::perspective_infinite_reverse_rh(self.fov_y, self.aspect.max(0.01), NEAR)
    }

    pub fn view_projection(&self) -> Mat4 {
        self.projection() * self.view()
    }

    /// Where the camera looks: the Follow/Orbit target, or a point ahead in Fly.
    pub fn focus_point(&self) -> Vec3 {
        match self.mode {
            CameraMode::Follow | CameraMode::Orbit => self.target,
            CameraMode::Fly | CameraMode::Game => self.eye + self.look * 20.0,
        }
    }

    pub fn look(&self) -> Vec3 {
        self.look
    }

    /// The ray through a point of the screen (`x`, `y` in -1..1, y up).
    pub fn ray(&self, x: f32, y: f32) -> crate::picking::Ray {
        let inv = self.view_projection().inverse();
        let near = inv.project_point3(Vec3::new(x, y, 1.0));
        let far = inv.project_point3(Vec3::new(x, y, 0.5));
        crate::picking::Ray { origin: near, dir: (far - near).normalize_or(self.look) }
    }
}

fn yaw_of_look(look: Vec3) -> f32 {
    (-look.x).atan2(-look.z)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn yaw_zero_looks_down_minus_z_and_yaw_follows_a_rotation() {
        assert!((forward(0.0, 0.0) - Vec3::NEG_Z).length() < 1e-6);
        let facing_minus_x = Quat::from_rotation_y(std::f32::consts::FRAC_PI_2);
        let yaw = yaw_of(facing_minus_x);
        assert!((forward(yaw, 0.0) - Vec3::NEG_X).length() < 1e-5, "{}", forward(yaw, 0.0));
    }

    #[test]
    fn follow_sits_behind_the_character_and_eases_after_it() {
        let mut cam = Camera::new();
        let subject = Subject { target: Some(Vec3::new(10.0, 3.0, 0.0)), facing: Some(0.0), moving: false, game: None };
        cam.update(0.016, 0.0, &subject);
        // Facing -Z: the camera is behind (+Z) and above, looking at the target.
        assert!(cam.eye.z > 10.0 && cam.eye.y > 3.0, "{}", cam.eye);
        assert!((cam.focus_point() - Vec3::new(10.0, 3.0, 0.0)).length() < 1e-4);
        let moved = Subject { target: Some(Vec3::new(20.0, 3.0, 0.0)), ..subject };
        cam.update(0.016, 16.0, &moved);
        assert!(cam.target.x > 10.0 && cam.target.x < 20.0, "eases, not jumps: {}", cam.target);
        for k in 0..200 {
            cam.update(0.016, 32.0 + k as f64 * 16.0, &moved);
        }
        assert!((cam.target.x - 20.0).abs() < 0.01);
    }

    #[test]
    fn dragging_turns_the_camera_and_the_wheel_zooms() {
        let mut cam = Camera::new();
        let d0 = cam.distance;
        cam.pointer(&Pointer { kind: PointerKind::Down, buttons: 1, ..Default::default() }, 0.0);
        cam.pointer(&Pointer { kind: PointerKind::Move, dx: 100.0, dy: 0.0, buttons: 1, ..Default::default() }, 1.0);
        assert!((cam.yaw + 0.55).abs() < 1e-5);
        cam.pointer(&Pointer { kind: PointerKind::Up, ..Default::default() }, 2.0);
        cam.pointer(&Pointer { kind: PointerKind::Move, dx: 100.0, ..Default::default() }, 3.0);
        assert!((cam.yaw + 0.55).abs() < 1e-5, "no drag, no turn");
        cam.pointer(&Pointer { kind: PointerKind::Wheel, wheel: 100.0, ..Default::default() }, 4.0);
        assert!(cam.distance > d0);
    }

    #[test]
    fn fly_moves_with_the_keys_and_shift_is_faster() {
        let mut cam = Camera::new();
        cam.set_mode(CameraMode::Fly);
        cam.yaw = 0.0;
        cam.pitch = 0.0;
        let start = cam.eye;
        cam.key("KeyW", true);
        for k in 0..60 {
            cam.update(1.0 / 60.0, k as f64 * 16.0, &Subject::default());
        }
        let slow = start.z - cam.eye.z;
        assert!(slow > 20.0, "moved {slow} studs forward (-Z)");
        cam.key("ShiftLeft", true);
        let mid = cam.eye;
        for k in 0..60 {
            cam.update(1.0 / 60.0, 1000.0 + k as f64 * 16.0, &Subject::default());
        }
        assert!(mid.z - cam.eye.z > slow * 2.0);
        cam.key("KeyW", false);
        cam.key("ShiftLeft", false);
        assert!(!cam.busy());
    }

    #[test]
    fn game_mode_uses_the_clients_camera_and_rays_go_through_the_screen() {
        let mut cam = Camera::new();
        cam.set_mode(CameraMode::Game);
        let rot = Quat::from_rotation_y(0.3);
        cam.update(0.016, 0.0, &Subject { game: Some((Vec3::new(1.0, 2.0, 3.0), rot, 70.0)), ..Default::default() });
        assert!((cam.eye - Vec3::new(1.0, 2.0, 3.0)).length() < 1e-5);
        let ray = cam.ray(0.0, 0.0);
        assert!((ray.dir - rot * Vec3::NEG_Z).length() < 1e-3, "{}", ray.dir);
        // Without a client camera it falls back to following.
        let mut cam = Camera::new();
        cam.set_mode(CameraMode::Game);
        cam.update(0.016, 0.0, &Subject { target: Some(Vec3::ONE), ..Default::default() });
        assert!((cam.target - Vec3::ONE).length() < 1e-5);
    }
}
