//! Immutable CFrame value and its Luau constructors/math helpers.
//!
//! Matrices are stored row-major, while basis vectors are exposed as columns,
//! matching Roblox's CFrame convention. Position is kept as f64 to match the
//! snapshot format; native Luau Vector values retain the VM's f32 semantics.

use mlua::{
    AnyUserData, Lua, MetaMethod, MultiValue, UserData, UserDataFields, UserDataMethods, Value,
    Vector,
};
use serde_json::{json, Value as Json};

#[derive(Clone, Debug)]
pub struct CFrameValue {
    pub position: [f64; 3],
    pub rotation: [f64; 9],
    pub rotation_known: bool,
    source: Json,
}
impl PartialEq for CFrameValue {
    fn eq(&self, other: &Self) -> bool {
        self.position == other.position
            && self.rotation == other.rotation
            && self.rotation_known == other.rotation_known
    }
}

impl CFrameValue {
    pub fn new(position: [f64; 3], rotation: [f64; 9]) -> Self {
        Self {
            position,
            rotation,
            rotation_known: true,
            source: Json::Null,
        }
    }
    fn identity() -> Self {
        Self::new([0.0; 3], [1., 0., 0., 0., 1., 0., 0., 0., 1.])
    }
    /// Roblox stores CFrame components as float32: `CFrame.new(0.1, 0, 0).X`
    /// is 0.10000000149011612. Applied wherever a CFrame becomes a Lua value.
    pub fn to_f32(mut self) -> Self {
        for v in self.position.iter_mut().chain(self.rotation.iter_mut()) {
            if v.is_finite() {
                *v = *v as f32 as f64;
            }
        }
        self
    }
}

/// A CFrame as a Luau value holds it. mlua keeps a userdata's value in its own
/// allocation, which the Luau collector does not count, so scripts that make
/// CFrames every frame (cameras, character and tween scripts) leave many of
/// them waiting for a collection: in Natural Disaster Survival they were the
/// largest item on the VM thread (~16 MB). Every CFrame made for Luau is
/// rounded to float32 first (`to_f32`), so the twelve components are kept as
/// float32: 56 bytes instead of 136. Anything that is not exactly that (a
/// component that is not a float32 value, an unknown rotation, a received wire
/// form kept for encoding) is kept as is in `extra`, so `value()` always gives
/// back exactly the `CFrameValue` it was made from.
pub struct CFrameUd {
    /// Position, then the rotation matrix row by row.
    values: [f32; 12],
    extra: Option<Box<CFrameExtra>>,
}

struct CFrameExtra {
    /// The exact components, when one of them is not a float32 value.
    wide: Option<[f64; 12]>,
    rotation_known: bool,
    source: Json,
}

impl From<CFrameValue> for CFrameUd {
    fn from(c: CFrameValue) -> Self {
        let mut values = [0f32; 12];
        let mut exact = true;
        for (out, v) in values.iter_mut().zip(c.position.iter().chain(c.rotation.iter())) {
            *out = *v as f32;
            exact &= (*out as f64).to_bits() == v.to_bits();
        }
        let extra = if exact && c.rotation_known && c.source.is_null() {
            None
        } else {
            let wide = (!exact).then(|| {
                let mut wide = [0f64; 12];
                wide[..3].copy_from_slice(&c.position);
                wide[3..].copy_from_slice(&c.rotation);
                wide
            });
            Some(Box::new(CFrameExtra { wide, rotation_known: c.rotation_known, source: c.source }))
        };
        Self { values, extra }
    }
}

impl CFrameUd {
    #[inline]
    fn component(&self, index: usize) -> f64 {
        match self.extra.as_deref().and_then(|extra| extra.wide.as_ref()) {
            Some(wide) => wide[index],
            None => self.values[index] as f64,
        }
    }
    #[inline]
    pub fn position(&self) -> [f64; 3] {
        std::array::from_fn(|i| self.component(i))
    }
    #[inline]
    pub fn rotation(&self) -> [f64; 9] {
        std::array::from_fn(|i| self.component(3 + i))
    }
    #[inline]
    pub fn rotation_known(&self) -> bool {
        self.extra.as_deref().is_none_or(|extra| extra.rotation_known)
    }
    #[inline]
    fn source_is_null(&self) -> bool {
        self.extra.as_deref().is_none_or(|extra| extra.source.is_null())
    }
    /// The exact value this was made from.
    pub fn value(&self) -> CFrameValue {
        CFrameValue {
            position: self.position(),
            rotation: self.rotation(),
            rotation_known: self.rotation_known(),
            source: self.extra.as_deref().map_or(Json::Null, |extra| extra.source.clone()),
        }
    }
}

impl PartialEq for CFrameUd {
    fn eq(&self, other: &Self) -> bool {
        self.position() == other.position()
            && self.rotation() == other.rotation()
            && self.rotation_known() == other.rotation_known()
    }
}

/// The CFrame a userdata holds, if it is one.
pub(crate) fn userdata_value(u: &AnyUserData) -> mlua::Result<CFrameValue> {
    Ok(u.borrow::<CFrameUd>()?.value())
}

/// Whether a userdata is a CFrame.
pub(crate) fn is_cframe(u: &AnyUserData) -> bool {
    u.borrow::<CFrameUd>().is_ok()
}

/// A Luau CFrame holding exactly `c` (round it with `to_f32` first where a
/// script-visible CFrame is made).
pub(crate) fn new_userdata(lua: &Lua, c: CFrameValue) -> mlua::Result<AnyUserData> {
    lua.create_userdata(CFrameUd::from(c))
}

trait KnownRotation {
    fn known(&self) -> bool;
}
impl KnownRotation for CFrameValue {
    fn known(&self) -> bool {
        self.rotation_known
    }
}
impl KnownRotation for CFrameUd {
    fn known(&self) -> bool {
        self.rotation_known()
    }
}

fn err(s: impl Into<String>) -> mlua::Error {
    mlua::Error::RuntimeError(s.into())
}
pub(super) const IDENTITY_ROT: [f64; 9] = [1., 0., 0., 0., 1., 0., 0., 0., 1.];

#[inline]
fn frame_pose(v: &Value) -> mlua::Result<([f64; 3], [f64; 9])> {
    match v {
        Value::UserData(u) => {
            let c = u.borrow::<CFrameUd>()?;
            require_rotation(&*c)?;
            Ok((c.position(), c.rotation()))
        }
        _ => Err(err("CFrame expected")),
    }
}
#[inline]
fn vector(v: &Value) -> mlua::Result<[f64; 3]> {
    match v {
        Value::Vector(v) => Ok([v.x() as f64, v.y() as f64, v.z() as f64]),
        _ => Err(err("Vector3 expected")),
    }
}
#[inline]
fn native(v: [f64; 3]) -> Value {
    Value::Vector(Vector::new(v[0] as f32, v[1] as f32, v[2] as f32))
}
#[inline]
fn require_rotation(c: &impl KnownRotation) -> mlua::Result<()> {
    if c.known() {
        Ok(())
    } else {
        Err(err("CFrame rotation metadata is unavailable"))
    }
}
// Roblox does CFrame math in float32 (G3D's CoordinateFrame/Matrix3), with
// no fused multiply-add. Every product and sum below is rounded to float32,
// which on float32 inputs reproduces that arithmetic bit for bit (verified
// against a live Roblox server: CFrame.Angles matches in all 9 components).
#[inline]
fn r32(x: f64) -> f64 {
    x as f32 as f64
}
#[inline]
fn dot3_32(a: [f64; 3], b: [f64; 3]) -> f64 {
    r32(r32(r32(a[0] * b[0]) + r32(a[1] * b[1])) + r32(a[2] * b[2]))
}
#[inline]
fn rotate(r: [f64; 9], p: [f64; 3]) -> [f64; 3] {
    [
        dot3_32([r[0], r[1], r[2]], p),
        dot3_32([r[3], r[4], r[5]], p),
        dot3_32([r[6], r[7], r[8]], p),
    ]
}
#[inline]
fn transpose(r: [f64; 9]) -> [f64; 9] {
    [r[0], r[3], r[6], r[1], r[4], r[7], r[2], r[5], r[8]]
}
#[inline]
fn product(a: [f64; 9], b: [f64; 9]) -> [f64; 9] {
    let mut out = [0.; 9];
    for row in 0..3 {
        for col in 0..3 {
            out[row * 3 + col] = dot3_32(
                [a[row * 3], a[row * 3 + 1], a[row * 3 + 2]],
                [b[col], b[3 + col], b[6 + col]],
            );
        }
    }
    out
}

// ---- Roblox's float32 CFrame algorithms (each checked bit for bit against a
// live Roblox server with ~/artifacts/rove_luraph_ops_probe.lua).
fn quat_matrix32(q: [f64; 4]) -> [f64; 9] {
    let [x, y, z, w] = q;
    let two = |a: f64| r32(2. * a);
    [
        r32(1. - two(r32(r32(y * y) + r32(z * z)))),
        two(r32(r32(x * y) - r32(z * w))),
        two(r32(r32(x * z) + r32(y * w))),
        two(r32(r32(x * y) + r32(z * w))),
        r32(1. - two(r32(r32(x * x) + r32(z * z)))),
        two(r32(r32(y * z) - r32(x * w))),
        two(r32(r32(x * z) - r32(y * w))),
        two(r32(r32(y * z) + r32(x * w))),
        r32(1. - two(r32(r32(x * x) + r32(y * y)))),
    ]
}
// ---- CFrame:Lerp, as RobloxPlayer's CoordinateFrame lerp (Quat from
// Matrix3, slerp, Matrix3 from Quat), all float32. Bit-exact against a live
// server on 560 frame pairs, including the four-term sums' grouping.
#[inline]
fn sum4(p: [f32; 4]) -> f32 {
    (p[0] + p[1]) + (p[2] + p[3])
}
fn matrix_quat_lerp(m: [f32; 9]) -> [f32; 4] {
    let trace = (m[0] + m[4]) + m[8];
    if trace > 0.0 {
        let s = (trace + 1.0).sqrt();
        let f = 0.5 / s;
        return [f * (m[7] - m[5]), f * (m[2] - m[6]), f * (m[3] - m[1]), s * 0.5];
    }
    if m[0] > m[4] && m[0] > m[8] {
        let s = (((m[0] + 1.0) - m[4]) - m[8]).sqrt();
        let f = -0.5 / s;
        [s * -0.5, f * (m[1] + m[3]), f * (m[2] + m[6]), f * (m[7] - m[5])]
    } else if m[4] <= m[8] {
        let s = (((m[8] + 1.0) - m[0]) - m[4]).sqrt();
        let f = -0.5 / s;
        [f * (m[2] + m[6]), f * (m[5] + m[7]), s * -0.5, f * (m[3] - m[1])]
    } else {
        let s = (((m[4] + 1.0) - m[0]) - m[8]).sqrt();
        let f = -0.5 / s;
        [f * (m[1] + m[3]), s * -0.5, f * (m[5] + m[7]), f * (m[2] - m[6])]
    }
}
fn slerp_quat_lerp(q0: [f32; 4], q1: [f32; 4], t: f32) -> [f32; 4] {
    let d = sum4([q0[0] * q1[0], q0[1] * q1[1], q0[2] * q1[2], q0[3] * q1[3]]);
    let sign = 1f32.copysign(d);
    let mut c = d.abs();
    if c > 1.0 {
        c = 1.0;
    }
    // 0x3F7FF38C (0.99981): below it slerp, above it a normalized lerp.
    if c <= f32::from_bits(0x3F7F_F38C) {
        let inv = 1.0 / (1.0 - c * c).sqrt();
        let angle = c.acos();
        let w0 = ((1.0 - t) * angle).sin() * inv;
        let w1 = sign * ((angle * t).sin() * inv);
        std::array::from_fn(|i| q0[i] * w0 + q1[i] * w1)
    } else {
        let (w0, w1) = (1.0 - t, sign * t);
        let v: [f32; 4] = std::array::from_fn(|i| q0[i] * w0 + q1[i] * w1);
        let inv = 1.0 / sum4(v.map(|x| x * x)).sqrt();
        v.map(|x| x * inv)
    }
}
fn quat_matrix_lerp(q: [f32; 4]) -> [f64; 9] {
    let inv = 1.0 / sum4(q.map(|x| x * x)).sqrt();
    let [x, y, z, w] = q.map(|v| v * inv);
    let (x2, y2, z2) = (x + x, y + y, z + z);
    let (xx, xy, yy, zz) = (x * x2, x2 * y, y * y2, z * z2);
    [
        1.0 - (yy + zz),
        xy - z2 * w,
        x2 * z + y2 * w,
        xy + z2 * w,
        1.0 - (xx + zz),
        y2 * z - x2 * w,
        x2 * z - y2 * w,
        y2 * z + x2 * w,
        1.0 - (xx + yy),
    ]
    .map(|v: f32| v as f64)
}
#[inline]
fn compose_pose(ap: [f64; 3], ar: [f64; 9], bp: [f64; 3], br: [f64; 9]) -> CFrameValue {
    let q = rotate(ar, bp);
    CFrameValue::new(
        [r32(q[0] + ap[0]), r32(q[1] + ap[1]), r32(q[2] + ap[2])],
        product(ar, br),
    )
}
#[cfg(test)]
fn compose(a: &CFrameValue, b: &CFrameValue) -> CFrameValue {
    compose_pose(a.position, a.rotation, b.position, b.rotation)
}
/// `a * b` with Roblox's float32 arithmetic, as the `*` operator computes it.
pub(crate) fn compose_roblox(a: &CFrameValue, b: &CFrameValue) -> CFrameValue {
    compose_pose(a.position, a.rotation, b.position, b.rotation)
}
#[inline]
fn inverse_pose(pos: [f64; 3], rot: [f64; 9]) -> ([f64; 3], [f64; 9]) {
    let r = transpose(rot);
    let p = rotate(r, pos);
    ([-p[0], -p[1], -p[2]], r)
}
#[inline]
fn inverse(c: &CFrameValue) -> mlua::Result<CFrameValue> {
    require_rotation(c)?;
    // Roblox's server computes 0 - R^T p here: a zero position stays +0
    // (ToObjectSpace's own subtraction keeps inverse_pose's signs).
    let r = transpose(c.rotation);
    let p = rotate(r, c.position);
    Ok(CFrameValue::new([0. - p[0], 0. - p[1], 0. - p[2]], r))
}
#[inline]
fn columns(x: [f64; 3], y: [f64; 3], z: [f64; 3]) -> [f64; 9] {
    [x[0], y[0], z[0], x[1], y[1], z[1], x[2], y[2], z[2]]
}
fn euler(x: f64, y: f64, z: f64, yxz: bool) -> mlua::Result<CFrameValue> {
    // Roblox takes NaN and infinite angles too; the result is NaN.
    // G3D Matrix3::fromEulerAnglesXYZ / YXZ: X*Y*Z or Y*X*Z, with
    // float32 angles, sines and cosines.
    // Roblox takes sinf/cosf of the float angle (glibc's float functions);
    // rounding the double results differs by an ulp on ~11% of angles.
    let sc = |a: f64| {
        let a = a as f32;
        (a.sin() as f64, a.cos() as f64)
    };
    let (sx, cx) = sc(x);
    let (sy, cy) = sc(y);
    let (sz, cz) = sc(z);
    // The expanded products in float32, in G3D's operand order; this also
    // gives Roblox's signed zeros (Angles(0, 0.2, 0.3) has a -0).
    let (sx, cx, sy, cy, sz, cz) = (sx as f32, cx as f32, sy as f32, cy as f32, sz as f32, cz as f32);
    let rot: [f32; 9] = if yxz {
        [
            cy * cz + (sy * sx) * sz,
            (sy * sx) * cz - cy * sz,
            sy * cx,
            cx * sz,
            cx * cz,
            -sx,
            (cy * sx) * sz - sy * cz,
            sy * sz + (cy * sx) * cz,
            cy * cx,
        ]
    } else {
        [
            cy * cz,
            -(cy * sz),
            sy,
            cx * sz + (sx * sy) * cz,
            cx * cz - (sx * sy) * sz,
            -(sx * cy),
            sx * sz - (cx * sy) * cz,
            sx * cz + (cx * sy) * sz,
            cx * cy,
        ]
    };
    Ok(CFrameValue::new([0.; 3], rot.map(|v| v as f64)))
}
pub(crate) fn quat_unit(mut q: [f64; 4]) -> mlua::Result<[f64; 4]> {
    if !q.iter().all(|v| v.is_finite()) {
        return Err(err("CFrame quaternion must be finite"));
    }
    let scale = q.iter().fold(0f64, |a, v| a.max(v.abs()));
    if scale == 0. {
        return Err(err("CFrame quaternion must be nonzero"));
    }
    let mut sum = 0.;
    for x in &mut q {
        *x /= scale;
        sum += *x * *x;
    }
    let n = sum.sqrt();
    for x in &mut q {
        *x /= n;
    }
    Ok(q)
}
pub(crate) fn quat_matrix(q: [f64; 4]) -> [f64; 9] {
    let [x, y, z, w] = q;
    [
        1. - 2. * (y * y + z * z),
        2. * (x * y - z * w),
        2. * (x * z + y * w),
        2. * (x * y + z * w),
        1. - 2. * (x * x + z * z),
        2. * (y * z - x * w),
        2. * (x * z - y * w),
        2. * (y * z + x * w),
        1. - 2. * (x * x + y * y),
    ]
}
pub(crate) fn matrix_quat(r: [f64; 9]) -> mlua::Result<[f64; 4]> {
    if !r.iter().all(|v| v.is_finite()) {
        return Err(err("CFrame rotation must be finite"));
    }
    let trace = r[0] + r[4] + r[8];
    let q = if trace > 0. {
        let s = 2. * (trace + 1.).sqrt();
        [
            (r[7] - r[5]) / s,
            (r[2] - r[6]) / s,
            (r[3] - r[1]) / s,
            s / 4.,
        ]
    } else if r[0] >= r[4] && r[0] >= r[8] {
        let s = 2. * (1. + r[0] - r[4] - r[8]).max(0.).sqrt();
        [
            s / 4.,
            (r[1] + r[3]) / s,
            (r[2] + r[6]) / s,
            (r[7] - r[5]) / s,
        ]
    } else if r[4] >= r[8] {
        let s = 2. * (1. + r[4] - r[0] - r[8]).max(0.).sqrt();
        [
            (r[1] + r[3]) / s,
            s / 4.,
            (r[5] + r[7]) / s,
            (r[2] - r[6]) / s,
        ]
    } else {
        let s = 2. * (1. + r[8] - r[0] - r[4]).max(0.).sqrt();
        [
            (r[2] + r[6]) / s,
            (r[5] + r[7]) / s,
            s / 4.,
            (r[3] - r[1]) / s,
        ]
    };
    quat_unit(q)
}
pub(crate) fn slerp(a: [f64; 9], b: [f64; 9], alpha: f64) -> mlua::Result<[f64; 9]> {
    if alpha == 0. {
        return Ok(a);
    }
    if alpha == 1. {
        return Ok(b);
    }
    // Pure translation: both quaternions are exactly (0, 0, 0, 1).
    // Signed zeros and extrapolation still take the full numeric path.
    if alpha > 0. && alpha < 1.
        && a.map(f64::to_bits) == IDENTITY_ROT.map(f64::to_bits)
        && b.map(f64::to_bits) == IDENTITY_ROT.map(f64::to_bits)
    {
        return Ok(IDENTITY_ROT);
    }
    let qa = matrix_quat(a)?;
    let mut qb = matrix_quat(b)?;
    let mut d = (0..4).map(|i| qa[i] * qb[i]).sum::<f64>();
    if d < 0. {
        for x in &mut qb {
            *x = -*x;
        }
        d = -d;
    }
    d = d.clamp(0., 1.);
    let sine = (1. - d * d).max(0.).sqrt();
    let (wa, wb) = if sine > 1e-8 {
        let angle = sine.atan2(d);
        (
            ((1. - alpha) * angle).sin() / sine,
            (alpha * angle).sin() / sine,
        )
    } else {
        (1. - alpha, alpha)
    };
    let mut q = [0.; 4];
    for i in 0..4 {
        q[i] = wa * qa[i] + wb * qb[i];
    }
    Ok(quat_matrix(quat_unit(q)?))
}
/// CFrame:AngleBetween: the angle of A^T * B from its trace, in double
/// precision over the float components (each column's products summed,
/// then the columns). Bit-exact against a live server on 880 pairs.
fn angle_between(a: [f64; 9], b: [f64; 9]) -> f64 {
    let column = |c: usize| a[c] * b[c] + a[3 + c] * b[3 + c] + a[6 + c] * b[6 + c];
    let cos2 = column(0) + column(1) + column(2) - 1.0;
    (cos2 * cos2 * -0.25 + 1.0).max(0.0).sqrt().atan2(cos2 * 0.5)
}

// Euler angle extraction: G3D's Matrix3::toEulerAnglesXYZ and its five
// siblings with glibc's float atan2f/asinf (Roblox's servers), each
// returning its angles in the order its name spells. Roblox's server build
// treats |m| >= 1 - 7 * 2^-24 as the gimbal-lock case (probed on the float
// grid next to 1 for every order).
const EULER_HALF_PI: f32 = std::f32::consts::FRAC_PI_2;
const EULER_GIMBAL: f32 = 1.0 - 7.0 / 16_777_216.0;
fn euler_g3d(m: [f32; 9], order: usize) -> (f32, f32, f32) {
    let at = |y: f32, x: f32| y.atan2(x);
    let (g, hp) = (EULER_GIMBAL, EULER_HALF_PI);
    // (key element, its sign in the middle angle) per order, then the
    // regular and the two gimbal-lock formulas.
    match order {
        // XYZ -> (x, y, z)
        0 => {
            let v = m[2];
            if v >= g {
                (at(m[3], m[4]), hp, 0.0)
            } else if v <= -g {
                (-at(m[3], m[4]), -hp, 0.0)
            } else {
                (at(-m[5], m[8]), v.asin(), at(-m[1], m[0]))
            }
        }
        // XZY -> (x, z, y)
        1 => {
            let v = m[1];
            if v >= g {
                (at(-m[6], m[8]), -hp, 0.0)
            } else if v <= -g {
                (at(m[6], m[8]), hp, 0.0)
            } else {
                (at(m[7], m[4]), (-v).asin(), at(m[2], m[0]))
            }
        }
        // YZX -> (y, z, x)
        2 => {
            let v = m[3];
            if v >= g {
                (at(m[7], m[8]), hp, 0.0)
            } else if v <= -g {
                (-at(m[7], m[8]), -hp, 0.0)
            } else {
                (at(-m[6], m[0]), v.asin(), at(-m[5], m[4]))
            }
        }
        // YXZ -> (y, x, z)
        3 => {
            let v = m[5];
            if v >= g {
                (at(-m[1], m[0]), -hp, 0.0)
            } else if v <= -g {
                (at(m[1], m[0]), hp, 0.0)
            } else {
                (at(m[2], m[8]), (-v).asin(), at(m[3], m[4]))
            }
        }
        // ZXY -> (z, x, y)
        4 => {
            let v = m[7];
            if v >= g {
                (at(m[2], m[0]), hp, 0.0)
            } else if v <= -g {
                (-at(m[2], m[0]), -hp, 0.0)
            } else {
                (at(-m[1], m[4]), v.asin(), at(-m[6], m[8]))
            }
        }
        // ZYX -> (z, y, x)
        _ => {
            let v = m[6];
            if v >= g {
                (at(-m[1], -m[2]), -hp, 0.0)
            } else if v <= -g {
                (-at(m[1], m[2]), hp, 0.0)
            } else {
                (at(m[3], m[0]), (-v).asin(), at(m[7], m[8]))
            }
        }
    }
}
/// (x, y, z) angles for a RotationOrder value (XYZ = 0 ... ZYX = 5).
fn ordered_euler_xyz(r: [f64; 9], order: usize) -> (f64, f64, f64) {
    let (a, b, c) = euler_g3d(r.map(|v| v as f32), order);
    let (x, y, z) = match order {
        0 => (a, b, c),
        1 => (a, c, b),
        2 => (c, a, b),
        3 => (b, a, c),
        4 => (b, c, a),
        _ => (c, b, a),
    };
    (x as f64, y as f64, z as f64)
}
#[cfg(test)]
fn euler_angles(r: [f64; 9], yxz: bool) -> mlua::Result<(f64, f64, f64)> {
    Ok(ordered_euler_xyz(r, if yxz { 3 } else { 0 }))
}

/// musl's atanf (from FreeBSD e_atanf.c), in float32 arithmetic.
#[allow(dead_code)]
fn atanf_musl(x: f32) -> f32 {
    const ATANHI: [f32; 4] = [4.6364760399e-01, 7.8539812565e-01, 9.8279368877e-01, 1.5707962513e+00];
    const ATANLO: [f32; 4] = [5.0121582440e-09, 3.7748947079e-08, 3.4473217170e-08, 7.5497894159e-08];
    const AT: [f32; 5] = [3.3333328366e-01, -1.9999158382e-01, 1.4253635705e-01, -1.0648017377e-01, 6.1687607318e-02];
    let sign = x.is_sign_negative();
    let ix = x.to_bits() & 0x7fff_ffff;
    let mut x = x.abs();
    if ix >= 0x4c80_0000 {
        if x.is_nan() {
            return x;
        }
        let r = ATANHI[3] + ATANLO[3];
        return if sign { -r } else { r };
    }
    let id: i32;
    if ix < 0x3ee0_0000 {
        if ix < 0x3980_0000 {
            return if sign { -x } else { x };
        }
        id = -1;
    } else if ix < 0x3f98_0000 {
        if ix < 0x3f30_0000 {
            id = 0;
            x = (2.0 * x - 1.0) / (2.0 + x);
        } else {
            id = 1;
            x = (x - 1.0) / (x + 1.0);
        }
    } else if ix < 0x401c_0000 {
        id = 2;
        x = (x - 1.5) / (1.0 + 1.5 * x);
    } else {
        id = 3;
        x = -1.0 / x;
    }
    let z = x * x;
    let w = z * z;
    let s1 = z * (AT[0] + w * (AT[2] + w * AT[4]));
    let s2 = w * (AT[1] + w * AT[3]);
    let r = if id < 0 {
        x - x * (s1 + s2)
    } else {
        let i = id as usize;
        ATANHI[i] - ((x * (s1 + s2) - ATANLO[i]) - x)
    };
    if sign { -r } else { r }
}

/// musl's atan2f (from FreeBSD e_atan2f.c), in float32 arithmetic.
#[allow(dead_code)]
fn atan2f_musl(y: f32, x: f32) -> f32 {
    const PI: f32 = 3.1415927410e+00;
    const PI_LO: f32 = -8.7422776573e-08;
    if x.is_nan() || y.is_nan() {
        return x + y;
    }
    let (ix, iy) = (x.to_bits(), y.to_bits());
    if ix == 0x3f80_0000 {
        return atanf_musl(y);
    }
    let m = ((iy >> 31) & 1) | ((ix >> 30) & 2);
    let ix = ix & 0x7fff_ffff;
    let iy = iy & 0x7fff_ffff;
    if iy == 0 {
        return match m {
            0 | 1 => y,
            2 => PI,
            _ => -PI,
        };
    }
    if ix == 0 {
        return if m & 1 != 0 { -PI / 2.0 } else { PI / 2.0 };
    }
    if ix == 0x7f80_0000 {
        return if iy == 0x7f80_0000 {
            match m {
                0 => PI / 4.0,
                1 => -PI / 4.0,
                2 => 3.0 * PI / 4.0,
                _ => -3.0 * PI / 4.0,
            }
        } else {
            match m {
                0 => 0.0,
                1 => -0.0,
                2 => PI,
                _ => -PI,
            }
        };
    }
    if ix + (26 << 23) < iy || iy == 0x7f80_0000 {
        return if m & 1 != 0 { -PI / 2.0 } else { PI / 2.0 };
    }
    let z = if (m & 2) != 0 && iy + (26 << 23) < ix {
        0.0
    } else {
        atanf_musl((y / x).abs())
    };
    match m {
        0 => z,
        1 => -z,
        2 => PI - (z - PI_LO),
        _ => (z - PI_LO) - PI,
    }
}
fn rotation_axes(order: usize) -> mlua::Result<[usize; 3]> {
    match order {
        0 => Ok([0, 1, 2]),
        1 => Ok([0, 2, 1]),
        2 => Ok([1, 2, 0]),
        3 => Ok([1, 0, 2]),
        4 => Ok([2, 0, 1]),
        5 => Ok([2, 1, 0]),
        _ => Err(err("invalid Enum.RotationOrder")),
    }
}
/// The RotationOrder argument of ToEulerAngles: XYZ when not passed, else
/// it must be a RotationOrder item (nil included).
fn order_value(args: &MultiValue, index: usize) -> mlua::Result<usize> {
    if index >= args.len() {
        return Ok(0);
    }
    let item = match args.get(index) {
        Some(Value::UserData(u)) => super::enums::enum_item_type_name(u).map(|t| (u, t)),
        _ => None,
    };
    let Some((item, enum_type)) = item else {
        return Err(err("Invalid value for enum 'RotationOrder'"));
    };
    if enum_type != "RotationOrder" {
        return Err(err(format!(
            "Invalid type '{enum_type}' for enum 'RotationOrder'"
        )));
    }
    let n = super::enums::enum_item_value(item)?;
    if (0..6).contains(&n) {
        Ok(n as usize)
    } else {
        Err(err("Invalid value for enum 'RotationOrder'"))
    }
}
/// CFrame:FuzzyEq: each position component within eps * (|a| + 1) (just
/// eps when that overflows; NaN passes), then |A^T B - I|_F / sqrt(2) <= eps
/// in float32 (the server build divides by sqrtf(2), not the 1.4142 of the
/// Mac client; probed at eps-sized rotations).
fn fuzzy_eq(a: &CFrameValue, b: &CFrameValue, eps: f32) -> bool {
    for i in 0..3 {
        let (x, y) = (a.position[i] as f32, b.position[i] as f32);
        if x != y {
            let scale = x.abs() + 1.0;
            let tolerance = if scale == f32::INFINITY { eps } else { scale * eps };
            if (x - y).abs() > tolerance {
                return false;
            }
        }
    }
    let m = product(transpose(a.rotation), b.rotation);
    let mut sum = 0f32;
    for (i, v) in m.iter().enumerate() {
        let d = *v as f32 - if i % 4 == 0 { 1.0 } else { 0.0 };
        sum += d * d;
    }
    sum.sqrt() / std::f32::consts::SQRT_2 <= eps
}
pub(super) fn lerp_frame(a: &CFrameValue, b: &CFrameValue, t: f32) -> CFrameValue {
    if t == 1.0 {
        return CFrameValue::new(b.position, b.rotation);
    }
    if t == 0.0 {
        return CFrameValue::new(a.position, a.rotation);
    }
    let q = slerp_quat_lerp(
        matrix_quat_lerp(a.rotation.map(|v| v as f32)),
        matrix_quat_lerp(b.rotation.map(|v| v as f32)),
        t,
    );
    let p = std::array::from_fn(|i| {
        let (pa, pb) = (a.position[i] as f32, b.position[i] as f32);
        (pa + (pb - pa) * t) as f64
    });
    CFrameValue::new(p, quat_matrix_lerp(q))
}
/// CFrame:ToAxisAngle, as RobloxPlayer's Matrix3 toAxisAngle in float32.
// The `3.1415` threshold matches the native axis-angle extraction; keep it.
#[allow(clippy::approx_constant)]
fn to_axis_angle(c: &CFrameValue) -> (Value, f64) {
    let a = c.rotation.map(|v| v as f32);
    let cosine = (((a[0] + a[4]) + a[8]) + -1.0) * 0.5;
    // The axis from the largest diagonal element, near a half turn.
    let half_turn = || -> [f32; 3] {
        let (d0, d1, d2) = (a[0], a[4], a[8]);
        let z_axis = || {
            let s = (((d2 - d0) - d1) + 1.0).sqrt() * 0.5;
            let f = 0.5 / s;
            [f * a[2], f * a[5], s]
        };
        if d0 >= d1 {
            if d0 >= d2 {
                let s = (((d0 - d1) - d2) + 1.0).sqrt() * 0.5;
                let f = 0.5 / s;
                return [s, f * a[1], f * a[2]];
            }
            return z_axis();
        }
        if d1 < d2 {
            return z_axis();
        }
        let s = (((d1 - d0) - d2) + 1.0).sqrt() * 0.5;
        let f = 0.5 / s;
        [f * a[1], s, f * a[5]]
    };
    let vector = |v: [f32; 3]| Value::Vector(Vector::new(v[0], v[1], v[2]));
    if cosine <= -1.0 {
        return (vector(half_turn()), std::f32::consts::PI as f64);
    }
    if cosine >= 1.0 {
        return (vector([1.0, 0.0, 0.0]), 0.0);
    }
    let angle = cosine.acos();
    if angle <= 0.0001 {
        return (vector([1.0, 0.0, 0.0]), angle as f64);
    }
    if angle < 3.1415 {
        let mut axis = [a[7] - a[5], a[2] - a[6], a[3] - a[1]];
        let len = ((axis[0] * axis[0] + axis[1] * axis[1]) + axis[2] * axis[2]).sqrt();
        if len > 0.0 {
            let inv = 1.0 / len;
            axis = axis.map(|v| v * inv);
        }
        return (vector(axis), angle as f64);
    }
    (vector(half_turn()), angle as f64)
}
/// CFrame:Orthonormalize: RobloxPlayer's column Gram-Schmidt, float32 in
/// its operand order (a zero column gives NaN, not an error).
fn orthonormalize(r: [f64; 9]) -> [f64; 9] {
    let a = r.map(|v| v as f32);
    let (v1, v3, v2, v4, v5) = (a[1], a[2], a[3], a[6], a[7]);
    let v6 = 1.0 / ((a[0] * a[0] + v2 * v2) + v4 * v4).sqrt();
    let (v7, v8, v9) = (a[0] * v6, v2 * v6, v4 * v6);
    let (v10, v11) = (a[4], a[5]);
    let v12 = (v1 * v7 + v8 * v10) + v9 * v5;
    let (v13, v14, v15) = (v1 - v7 * v12, v10 - v8 * v12, v5 - v9 * v12);
    let v16 = 1.0 / (v15 * v15 + (v13 * v13 + v14 * v14)).sqrt();
    let (v17, v18, v19) = (v13 * v16, v14 * v16, v15 * v16);
    let v20 = a[8];
    let v21 = v20 * v19 + (v3 * v17 + v11 * v18);
    let v22 = (v7 * v3 + v8 * v11) + v9 * v20;
    let v23 = v3 - (v7 * v22 + v17 * v21);
    let v24 = v11 - (v8 * v22 + v18 * v21);
    let v25 = v20 - (v9 * v22 + v19 * v21);
    let v26 = 1.0 / (v25 * v25 + (v23 * v23 + v24 * v24)).sqrt();
    [v7, v17, v23 * v26, v8, v18, v24 * v26, v9, v19, v25 * v26].map(|v| v as f64)
}
fn components_tuple(
    c: &CFrameValue,
) -> mlua::Result<(f64, f64, f64, f64, f64, f64, f64, f64, f64, f64, f64, f64)> {
    require_rotation(c)?;
    Ok((
        c.position[0],
        c.position[1],
        c.position[2],
        c.rotation[0],
        c.rotation[1],
        c.rotation[2],
        c.rotation[3],
        c.rotation[4],
        c.rotation[5],
        c.rotation[6],
        c.rotation[7],
        c.rotation[8],
    ))
}
pub(crate) fn ordered_euler(x: f64, y: f64, z: f64, order: usize) -> mlua::Result<CFrameValue> {
    let axes = rotation_axes(order)?;
    // XYZ and YXZ are the same functions as fromEulerAnglesXYZ/YXZ.
    if axes == [0, 1, 2] {
        return euler(x, y, z, false);
    }
    if axes == [1, 0, 2] {
        return euler(x, y, z, true);
    }
    let sc = |a: f64| {
        let a = r32(a);
        (r32(a.cos()), r32(a.sin()))
    };
    let (cx, sx) = sc(x);
    let (cy, sy) = sc(y);
    let (cz, sz) = sc(z);
    let rotations = [
        [1., 0., 0., 0., cx, -sx, 0., sx, cx],
        [cy, 0., sy, 0., 1., 0., -sy, 0., cy],
        [cz, -sz, 0., sz, cz, 0., 0., 0., 1.],
    ];
    let mut r = [1., 0., 0., 0., 1., 0., 0., 0., 1.];
    for axis in axes {
        r = product(r, rotations[axis]);
    }
    Ok(CFrameValue::new([0.; 3], r))
}
#[cfg(test)]
fn ordered_euler_result(r: [f64; 9], order: usize) -> mlua::Result<(f64, f64, f64)> {
    rotation_axes(order)?;
    Ok(ordered_euler_xyz(r, order))
}
fn make_userdata(lua: &Lua, c: CFrameValue) -> mlua::Result<Value> {
    Ok(Value::UserData(new_userdata(lua, c.to_f32())?))
}

impl UserData for CFrameUd {
    fn add_fields<F: UserDataFields<Self>>(f: &mut F) {
        f.add_meta_field("__type", "CFrame");
        f.add_field_method_get("Position", |_, c| Ok(native(c.position())));
        // Lowercase alias used by builtin camera/poppercam scripts.
        f.add_field_method_get("p", |_, c| Ok(native(c.position())));
        f.add_field_method_get("X", |_, c| Ok(c.position()[0]));
        f.add_field_method_get("Y", |_, c| Ok(c.position()[1]));
        f.add_field_method_get("Z", |_, c| Ok(c.position()[2]));
        f.add_field_method_get("x", |_, c| Ok(c.position()[0]));
        f.add_field_method_get("y", |_, c| Ok(c.position()[1]));
        f.add_field_method_get("z", |_, c| Ok(c.position()[2]));
        f.add_field_method_get("Rotation", |lua, c| {
            require_rotation(c)?;
            make_userdata(lua, CFrameValue::new([0.; 3], c.rotation()))
        });
        for (name, axis) in [
            ("XVector", 0usize),
            ("RightVector", 0),
            ("YVector", 1),
            ("UpVector", 1),
            ("ZVector", 2),
        ] {
            f.add_field_method_get(name, move |_, c| {
                require_rotation(c)?;
                Ok(native([
                    c.rotation()[axis],
                    c.rotation()[3 + axis],
                    c.rotation()[6 + axis],
                ]))
            });
        }
        f.add_field_method_get("LookVector", |_, c| {
            require_rotation(c)?;
            Ok(native([-c.rotation()[2], -c.rotation()[5], -c.rotation()[8]]))
        });
        // Lowercase aliases used by builtin camera scripts.
        for (name, axis) in [
            ("xVector", 0usize),
            ("rightVector", 0),
            ("yVector", 1),
            ("upVector", 1),
            ("zVector", 2),
        ] {
            f.add_field_method_get(name, move |_, c| {
                require_rotation(c)?;
                Ok(native([
                    c.rotation()[axis],
                    c.rotation()[3 + axis],
                    c.rotation()[6 + axis],
                ]))
            });
        }
        f.add_field_method_get("lookVector", |_, c| {
            require_rotation(c)?;
            Ok(native([-c.rotation()[2], -c.rotation()[5], -c.rotation()[8]]))
        });
    }
    fn add_methods<M: UserDataMethods<Self>>(m: &mut M) {
        // Roblox prints all twelve components (position, then the rotation
        // matrix row by row) as 32-bit floats with 9 significant digits.
        m.add_meta_method(MetaMethod::ToString, |_, c, ()| {
            let r = c.rotation();
            let p = c.position();
            let parts = [
                p[0], p[1], p[2],
                r[0], r[1], r[2], r[3], r[4], r[5], r[6], r[7], r[8],
            ];
            Ok(parts.iter().map(|v| roblox_float_text(*v)).collect::<Vec<_>>().join(", "))
        });
        m.add_meta_method(MetaMethod::Eq, |_, a, b: AnyUserData| {
            Ok(b.borrow::<CFrameUd>().map(|b| a == &*b).unwrap_or(false))
        });
        m.add_meta_method(
            MetaMethod::NewIndex,
            |_, _, (key, _): (String, Value)| -> mlua::Result<()> {
                Err(err(format!("CFrame.{key} is read-only")))
            },
        );
        m.add_meta_function(MetaMethod::Mul, |lua, (left, right): (Value, Value)| {
            let (ap, ar) = operand_frame(lua, &left)?;
            match right {
                Value::Vector(v) => {
                    let p = rotate(ar, [v.x() as f64, v.y() as f64, v.z() as f64]);
                    Ok(native([p[0] + ap[0], p[1] + ap[1], p[2] + ap[2]]))
                }
                other => {
                    let is_cframe = matches!(&other, Value::UserData(u) if is_cframe(u));
                    if !is_cframe {
                        return Err(err(format!(
                            "invalid argument #2 (Vector3 expected, got {})",
                            super::world::luau_typeof(lua, &other)
                        )));
                    }
                    let (bp, br) = frame_pose(&other)?;
                    make_userdata(lua, compose_pose(ap, ar, bp, br))
                }
            }
        });
        for (meta, sign) in [(MetaMethod::Add, 1.), (MetaMethod::Sub, -1.)] {
            m.add_meta_function(meta, move |lua, (left, right): (Value, Value)| {
                let Some(u) = cframe_userdata(&left) else {
                    return Err(operand_error(lua, &left));
                };
                if !matches!(right, Value::Vector(_)) {
                    return Err(err(format!(
                        "invalid argument #2 (Vector3 expected, got {})",
                        super::world::luau_typeof(lua, &right)
                    )));
                }
                let o = vector(&right)?;
                let a = userdata_value(u)?;
                let pos = [
                    a.position[0] + sign * o[0],
                    a.position[1] + sign * o[1],
                    a.position[2] + sign * o[2],
                ];
                let c = if a.rotation_known {
                    CFrameValue::new(pos, a.rotation)
                } else {
                    let mut source = a.source.clone();
                    source["position"] = json!(pos.map(json_num_out));
                    CFrameValue {
                        position: pos,
                        rotation: a.rotation,
                        rotation_known: false,
                        source,
                    }
                };
                drop(a);
                make_userdata(lua, c)
            });
        }
        // Inverse and Lerp are reflection-bound on Roblox ("Argument 1
        // missing or nil", "Unable to cast double to CoordinateFrame"); the
        // other methods check a CFrame self like luaL_checkudata. Checked on
        // a live server, as are the zero-argument forms of the space
        // conversions (identity / zero vector).
        for name in ["Inverse", "inverse"] {
            m.add_function(name, |lua, args: MultiValue| {
                let c = reflect_cframe(lua, &args, 0)?;
                make_userdata(lua, inverse(&c)?)
            });
        }
        for name in ["Lerp", "lerp"] {
            m.add_function(name, |lua, args: MultiValue| {
                let a = reflect_cframe(lua, &args, 0)?;
                let b = reflect_cframe(lua, &args, 1)?;
                let t = super::arg_cast::reflect_float(lua, &args, 2)?;
                make_userdata(lua, lerp_frame(&a, &b, t))
            });
        }
        for (name, object) in [
            ("ToWorldSpace", false),
            ("toWorldSpace", false),
            ("ToObjectSpace", true),
            ("toObjectSpace", true),
        ] {
            m.add_function(name, move |lua, args: MultiValue| {
                let c = check_cframe(lua, &args, 0, name)?;
                let mut out = MultiValue::with_capacity(args.len().max(2) - 1);
                if args.len() <= 1 {
                    let only = if object {
                        inverse(&c)?
                    } else {
                        CFrameValue::new(c.position, c.rotation)
                    };
                    out.push_back(make_userdata(lua, only)?);
                    return Ok(out);
                }
                let (ap, ar) = if object {
                    inverse_pose(c.position, c.rotation)
                } else {
                    (c.position, c.rotation)
                };
                for i in 1..args.len() {
                    let b = check_cframe(lua, &args, i, name)?;
                    out.push_back(make_userdata(lua, compose_pose(ap, ar, b.position, b.rotation))?);
                }
                Ok(out)
            });
        }
        for (name, invert, translate) in [
            ("PointToWorldSpace", false, true),
            ("PointToObjectSpace", true, true),
            ("VectorToWorldSpace", false, false),
            ("VectorToObjectSpace", true, false),
            ("pointToWorldSpace", false, true),
            ("pointToObjectSpace", true, true),
            ("vectorToWorldSpace", false, false),
            ("vectorToObjectSpace", true, false),
        ] {
            m.add_function(name, move |lua, args: MultiValue| {
                let c = check_cframe(lua, &args, 0, name)?;
                let map = |v: [f64; 3]| {
                    if invert && translate {
                        // Roblox: R^T * (p - position), in float32.
                        let d = [
                            r32(v[0] - c.position[0]),
                            r32(v[1] - c.position[1]),
                            r32(v[2] - c.position[2]),
                        ];
                        rotate(transpose(c.rotation), d)
                    } else {
                        let r = if invert { transpose(c.rotation) } else { c.rotation };
                        let mut p = rotate(r, v);
                        if translate {
                            for i in 0..3 {
                                p[i] = r32(p[i] + c.position[i]);
                            }
                        }
                        p
                    }
                };
                let mut out = MultiValue::with_capacity(args.len().max(2) - 1);
                if args.len() <= 1 {
                    out.push_back(native(map([0.0; 3])));
                    return Ok(out);
                }
                for i in 1..args.len() {
                    let v = super::arg_cast::check_vector3(lua, &args, i, name)?;
                    out.push_back(native(map(v.map(|x| x as f64))));
                }
                Ok(out)
            });
        }
        for name in ["ToAxisAngle", "toAxisAngle"] {
            m.add_function(name, move |lua, args: MultiValue| {
                Ok(to_axis_angle(&check_cframe(lua, &args, 0, name)?))
            });
        }
        m.add_function("AngleBetween", |lua, args: MultiValue| {
            if args.len() != 2 {
                return Err(err(format!(
                    "Invalid number of arguments. CFrame:AngleBetween expected 2, got {}.",
                    args.len()
                )));
            }
            let a = check_cframe(lua, &args, 0, "AngleBetween")?;
            let b = check_cframe(lua, &args, 1, "AngleBetween")?;
            Ok(angle_between(a.rotation, b.rotation))
        });
        for (name, order) in [
            ("ToEulerAnglesXYZ", 0),
            ("toEulerAnglesXYZ", 0),
            ("ToEulerAnglesYXZ", 3),
            ("toEulerAnglesYXZ", 3),
            ("ToOrientation", 3),
            ("toOrientation", 3),
        ] {
            m.add_function(name, move |lua, args: MultiValue| {
                Ok(ordered_euler_xyz(check_cframe(lua, &args, 0, name)?.rotation, order))
            });
        }
        for name in ["ToEulerAngles", "toEulerAngles"] {
            m.add_function(name, move |lua, args: MultiValue| {
                let c = check_cframe(lua, &args, 0, name)?;
                Ok(ordered_euler_xyz(c.rotation, order_value(&args, 1)?))
            });
        }
        m.add_function("Orthonormalize", |lua, args: MultiValue| {
            let c = check_cframe(lua, &args, 0, "Orthonormalize")?;
            make_userdata(lua, CFrameValue::new(c.position, orthonormalize(c.rotation)))
        });
        m.add_function("FuzzyEq", |lua, args: MultiValue| {
            if args.len() <= 1 {
                return Err(err(format!(
                    "Invalid number of arguments: {}, CFrame.FuzzyEq expects 2 or 3.",
                    args.len()
                )));
            }
            let a = check_cframe(lua, &args, 0, "FuzzyEq")?;
            let b = check_cframe(lua, &args, 1, "FuzzyEq")?;
            let eps = if args.len() == 2 {
                1e-5f32
            } else {
                let eps = (super::arg_cast::check_number(lua, &args, 2, "FuzzyEq")? as f32).abs();
                // NaN passes this check and then compares false.
                if eps > 0.1 {
                    return Err(err(
                        "The eps value provided to FuzzyEq should be a small positive value <= 0.1",
                    ));
                }
                eps
            };
            Ok(fuzzy_eq(&a, &b, eps))
        });
        for name in ["GetComponents", "components"] {
            m.add_function(name, move |lua, args: MultiValue| {
                components_tuple(&check_cframe(lua, &args, 0, name)?)
            });
        }
    }
}

fn cframe_userdata(value: &Value) -> Option<&AnyUserData> {
    match value {
        Value::UserData(u) if is_cframe(u) => Some(u),
        _ => None,
    }
}
/// A CFrame self or argument checked like luaL_checkudata: "invalid
/// argument #2 to 'ToWorldSpace' (CFrame expected, got number)".
fn check_cframe(lua: &Lua, args: &MultiValue, index: usize, function: &str) -> mlua::Result<CFrameValue> {
    if let Some(u) = args.get(index).and_then(cframe_userdata) {
        let c = u.borrow::<CFrameUd>()?;
        require_rotation(&*c)?;
        return Ok(CFrameValue::new(c.position(), c.rotation()));
    }
    Err(super::arg_cast::type_error(lua, args, index, function, "CFrame"))
}
/// A reflection-cast CFrame argument ("Argument 2 missing or nil",
/// "Unable to cast Vector3 to CoordinateFrame").
fn reflect_cframe(lua: &Lua, args: &MultiValue, index: usize) -> mlua::Result<CFrameValue> {
    match args.get(index) {
        None | Some(Value::Nil) => Err(err(format!("Argument {} missing or nil", index + 1))),
        Some(value) => match cframe_userdata(value) {
            Some(u) => {
                let c = u.borrow::<CFrameUd>()?;
                require_rotation(&*c)?;
                Ok(CFrameValue::new(c.position(), c.rotation()))
            }
            None => Err(err(format!(
                "Unable to cast {} to CoordinateFrame",
                super::arg_cast::cast_source_name(lua, value)
            ))),
        },
    }
}
/// The left operand of a CFrame metamethod: "invalid argument #1 (CFrame
/// expected, got number)" when it is not a CFrame (`5 * cf`).
fn operand_error(lua: &Lua, value: &Value) -> mlua::Error {
    err(format!(
        "invalid argument #1 (CFrame expected, got {})",
        super::world::luau_typeof(lua, value)
    ))
}
fn operand_frame(lua: &Lua, value: &Value) -> mlua::Result<([f64; 3], [f64; 9])> {
    if cframe_userdata(value).is_none() {
        return Err(operand_error(lua, value));
    }
    frame_pose(value)
}

pub fn install(lua: &Lua) -> mlua::Result<()> {
    use super::arg_cast::{check_number, check_vector3, component, opt_vector3, reflect_float, reflect_vector3};
    let t = lua.create_table()?;
    // CFrame.new picks its overload from the argument count alone. Number
    // components convert like tonumber (anything else is 0); the Vector3
    // overloads type-check their arguments. Checked on Roblox.
    t.set(
        "new",
        lua.create_function(|lua, args: MultiValue| {
            let num = |i: usize| component(lua, &args, i) as f32;
            let pos3 = |i: usize| [num(i) as f64, num(i + 1) as f64, num(i + 2) as f64];
            let c = match args.len() {
                0 => CFrameValue::identity(),
                1 => CFrameValue::new(f32x3_f64(check_vector3(lua, &args, 0, "new")?), IDENTITY_ROT),
                2 => {
                    let pos = check_vector3(lua, &args, 0, "new")?;
                    let target = check_vector3(lua, &args, 1, "new")?;
                    CFrameValue::new(f32x3_f64(pos), g3d_look_at(pos, target))
                }
                3 => CFrameValue::new(pos3(0), IDENTITY_ROT),
                7 => CFrameValue::new(pos3(0), quat_matrix_new([num(3), num(4), num(5), num(6)])),
                12 => {
                    let mut r = [0.; 9];
                    for (i, v) in r.iter_mut().enumerate() {
                        *v = num(3 + i) as f64;
                    }
                    CFrameValue::new(pos3(0), r)
                }
                n => return Err(err(format!("Invalid number of arguments: {n}"))),
            };
            make_userdata(lua, c)
        })?,
    )?;
    t.set("Angles", euler_func(lua, false)?)?;
    t.set(
        "fromEulerAngles",
        lua.create_function(|lua, args: MultiValue| {
            let x = check_number(lua, &args, 0, "fromEulerAngles")?;
            let y = check_number(lua, &args, 1, "fromEulerAngles")?;
            let z = check_number(lua, &args, 2, "fromEulerAngles")?;
            let order = match args.get(3) {
                None => 0,
                Some(Value::UserData(item)) => match super::enums::enum_item_type_name(item) {
                    Some("RotationOrder") => super::enums::enum_item_value(item)? as usize,
                    Some(other) => {
                        return Err(err(format!("Invalid type '{other}' for enum 'RotationOrder'")))
                    }
                    None => return Err(err("Invalid value for enum 'RotationOrder'")),
                },
                Some(_) => return Err(err("Invalid value for enum 'RotationOrder'")),
            };
            make_userdata(lua, ordered_euler(x, y, z, order)?)
        })?,
    )?;
    t.set("fromEulerAnglesXYZ", euler_func(lua, false)?)?;
    t.set("fromEulerAnglesYXZ", euler_func(lua, true)?)?;
    t.set("fromOrientation", euler_func(lua, true)?)?;
    t.set(
        "lookAt",
        lua.create_function(|lua, args: MultiValue| {
            let at = check_vector3(lua, &args, 0, "lookAt")?;
            let target = check_vector3(lua, &args, 1, "lookAt")?;
            let up = opt_vector3(lua, &args, 2, "lookAt", [0., 1., 0.])?;
            make_userdata(lua, look_frame(at, sub_f(target, at), up))
        })?,
    )?;
    t.set(
        "lookAlong",
        lua.create_function(|lua, args: MultiValue| {
            let at = check_vector3(lua, &args, 0, "lookAlong")?;
            let direction = check_vector3(lua, &args, 1, "lookAlong")?;
            let up = opt_vector3(lua, &args, 2, "lookAlong", [0., 1., 0.])?;
            make_userdata(lua, look_frame(at, direction, up))
        })?,
    )?;
    t.set(
        "fromMatrix",
        lua.create_function(|lua, args: MultiValue| {
            let p = check_vector3(lua, &args, 0, "fromMatrix")?;
            let x = check_vector3(lua, &args, 1, "fromMatrix")?;
            let y = check_vector3(lua, &args, 2, "fromMatrix")?;
            // Without a z axis Roblox uses x cross y, unitized (a zero
            // product stays zero).
            let z = match args.len() {
                0..=3 => unitize_f(cross_f(x, y)),
                _ => check_vector3(lua, &args, 3, "fromMatrix")?,
            };
            make_userdata(
                lua,
                CFrameValue::new(f32x3_f64(p), columns(f32x3_f64(x), f32x3_f64(y), f32x3_f64(z))),
            )
        })?,
    )?;
    t.set(
        "fromAxisAngle",
        lua.create_function(|lua, args: MultiValue| {
            let axis = reflect_vector3(lua, &args, 0)?;
            let angle = reflect_float(lua, &args, 1)? as f64;
            // A zero axis gives NaN components, an overflowing one zero.
            let a = f32x3_f64(direction_f(axis));
            let (x, y, z) = (a[0], a[1], a[2]);
            let (s, c) = (r32(angle.sin()), r32(angle.cos()));
            let t = r32(1. - c);
            let (xym, xzm, yzm) = (r32(r32(x * y) * t), r32(r32(x * z) * t), r32(r32(y * z) * t));
            let (xs, ys, zs) = (r32(x * s), r32(y * s), r32(z * s));
            make_userdata(
                lua,
                CFrameValue::new(
                    [0.; 3],
                    [
                        r32(r32(r32(x * x) * t) + c),
                        r32(xym - zs),
                        r32(xzm + ys),
                        r32(xym + zs),
                        r32(r32(r32(y * y) * t) + c),
                        r32(yzm - xs),
                        r32(xzm - ys),
                        r32(yzm + xs),
                        r32(r32(r32(z * z) * t) + c),
                    ],
                ),
            )
        })?,
    )?;
    t.set(
        "fromRotationBetweenVectors",
        lua.create_function(|lua, args: MultiValue| {
            let from = check_vector3(lua, &args, 0, "fromRotationBetweenVectors")?;
            let to = check_vector3(lua, &args, 1, "fromRotationBetweenVectors")?;
            make_userdata(lua, CFrameValue::new([0.; 3], rotation_between(from, to)))
        })?,
    )?;
    t.set("identity", new_userdata(lua, CFrameValue::identity())?)?;
    t.set_readonly(true);
    lua.globals().set("CFrame", t)?;
    super::values::register_codec(
        lua,
        super::values::Codec {
            key: "$cframe",
            type_name: "CFrame",
            decode: decode,
            encode: encode,
        },
    )?;
    Ok(())
}
fn euler_func(lua: &Lua, yxz: bool) -> mlua::Result<mlua::Function> {
    // Reflection-bound on Roblox: three floats, each required.
    lua.create_function(move |lua, args: MultiValue| {
        use super::arg_cast::reflect_float;
        let x = reflect_float(lua, &args, 0)?;
        let y = reflect_float(lua, &args, 1)?;
        let z = reflect_float(lua, &args, 2)?;
        make_userdata(lua, euler(x as f64, y as f64, z as f64, yxz)?)
    })
}

// Float32 vector helpers for the constructors below. Each sum and product
// rounds to float32 in source order, as Roblox's own code does.
type F3 = [f32; 3];
const X_AXIS: F3 = [1., 0., 0.];
const Y_AXIS: F3 = [0., 1., 0.];
#[inline]
fn f32x3_f64(v: F3) -> [f64; 3] {
    [v[0] as f64, v[1] as f64, v[2] as f64]
}
#[inline]
fn dot_f(a: F3, b: F3) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}
#[inline]
fn cross_f(a: F3, b: F3) -> F3 {
    [a[1] * b[2] - a[2] * b[1], a[2] * b[0] - a[0] * b[2], a[0] * b[1] - a[1] * b[0]]
}
#[inline]
fn sub_f(a: F3, b: F3) -> F3 {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}
#[inline]
fn scale_f(a: F3, s: f32) -> F3 {
    [a[0] * s, a[1] * s, a[2] * s]
}
#[inline]
fn neg_f(a: F3) -> F3 {
    [-a[0], -a[1], -a[2]]
}
/// G3D `direction()`: times the reciprocal length, with no checks (a zero
/// vector becomes NaN, one whose squared length overflows becomes zero).
#[inline]
fn direction_f(a: F3) -> F3 {
    scale_f(a, 1. / dot_f(a, a).sqrt())
}
/// G3D `unitize()`: left unchanged when its length is 1e-6 or less.
#[inline]
fn unitize_f(a: F3) -> F3 {
    let m = dot_f(a, a).sqrt();
    if m > 1e-6 {
        scale_f(a, 1. / m)
    } else {
        a
    }
}
/// CFrame.new(position, lookAt): G3D's CoordinateFrame::lookAt with up = Y,
/// matched bit for bit against Roblox (including its signed zeros).
pub(super) fn g3d_look_at(pos: F3, target: F3) -> [f64; 9] {
    let look = direction_f(sub_f(target, pos));
    let mut up = Y_AXIS;
    if dot_f(look, up).abs() > 0.99 {
        up = X_AXIS;
        if dot_f(look, up).abs() > 0.99 {
            up = Y_AXIS;
        }
    }
    let up = unitize_f(sub_f(up, scale_f(look, dot_f(look, up))));
    let z = neg_f(look);
    let x = unitize_f(neg_f(cross_f(z, up)));
    let y = cross_f(z, x);
    columns(f32x3_f64(x), f32x3_f64(y), f32x3_f64(z))
}
/// Below this length look x up counts as parallel in CFrame.lookAt.
const LOOK_PARALLEL: f32 = 5e-7;
/// CFrame.lookAt / lookAlong (matched bit for bit against Roblox): right is
/// look x up, or look x X (then look x Y) when look is parallel to up.
/// Degenerate input gives NaN components rather than an error.
fn look_frame(at: F3, direction: F3, up: F3) -> CFrameValue {
    let look = direction_f(direction);
    let up = direction_f(up);
    let mut right = cross_f(look, up);
    if dot_f(right, right).sqrt() < LOOK_PARALLEL {
        right = cross_f(look, X_AXIS);
        if dot_f(right, right).sqrt() < LOOK_PARALLEL {
            right = cross_f(look, Y_AXIS);
        }
    }
    let right = direction_f(right);
    let up = cross_f(right, look);
    CFrameValue::new(
        f32x3_f64(at),
        columns(f32x3_f64(right), f32x3_f64(up), f32x3_f64(neg_f(look))),
    )
}
/// The 7-number CFrame.new: the quaternion times 1/|q| in float32 (a zero
/// or non-finite quaternion gives NaN components, as on Roblox).
fn quat_matrix_new(q: [f32; 4]) -> [f64; 9] {
    let [x, y, z, w] = q;
    let inv = 1. / (x * x + y * y + z * z + w * w).sqrt();
    quat_matrix32([(x * inv) as f64, (y * inv) as f64, (z * inv) as f64, (w * inv) as f64])
}
/// CFrame.fromRotationBetweenVectors: the half-way quaternion
/// (from x to, from.to + |from||to|). Opposite vectors (on Roblox even
/// (0,1,0) to (0.003,-1,0), but not (0.01,-1,0)) turn exactly half a circle
/// about from x X (or from x Y); a zero vector gives NaN components.
/// Roblox's own last bits come from an approximate square root and are not
/// reproduced: about half of the regular cases match bit for bit.
fn rotation_between(from: F3, to: F3) -> [f64; 9] {
    let (lf, lt) = (dot_f(from, from), dot_f(to, to));
    if !(lf.is_finite() && lt.is_finite()) {
        return [f64::NAN; 9];
    }
    let s = (lf * lt).sqrt();
    let w = dot_f(from, to) + s;
    let q = if s > 0. && w <= s * 1e-5 {
        let mut axis = cross_f(from, X_AXIS);
        if dot_f(axis, axis) < 1e-12 * lf {
            axis = cross_f(from, Y_AXIS);
        }
        let axis = direction_f(axis);
        [axis[0], axis[1], axis[2], 0.]
    } else {
        let c = cross_f(from, to);
        [c[0], c[1], c[2], w]
    };
    let [x, y, z, w] = q;
    let inv = 1. / (w * w + x * x + y * y + z * z).sqrt();
    quat_matrix32([(x * inv) as f64, (y * inv) as f64, (z * inv) as f64, (w * inv) as f64])
}
fn decode(lua: &Lua, j: &Json) -> mlua::Result<Value> {
    let raw = j
        .as_object()
        .and_then(|obj| {
            if obj.len() == 1 {
                obj.iter()
                    .next()
                    .and_then(|(k, v)| (k == "$cframe").then_some(v))
            } else {
                obj.get("$cframe")
            }
        })
        .unwrap_or(j);
    let raw_obj = raw
        .as_object()
        .ok_or_else(|| err("CFrame position missing"))?;

    let mut pos_arr = None;
    let mut rot_arr = None;
    for (k, v) in raw_obj {
        match k.as_str() {
            "position" => pos_arr = v.as_array(),
            "rotation" => rot_arr = v.as_array(),
            _ => {}
        }
    }

    let p = pos_arr.ok_or_else(|| err("CFrame position missing"))?;
    let Some([p0, p1, p2]) = p.as_slice().get(..3) else {
        return Err(err("CFrame position must have 3 components"));
    };
    if p.len() != 3 {
        return Err(err("CFrame position must have 3 components"));
    }
    let pos = [
        json_num(p0).ok_or_else(|| err("invalid CFrame position"))?,
        json_num(p1).ok_or_else(|| err("invalid CFrame position"))?,
        json_num(p2).ok_or_else(|| err("invalid CFrame position"))?,
    ];

    let c = if let Some(rot) = rot_arr {
        let Some([r0, r1, r2, r3, r4, r5, r6, r7, r8]) = rot.as_slice().get(..9) else {
            return Err(err("CFrame rotation must have 9 components"));
        };
        if rot.len() != 9 {
            return Err(err("CFrame rotation must have 9 components"));
        }
        let rotation = [
            json_num(r0).ok_or_else(|| err("invalid CFrame rotation"))?,
            json_num(r1).ok_or_else(|| err("invalid CFrame rotation"))?,
            json_num(r2).ok_or_else(|| err("invalid CFrame rotation"))?,
            json_num(r3).ok_or_else(|| err("invalid CFrame rotation"))?,
            json_num(r4).ok_or_else(|| err("invalid CFrame rotation"))?,
            json_num(r5).ok_or_else(|| err("invalid CFrame rotation"))?,
            json_num(r6).ok_or_else(|| err("invalid CFrame rotation"))?,
            json_num(r7).ok_or_else(|| err("invalid CFrame rotation"))?,
            json_num(r8).ok_or_else(|| err("invalid CFrame rotation"))?,
        ];
        CFrameValue::new(pos, rotation)
    } else if let Some(rotation) =
        wire_rotation(raw_obj).or_else(|| crate::live_physics::parse_frame_rotation(raw))
    {
        // Received CFrames carry a compact rotation id (1..=36) or a packed
        // quaternion instead of a matrix; physics already decodes both. Keep
        // the wire form so an untouched value encodes back exactly.
        CFrameValue {
            position: pos,
            rotation,
            rotation_known: true,
            source: raw.clone(),
        }
    } else {
        CFrameValue {
            position: pos,
            rotation: IDENTITY_ROT,
            rotation_known: false,
            source: raw.clone(),
        }
    };
    Ok(Value::UserData(new_userdata(lua, c.to_f32())?))
}
// A property's numeric rotation is a rotation id (36 values), not the physics
// packets' 24-value selector, so property values are decoded here first.
/// The rotation of a received CFrame that does not carry its nine numbers: a rotation id
/// (`rotation_id`, or a number under `rotation` for optional CFrames), or Roblox's 6-byte
/// compressed quaternion as hex (`packed_rotation` when the id is 0, or a string under
/// `rotation`).
pub(crate) fn wire_rotation(raw: &serde_json::Map<String, Json>) -> Option<[f64; 9]> {
    let packed = |value: Option<&Json>| {
        value
            .and_then(Json::as_str)
            .and_then(crate::live_physics::unpack_hex_quaternion_matrix)
    };
    match raw.get("rotation_id").and_then(Json::as_u64) {
        Some(0) => return packed(raw.get("packed_rotation")),
        Some(id) => return axis_aligned_rotation(id),
        None => {}
    }
    match raw.get("rotation") {
        Some(Json::Number(id)) => id.as_u64().and_then(axis_aligned_rotation),
        Some(Json::String(_)) => packed(raw.get("rotation")),
        _ => None,
    }
}

/// The rotation Roblox's wire format names by a small id instead of nine numbers: one of
/// the 24 axis-aligned rotations, `id = 6 * right + up + 1`, where `right` and `up` are the
/// faces (Right, Top, Back, Left, Bottom, Front) its first two columns point at.
pub(super) fn axis_aligned_rotation(id: u64) -> Option<[f64; 9]> {
    const FACES: [[f64; 3]; 6] = [
        [1., 0., 0.],
        [0., 1., 0.],
        [0., 0., 1.],
        [-1., 0., 0.],
        [0., -1., 0.],
        [0., 0., -1.],
    ];
    let index = id.checked_sub(1)?;
    let (right, up) = ((index / 6) as usize, (index % 6) as usize);
    if right >= 6 || right % 3 == up % 3 {
        return None;
    }
    let (x, y) = (FACES[right], FACES[up]);
    let z = [x[1] * y[2] - x[2] * y[1], x[2] * y[0] - x[0] * y[2], x[0] * y[1] - x[1] * y[0]];
    // Row-major, with x, y and z as the columns.
    Some([x[0], y[0], z[0], x[1], y[1], z[1], x[2], y[2], z[2]])
}

#[cfg(test)]
#[test]
fn rotation_ids_name_the_axis_aligned_rotations() {
    assert_eq!(axis_aligned_rotation(2), Some(IDENTITY_ROT));
    // 0x03: right stays +X, up points at Back (+Z).
    assert_eq!(axis_aligned_rotation(3), Some([1., 0., 0., 0., 0., -1., 0., 1., 0.]));
    // 0x14: right points at Left (-X), up stays +Y.
    assert_eq!(axis_aligned_rotation(0x14), Some([-1., 0., 0., 0., 1., 0., 0., 0., -1.]));
    assert_eq!(axis_aligned_rotation(1), None); // right and up on the same axis
    assert_eq!(axis_aligned_rotation(0), None);
    assert_eq!(axis_aligned_rotation(37), None);
    assert_eq!((1..=36).filter_map(axis_aligned_rotation).count(), 24);
    // The other wire forms of a received rotation.
    let obj = |v: Json| v.as_object().unwrap().clone();
    assert_eq!(wire_rotation(&obj(json!({"position":[0,0,0],"rotation":14}))), axis_aligned_rotation(14));
    // 0x0000_0000_00c0 packs the identity quaternion: w omitted (top bits 3), x = y = z = 0.
    let identity = wire_rotation(&obj(json!({"position":[0,0,0],"rotation_id":0,"packed_rotation":"0000000000c0"}))).unwrap();
    assert!(identity.iter().zip(IDENTITY_ROT).all(|(a, b)| (a - b).abs() < 1e-6), "{identity:?}");
    assert_eq!(
        wire_rotation(&obj(json!({"position":[0,0,0],"rotation":"0000000000c0"}))).map(|m| m.map(|v| v.round())),
        Some(IDENTITY_ROT)
    );
    assert_eq!(wire_rotation(&obj(json!({"position":[0,0,0]}))), None);
    assert_eq!(wire_rotation(&obj(json!({"position":[0,0,0],"rotation_id":0,"packed_rotation":"zz"}))), None);
}

fn encode(u: &AnyUserData) -> mlua::Result<Option<Json>> {
    let Ok(c) = u.borrow::<CFrameUd>() else {
        return Ok(None);
    };
    // CFrames are immutable, so a value that still carries its received wire
    // form (compact rotation id or packed quaternion) is unchanged.
    let raw = if c.rotation_known() && c.source_is_null() {
        let mut inner = serde_json::Map::new();
        inner.insert(
            "position".to_owned(),
            Json::Array(c.position().map(json_num_out).to_vec()),
        );
        inner.insert(
            "rotation".to_owned(),
            Json::Array(c.rotation().map(json_num_out).to_vec()),
        );
        Json::Object(inner)
    } else {
        c.value().source
    };
    let mut outer = serde_json::Map::new();
    outer.insert("$cframe".to_owned(), raw);
    Ok(Some(Json::Object(outer)))
}

#[inline]
fn json_num(v: &Json) -> Option<f64> {
    if let Some(n) = v.as_f64() {
        return Some(n);
    }
    let obj = v.as_object()?;
    let tag_val = if obj.len() == 1 {
        obj.iter()
            .next()
            .and_then(|(k, val)| (k == "$number").then_some(val))?
    } else {
        obj.get("$number")?
    };
    match tag_val.as_str() {
        Some("nan") => Some(f64::NAN),
        Some("inf") => Some(f64::INFINITY),
        Some("-inf") => Some(f64::NEG_INFINITY),
        _ => None,
    }
}
#[inline]
fn json_num_out(v: f64) -> Json {
    if v.is_finite() {
        serde_json::Number::from_f64(v)
            .map(Json::Number)
            .unwrap_or(Json::Null)
    } else {
        let s = if v.is_nan() {
            "nan"
        } else if v.is_sign_positive() {
            "inf"
        } else {
            "-inf"
        };
        let mut m = serde_json::Map::new();
        m.insert("$number".to_owned(), Json::String(s.to_owned()));
        Json::Object(m)
    }
}

#[cfg(test)]
#[path = "cframe_tests.rs"]
mod tests;

#[cfg(test)]
mod fast_path_tests {
    use super::*;

    #[test]
    fn stack_cframe_ctor_self_mul_and_variadic_space_transforms() {
        let lua = Lua::new();
        super::super::enums::install(&lua).unwrap();
        super::super::numeric::install(&lua).unwrap();
        install(&lua).unwrap();
        lua.load(
            r#"
            local cf = CFrame.new(3, 4, 5) * CFrame.Angles(0.3, -0.4, 0.5)
            local sq = cf * cf
            assert(sq:FuzzyEq(cf:ToWorldSpace(cf)))
            assert((cf:ToObjectSpace(cf)):FuzzyEq(CFrame.identity))
            assert(not pcall(function() return CFrame.new(1, 2) end))
            assert(not pcall(function() return CFrame.new(Vector3.zero, 5) end))

            -- >4 variadic arguments exercise MultiValue::with_capacity fast path
            local v1, v2, v3, v4, v5 =
                Vector3.new(1,0,0), Vector3.new(0,2,0), Vector3.new(0,0,3),
                Vector3.new(-1,2,-3), Vector3.new(4,-5,6)
            local w1, w2, w3, w4, w5 = cf:PointToWorldSpace(v1, v2, v3, v4, v5)
            local b1, b2, b3, b4, b5 = cf:PointToObjectSpace(w1, w2, w3, w4, w5)
            assert(b1:FuzzyEq(v1) and b2:FuzzyEq(v2) and b3:FuzzyEq(v3) and b4:FuzzyEq(v4) and b5:FuzzyEq(v5))

            local d1, d2, d3, d4, d5 = cf:VectorToWorldSpace(v1, v2, v3, v4, v5)
            local r1, r2, r3, r4, r5 = cf:VectorToObjectSpace(d1, d2, d3, d4, d5)
            assert(r1:FuzzyEq(v1) and r2:FuzzyEq(v2) and r3:FuzzyEq(v3) and r4:FuzzyEq(v4) and r5:FuzzyEq(v5))
            "#,
        )
        .exec()
        .unwrap();
    }
}

/// A float as Roblox prints datatype components: the 32-bit value with up to
/// 9 significant digits (C "%.9g"), and no negative zero.
/// A float component as Vector2, UDim, UDim2, Rect, Ray and Region3 print
/// it on Roblox: 9 significant digits, "-0" kept, and non-finite values as
/// "NAN", "INF" and "-INF".
pub(crate) fn roblox_float_text_caps(value: f64) -> String {
    if value.is_nan() {
        "NAN".into()
    } else if value.is_infinite() {
        if value > 0.0 { "INF".into() } else { "-INF".into() }
    } else if value == 0.0 {
        if value.is_sign_negative() { "-0".into() } else { "0".into() }
    } else {
        roblox_float_text(value)
    }
}
pub(crate) fn roblox_float_text(value: f64) -> String {
    let v = value as f32 as f64;
    let v = if v == 0.0 { 0.0 } else { v };
    let mut buf = [0u8; 64];
    let written = unsafe {
        libc::snprintf(buf.as_mut_ptr().cast(), buf.len(), b"%.9g\0".as_ptr().cast(), v)
    };
    String::from_utf8_lossy(&buf[..written.max(0) as usize]).into_owned()
}
