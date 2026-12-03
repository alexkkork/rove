//! `TweenService:SmoothDamp(current, target, velocity, smoothTime, maxSpeed?, dt?)`.
//! Roblox (checked on a server) uses the critically damped spring every engine
//! calls SmoothDamp, in 32-bit floats: numbers and vectors move toward the
//! target without overshooting; a CFrame moves its position like a Vector3 and
//! turns about the axis to the target rotation, returning a velocity CFrame
//! whose position is the linear velocity and whose first matrix row is the
//! angular velocity. A missing dt is 1/60.
use super::world::{self, WorldRef};
use mlua::{Lua, MultiValue, ObjectLike, Value};

fn err(message: impl Into<String>) -> mlua::Error {
    mlua::Error::RuntimeError(message.into())
}

struct Spring {
    omega: f32,
    exp: f32,
    max_change: f32,
    dt: f32,
}

impl Spring {
    fn new(smooth_time: f32, max_speed: f32, dt: f32) -> Self {
        let smooth_time = smooth_time.max(0.0001);
        let omega = 2.0 / smooth_time;
        let x = omega * dt;
        let exp = 1.0 / (1.0 + x + 0.48 * x * x + 0.235 * x * x * x);
        Self { omega, exp, max_change: max_speed * smooth_time, dt }
    }

    /// One step for an N-dimensional value: (new value, new velocity).
    fn step<const N: usize>(&self, current: [f32; N], target: [f32; N], velocity: [f32; N]) -> ([f32; N], [f32; N]) {
        let original = target;
        let mut change: [f32; N] = std::array::from_fn(|i| current[i] - target[i]);
        let length = change.iter().map(|c| c * c).sum::<f32>().sqrt();
        if length > self.max_change && length > 0.0 {
            let scale = self.max_change / length;
            change.iter_mut().for_each(|c| *c *= scale);
        }
        let target: [f32; N] = std::array::from_fn(|i| current[i] - change[i]);
        let temp: [f32; N] = std::array::from_fn(|i| (velocity[i] + self.omega * change[i]) * self.dt);
        let mut velocity: [f32; N] = std::array::from_fn(|i| (velocity[i] - self.omega * temp[i]) * self.exp);
        let mut output: [f32; N] = std::array::from_fn(|i| target[i] + (change[i] + temp[i]) * self.exp);
        // No overshoot: past the original target, stop on it.
        let to_target: f32 = (0..N).map(|i| (original[i] - current[i]) * (output[i] - original[i])).sum();
        if to_target > 0.0 {
            output = original;
            velocity = std::array::from_fn(|i| (output[i] - original[i]) / self.dt);
        }
        (output, velocity)
    }
}

fn number(value: &Value) -> Option<f32> {
    match value {
        Value::Integer(n) => Some(*n as f32),
        Value::Number(n) => Some(*n as f32),
        _ => None,
    }
}

fn vector<const N: usize>(value: &Value) -> mlua::Result<[f32; N]> {
    if let Value::Vector(v) = value {
        let all = [v.x(), v.y(), v.z()];
        return Ok(std::array::from_fn(|i| all[i]));
    }
    let Value::UserData(ud) = value else { return Err(err("vector expected")) };
    let keys = ["X", "Y", "Z"];
    let mut out = [0.0f32; N];
    for (i, slot) in out.iter_mut().enumerate() {
        *slot = ud.get::<f64>(keys[i])? as f32;
    }
    Ok(out)
}

fn make_vector(lua: &Lua, kind: &str, values: &[f32]) -> mlua::Result<Value> {
    let ctor: mlua::Table = lua.globals().get(kind)?;
    let new: mlua::Function = ctor.get("new")?;
    let args: Vec<Value> = values.iter().map(|v| Value::Number(*v as f64)).collect();
    new.call(MultiValue::from_vec(args))
}

fn components(value: &Value) -> mlua::Result<Vec<f32>> {
    let Value::UserData(ud) = value else { return Err(err("CFrame expected")) };
    let parts: MultiValue = ud.call_method("GetComponents", ())?;
    parts.into_iter().map(|v| number(&v).ok_or_else(|| err("CFrame component expected"))).collect()
}

fn make_cframe(lua: &Lua, values: &[f32]) -> mlua::Result<Value> {
    make_vector(lua, "CFrame", values)
}

/// Rotation matrix rows from 12 CFrame components.
fn rotation(c: &[f32]) -> [[f32; 3]; 3] {
    [[c[3], c[4], c[5]], [c[6], c[7], c[8]], [c[9], c[10], c[11]]]
}

fn mul(a: &[[f32; 3]; 3], b: &[[f32; 3]; 3]) -> [[f32; 3]; 3] {
    std::array::from_fn(|r| std::array::from_fn(|c| (0..3).map(|k| a[r][k] * b[k][c]).sum()))
}

fn transpose(a: &[[f32; 3]; 3]) -> [[f32; 3]; 3] {
    std::array::from_fn(|r| std::array::from_fn(|c| a[c][r]))
}

/// Axis and angle of a rotation matrix.
fn axis_angle(m: &[[f32; 3]; 3]) -> ([f32; 3], f32) {
    let cos = ((m[0][0] + m[1][1] + m[2][2] - 1.0) * 0.5).clamp(-1.0, 1.0);
    let angle = cos.acos();
    let axis = [m[2][1] - m[1][2], m[0][2] - m[2][0], m[1][0] - m[0][1]];
    let length = axis.iter().map(|v| v * v).sum::<f32>().sqrt();
    if length < 1e-7 {
        if angle < 1e-4 {
            return ([0.0, 1.0, 0.0], 0.0);
        }
        // 180 degrees: the axis is the column of (m + I) with the largest norm.
        let col = |j: usize| [m[0][j] + if j == 0 { 1.0 } else { 0.0 }, m[1][j] + if j == 1 { 1.0 } else { 0.0 }, m[2][j] + if j == 2 { 1.0 } else { 0.0 }];
        let best = (0..3).map(col).max_by(|a, b| {
            let na: f32 = a.iter().map(|v| v * v).sum();
            let nb: f32 = b.iter().map(|v| v * v).sum();
            na.total_cmp(&nb)
        }).unwrap();
        let n = best.iter().map(|v| v * v).sum::<f32>().sqrt().max(1e-12);
        return (best.map(|v| v / n), angle);
    }
    (axis.map(|v| v / length), angle)
}

fn from_axis_angle(axis: [f32; 3], angle: f32) -> [[f32; 3]; 3] {
    let (s, c) = angle.sin_cos();
    let t = 1.0 - c;
    let [x, y, z] = axis;
    [
        [t * x * x + c, t * x * y - s * z, t * x * z + s * y],
        [t * x * y + s * z, t * y * y + c, t * y * z - s * x],
        [t * x * z - s * y, t * y * z + s * x, t * z * z + c],
    ]
}

pub(super) fn smooth_damp(lua: &Lua, ctx: &WorldRef, id: &str, args: MultiValue) -> mlua::Result<MultiValue> {
    if ctx.borrow().nodes.class_name(id) != Some("TweenService") {
        return Err(err("SmoothDamp requires TweenService"));
    }
    let a: Vec<Value> = args.into_iter().collect();
    let arg = |i: usize| a.get(i).cloned().unwrap_or(Value::Nil);
    let current = arg(0);
    let kind = world::luau_typeof(lua, &current);
    if !matches!(kind.as_str(), "number" | "Vector2" | "Vector3" | "CFrame") {
        return Err(err(format!(
            "Unsupported type ({kind}) for argument #1 in TweenService.SmoothDamp. SmoothDamp supports number, Vector2, Vector3, and CFrame."
        )));
    }
    let smooth_time = number(&arg(3)).ok_or_else(|| err("Argument 4 missing or nil"))?;
    let max_speed = number(&arg(4)).unwrap_or(f32::INFINITY);
    let dt = number(&arg(5)).unwrap_or(1.0 / 60.0);
    // Roblox (checked): a zero smoothTime lands on the target at rest.
    if smooth_time <= 0.0 {
        let zero = match kind.as_str() {
            "number" => Value::Number(0.0),
            "Vector2" => make_vector(lua, "Vector2", &[0.0, 0.0])?,
            "Vector3" => make_vector(lua, "Vector3", &[0.0, 0.0, 0.0])?,
            _ => make_cframe(lua, &[0.0; 12])?,
        };
        return Ok(MultiValue::from_vec(vec![arg(1), zero]));
    }
    let spring = Spring::new(smooth_time, max_speed, dt);
    let out = match kind.as_str() {
        "number" => {
            let target = number(&arg(1)).ok_or_else(|| err("Unable to cast value to float"))?;
            let velocity = number(&arg(2)).unwrap_or(0.0);
            let (value, velocity) = spring.step([number(&current).unwrap()], [target], [velocity]);
            vec![Value::Number(value[0] as f64), Value::Number(velocity[0] as f64)]
        }
        "Vector2" => {
            let (value, velocity) = spring.step(vector::<2>(&current)?, vector::<2>(&arg(1))?, vector::<2>(&arg(2)).unwrap_or([0.0; 2]));
            vec![make_vector(lua, "Vector2", &value)?, make_vector(lua, "Vector2", &velocity)?]
        }
        "Vector3" => {
            let (value, velocity) = spring.step(vector::<3>(&current)?, vector::<3>(&arg(1))?, vector::<3>(&arg(2)).unwrap_or([0.0; 3]));
            vec![make_vector(lua, "Vector3", &value)?, make_vector(lua, "Vector3", &velocity)?]
        }
        _ => {
            let cur = components(&current)?;
            let tgt = components(&arg(1))?;
            let vel = if world::luau_typeof(lua, &arg(2)) == "CFrame" { components(&arg(2))? } else { vec![0.0; 12] };
            let (position, linear) = spring.step([cur[0], cur[1], cur[2]], [tgt[0], tgt[1], tgt[2]], [vel[0], vel[1], vel[2]]);
            let cur_rot = rotation(&cur);
            let relative = mul(&rotation(&tgt), &transpose(&cur_rot));
            let (axis, angle) = axis_angle(&relative);
            let spin: f32 = (0..3).map(|i| axis[i] * vel[3 + i]).sum();
            let (turned, speed) = spring.step([0.0], [angle], [spin]);
            let new_rot = mul(&from_axis_angle(axis, turned[0]), &cur_rot);
            let mut value = vec![position[0], position[1], position[2]];
            value.extend(new_rot.iter().flatten());
            let mut velocity = vec![linear[0], linear[1], linear[2]];
            velocity.extend(axis.map(|v| v * speed[0]));
            velocity.extend([0.0; 6]);
            vec![make_cframe(lua, &value)?, make_cframe(lua, &velocity)?]
        }
    };
    Ok(MultiValue::from_vec(out))
}

#[cfg(test)]
mod tests {
    use super::Spring;

    #[test]
    fn matches_roblox_numbers() {
        // Roblox server: SmoothDamp(0, 10, 2, 0.3, 5, 0.1) -> 0.32028878, 3.7613984
        let (v, vel) = Spring::new(0.3, 5.0, 0.1).step([0.0], [10.0], [2.0]);
        assert!((v[0] - 0.320_288_8).abs() < 1e-5 && (vel[0] - 3.761_398).abs() < 1e-5, "{v:?} {vel:?}");
        // Overshoot stops on the target at rest.
        let (v, vel) = Spring::new(0.5, f32::INFINITY, 1.0).step([9.99], [10.0], [50.0]);
        assert_eq!((v[0], vel[0]), (10.0, 0.0));
    }
}
