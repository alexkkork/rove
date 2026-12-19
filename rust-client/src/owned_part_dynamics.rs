//! Bounded isolated-box dynamics, ported from scripts/owned_part_dynamics.py.
//! Static material contacts, body loads and capped linear and angular drives.
use super::owned_part_poses::PartFrame;
pub(crate) use crate::rust_host::frame_phases::local_physics::{AngularDrive, AngularTarget};
use rove_client_core::physics::{sweep_aabb_oriented_records, OrientedBox, OrientedSurface};

#[derive(Debug,Clone,Copy)]
pub(crate) struct Belt {
    pub index: usize,
    pub center: [f64;3],
    pub linear: [f64;3],
    pub angular: [f64;3],
}

#[derive(Debug, Default)]
pub(crate) struct Loads {
    pub water: Option<std::sync::Arc<crate::save_game::terrain::Liquid>>,
    pub mesh_volume: Option<f64>,
    pub air: Option<(crate::rust_host::frame_phases::local_physics::OwnedAir,f64)>,
    /// Upward support patches (area, friction, surface velocity) for stacks.
    pub floor_patches: Vec<(f64,f64,[f64;3])>,
    pub ceiling_patches: Vec<(f64,f64,[f64;3])>,
    /// Side contacts: normal, patch area, friction, tangential belt velocity.
    pub wall_patches: Vec<([f64;3],f64,f64,[f64;3])>,
    /// Downward load per unit mass from boxes above. Only affects traction
    /// at a supporting surface, never airborne acceleration.
    pub stack_pressure: f64,
    pub peers: Vec<std::sync::Arc<str>>,
    pub primitive: Option<i64>,
    /// Empty for all-box geometry; missing trailing entries are blocks.
    pub shapes: Vec<u8>,
    pub hulls: Vec<(usize,crate::rust_host::geometry::FixedGeometry)>,
    pub moving_mesh: Option<std::sync::Arc<crate::rust_host::geometry::FixedGeometry>>,
    pub belts: Vec<Belt>,
    /// Friction and elasticity in the original sweep geometry order.
    pub contacts: Vec<(f64,f64)>,
    pub positions: Vec<crate::rust_host::frame_phases::local_physics::OwnedPosition>,
    pub orientations: Vec<crate::rust_host::frame_phases::local_physics::OwnedOrientation>,
    pub velocity_drives: Vec<crate::rust_host::frame_phases::local_physics::OwnedLinear>,
    pub mass: f64,
    pub world_moments: Vec<WorldMoment>,
    pub inverse_moments: [f64; 3],
    pub wedge: Option<Box<([f64;3],[[f64;3];3])>>,
    pub extra_linear: Vec<Servo>,
    pub extra_angular: Vec<AngularDrive>,
    pub angular: Option<AngularDrive>,
    pub local_linear: [f64; 3],
    pub local_angular: [f64; 3],
    pub acceleration: [f64;3],
    pub servo: Option<Servo>,
}

#[derive(Debug)]
pub(crate) enum WorldMoment {
    Torque([f64; 3]),
    ForceAt { force: [f64; 3], local_arm: [f64; 3] },
    Rotating { vector: [f64;3], spin: [f64;3], arm: Option<[f64;3]> },
}

// Mean of a constant-rate Rodrigues rotation over one integration step.
// Only the component perpendicular to the axis sweeps an arc.
fn mean_rotated(v:[f64;3], spin:[f64;3], time:f64, h:f64) -> [f64;3] {
    let rate = dot(spin,spin).sqrt();
    if rate < 1e-12 { return v; }
    let axis = spin.map(|x| x/rate);
    let along = dot(axis,v);
    let half = rate*h*0.5;
    let scale = if half.abs()<1e-8 { 1. } else { half.sin()/half };
    let (s,c) = (rate*time+half).sin_cos();
    std::array::from_fn(|i| {
        let (j,k) = ((i+1)%3,(i+2)%3);
        let parallel = axis[i]*along;
        parallel + scale*(c*(v[i]-parallel)+s*(axis[j]*v[k]-axis[k]*v[j]))
    })
}

impl Loads {
    pub(crate) fn water_step(&self, grid:&crate::save_game::terrain::Liquid,
        p:&mut PartFrame,size:[f64;3],gravity:f64,h:f64,shared_vertical:bool) -> bool {
        use crate::rust_host::geometry::{part_mass_properties,terrain_voxels::water};
        let shape=self.primitive.unwrap_or(1);
        let wet=self.moving_mesh.as_ref()
            .and_then(|mesh|water::received_mesh(grid,mesh,p.position,&p.rotation,size))
            .unwrap_or_else(||water::received(grid,shape as u8,p.position,&p.rotation,size));
        if wet.fraction<=0. || self.mass<=0. {return false;}
        let volume=self.mesh_volume.unwrap_or_else(||part_mass_properties::primitive_volume(size,shape));
        let displaced=volume*wet.fraction;
        let ratio=displaced/self.mass;
        // Gravity is integrated later by the motion solver. Evaluate the
        // implicit water drag after gravity, then remove that advance.
        let mut velocity=p.linear;
        // A joint or resting contact can balance buoyancy. Dampen only
        // existing velocity until the solver shares the impulse.
        let advance=gravity*h*(ratio-1.);
        if !shared_vertical {velocity[1]+=advance;}
        let drag=h*ratio*(10.+0.3*dot(velocity,velocity).sqrt().min(60.));
        let stiffness=gravity*h*h*volume*wet.gradient/self.mass;
        p.linear=velocity.map(|v|v/(1.+drag));
        p.linear[1]=velocity[1]/(1.+drag+stiffness)+gravity*h;
        if shared_vertical {p.linear[1]+=advance;}
        let rotate=|v:[f64;3]| -> [f64;3] {
            std::array::from_fn(|i|(0..3).map(|j|p.rotation[3*i+j]*v[j]).sum())
        };
        let offset=rotate(self.center_offset());
        let arm:[f64;3]=std::array::from_fn(|i|wet.center[i]-p.position[i]-offset[i]);
        let lift=gravity*displaced;
        let torque=WorldMoment::Torque([-arm[2]*lift,0.,arm[0]*lift]);
        let turn=rotate(self.resolve_moments(&[torque],[0.;3],&p.rotation,0.,h,&mut [0.;3]));
        p.angular=std::array::from_fn(|i|(p.angular[i]+h*turn[i])/(1.+8.*h*ratio));
        true
    }
    pub(crate) fn joint_inertia(&self, diagonal:[f64;3]) -> JointInertia<'_> {
        JointInertia { diagonal, wedge:self.wedge.as_deref() }
    }
    pub fn belt(&self,index: usize,point: [f64;3],normal: [f64;3]) -> [f64;3] {
        let Some(b) = self.belts.iter().find(|b| b.index == index) else { return [0.;3] };
        let velocity = std::array::from_fn(|i| {
            let (j,k) = ((i+1)%3,(i+2)%3);
            b.linear[i]+b.angular[j]*(point[k]-b.center[k])-b.angular[k]*(point[j]-b.center[j])
        });
        let along = dot(velocity,normal);
        std::array::from_fn(|i| velocity[i]-normal[i]*along)
    }

    fn support_velocity(&self,index: usize,center: [f64;3],n: [f64;3],floor: OrientedBox) -> [f64;3] {
        if self.belts.is_empty() { return [0.;3]; }
        // Project onto the actual support plane. Sampling at the box center
        // exaggerates the tangential speed of a horizontal-axis roller.
        let radius: f64 = (0..3).map(|i| floor.half_size[i] *
            (0..3).map(|j| floor.rotation[3*j+i]*n[j]).sum::<f64>().abs()).sum();
        let depth = dot(center,n)-dot(floor.center,n)-radius;
        self.belt(index,std::array::from_fn(|i| center[i]-depth*n[i]),n)
    }
    pub(crate) fn inverse_tensor(&self) -> Option<&[[f64;3];3]> {
        self.wedge.as_ref().map(|w|&w.1)
    }

    pub(crate) fn center_offset(&self) -> [f64;3] {
        self.wedge.as_ref().map_or([0.;3],|w|w.0)
    }

    pub(crate) fn moments_at(&self, rotation: &[f64;9], time:f64, h:f64, external:&mut [f64;3]) -> [f64;3] {
        self.resolve_moments(&self.world_moments,self.local_angular,rotation,time,h,external)
    }

    pub(crate) fn resolve_moments(&self,moments:&[WorldMoment],mut a:[f64;3],
        rotation:&[f64;9],time:f64,h:f64,external:&mut [f64;3]) -> [f64;3] {
        for moment in moments {
            let (world,arm) = match *moment {
                WorldMoment::Torque(t) => (t,None),
                WorldMoment::ForceAt { force, local_arm } => (force,Some(local_arm)),
                WorldMoment::Rotating { vector,spin,arm } => {
                    let value = mean_rotated(vector,spin,time,h);
                    if arm.is_some() {
                        for i in 0..3 { external[i] += value[i]/self.mass; }
                    }
                    (value,arm)
                }
            };
            let local: [f64;3] = std::array::from_fn(|i|
                (0..3).map(|j| rotation[3*j+i] * world[j]).sum());
            let torque = std::array::from_fn(|i| {
                let (j,k) = ((i+1)%3,(i+2)%3);
                match arm {
                    None => local[i],
                    Some(r) => r[j]*local[k] - r[k]*local[j],
                }
            });
            for i in 0..3 {
                a[i] += self.inverse_tensor().map_or_else(
                    || torque[i]*self.inverse_moments[i], |tensor|dot(tensor[i],torque));
            }
        }
        a
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Servo {
    // None is a velocity drive. Position drives include a damping coefficient.
    pub position_damping: Option<f64>,
    pub target: [f64; 3],
    pub max_force: [f64; 3],
    pub gain: f64,
    pub mass: f64,
}

#[derive(Clone,Copy)]
pub(crate) struct JointInertia<'a> {
    pub diagonal:[f64;3],
    pub wedge:Option<&'a ([f64;3],[[f64;3];3])>,
}

impl Servo {
    pub(crate) fn validated(self) -> Result<Self, &'static str> {
        if self.position_damping.is_some_and(|d| !(0.0..=1e12).contains(&d)) {
            return Err("invalid_position_servo");
        }
        if !self.mass.is_finite() || self.mass <= 0.
            || !(0.0..=1e12).contains(&self.gain)
            || self.max_force.iter().any(|v| *v != f64::INFINITY && !(0.0..=1e20).contains(v))
            || self.target.iter().any(|v| !v.is_finite() || v.abs() >= 1e9)
        {
            return Err(if self.position_damping.is_some() {
                "invalid_position_servo"
            } else {
                "invalid_velocity_servo"
            });
        }
        Ok(self)
    }
}

fn dot(a: [f64; 3], b: [f64; 3]) -> f64 {
    (0..3).map(|i| a[i] * b[i]).sum()
}
/// Resist predicted tangential slip up to the available normal load.
/// Capping at zero slip also lets static friction balance a small push.
pub(crate) fn support_drag(a: &mut [f64;3], v: [f64;3], dt: f64, n: [f64;3], limit: f64) {
    if limit <= 0. || dot(v,n) > 1e-8 || dot(*a,n) > 1e-8 { return; }
    let free = std::array::from_fn(|i| v[i]+dt*a[i]);
    let normal = dot(free,n);
    let slip = std::array::from_fn(|i| free[i]-normal*n[i]);
    let speed = dot(slip,slip).sqrt();
    if speed > 0. {
        let scale = (limit/speed).min(1./dt);
        for i in 0..3 { a[i] -= scale*slip[i]; }
    }
}

fn outward(mut v: [f64; 3], normals: &[[f64; 3]]) -> [f64; 3] {
    for _ in 0..4 {
        let mut changed = false;
        for n in normals {
            let d = dot(v, *n);
            if d < -1e-10 {
                for i in 0..3 {
                    v[i] -= d * n[i];
                }
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    v
}
fn box_basis(size: [f64; 3], r: [f64; 9]) -> Result<([f64; 3], [f64; 9]), &'static str> {
    if size.iter().any(|v| !v.is_finite() || *v <= 0.)
        || !super::physics_sender::validate_rotation(r)
    {
        return Err("invalid_box");
    }
    for row in r.chunks_exact(3) {
        let mut nonzero = row.iter().filter(|v| v.abs() > 1e-8);
        if nonzero.next().is_none_or(|v| (v.abs() - 1.).abs() > 1e-8) || nonzero.next().is_some() {
            return Ok((size.map(|s| s * 0.5), r));
        }
    }
    Ok((std::array::from_fn(|i| {
        (0..3).map(|j| r[i * 3 + j].abs() * size[j] * 0.5).sum()
    }), rove_client_core::physics::IDENTITY_ROTATION))
}

// The same stable minimum-axis tie handling as the Python model. All axes
// are normalized, so the correction budget is in world units.
fn correction(p: [f64; 3], h: [f64; 3], b: OrientedBox) -> Option<(f64, [f64; 3])> {
    let world = [[1., 0., 0.], [0., 1., 0.], [0., 0., 1.]];
    let axes: [[f64; 3]; 3] =
        std::array::from_fn(|j| std::array::from_fn(|i| b.rotation[i * 3 + j]));
    let mut candidates = [[0.;3];15];
    candidates[..3].copy_from_slice(&world);
    candidates[3..6].copy_from_slice(&axes);
    let mut count = 6;
    for a in world {
        for b in axes {
            let c = [
                a[1] * b[2] - a[2] * b[1],
                a[2] * b[0] - a[0] * b[2],
                a[0] * b[1] - a[1] * b[0],
            ];
            let length = dot(c, c).sqrt();
            if length > 1e-12 {
                candidates[count] = c.map(|v| v / length);
                count += 1;
            }
        }
    }
    let delta = std::array::from_fn(|i| p[i] - b.center[i]);
    let mut best: Option<(f64, [f64; 3])> = None;
    for &axis in &candidates[..count] {
        let d = dot(delta, axis);
        let ra = (0..3).map(|i| h[i] * axis[i].abs()).sum::<f64>();
        let rb = (0..3)
            .map(|i| b.half_size[i] * dot(axis, axes[i]).abs())
            .sum::<f64>();
        let depth = ra + rb - d.abs();
        if depth <= 1e-10 * (ra + rb).max(1.) {
            return None;
        }
        if best.is_none_or(|v| depth < v.0 - 1e-10 * v.0.max(1.)) {
            best = Some((depth, axis.map(|v| v * if d > 0. { 1. } else { -1. })));
        }
    }
    best
}

// Find the speed where net force equals mass * (speed - free) / dt.
// A capped velocity drive can supply any force within its limits exactly
// at its target. A spring instead has a continuous, decreasing force curve.
fn combined_speed(loads: &Loads, axis: usize, position: f64, free: f64, rate: f64) -> f64 {
    let drives = || loads.servo.iter().chain(&loads.extra_linear);
    // Equal, unbounded velocity caps dominate outside their median interval
    // and cancel inside it. Solve the remaining finite forces in that interval.
    let mut targets = Vec::new();
    let mut first_target = None;
    let mut reach = 0.;
    for s in drives() {
        let cap = s.max_force[axis];
        if cap.is_finite() {
            reach += cap;
        } else if let Some(d) = s.position_damping {
            // The spring is dissipative: its force at free speed bounds
            // how far it alone can pull the solution away from free.
            reach += (s.gain*(s.target[axis]-position)-(d+s.gain*s.mass/rate)*free).abs();
        } else {
            if let Some(first) = first_target {
                if targets.is_empty() { targets.push(first); }
                targets.push(s.target[axis]);
            } else {
                first_target = Some(s.target[axis]);
            }
        }
    }
    let mut lo = free - reach/rate;
    let mut hi = free + reach/rate;
    if let Some(first) = first_target {
        if targets.is_empty() { return first; }
        let mid = targets.len()/2;
        let odd = targets.len()%2 != 0;
        let (below,upper,_) = targets.select_nth_unstable_by(mid,f64::total_cmp);
        if odd { return *upper; }
        let lower = below.iter().copied().fold(f64::NEG_INFINITY,f64::max);
        lo = lo.clamp(lower,*upper);
        hi = hi.clamp(lower,*upper);
        if lo == hi { return lo; }
    }
    let mut speed = free.clamp(lo,hi);
    for pass in 0..128 {
        let mut residual = rate * (speed - free);
        let mut slope = rate;
        let mut available = 0.;
        let mut lower_target = f64::NEG_INFINITY;
        let mut upper_target = f64::INFINITY;
        for s in drives() {
            let cap = s.max_force[axis];
            if cap == 0. || (cap.is_infinite() && s.position_damping.is_none()) { continue; }
            let target = s.target[axis];
            if let Some(d) = s.position_damping {
                let damping = d + s.gain * (s.mass / rate);
                let request = s.gain * (target - position) - damping * speed;
                residual -= request.clamp(-cap, cap);
                if request.abs() < cap { slope += damping; }
            } else if speed < target {
                residual -= cap;
                upper_target = upper_target.min(target);
            } else if speed > target {
                residual += cap;
                lower_target = lower_target.max(target);
            } else {
                available += cap;
            }
        }
        if residual.abs() <= available { return speed; }
        // Stop at velocity discontinuities. If a saturated spring causes
        // the tangent to overshoot the bracket, bisect instead.
        let next = if residual > 0. {
            hi = speed;
            (speed - (residual - available) / slope).max(lower_target)
        } else {
            lo = speed;
            (speed - (residual + available) / slope).min(upper_target)
        };
        if next == speed { return speed; }
        // A large stack of distinct targets must not force one iteration
        // per motor. After the first few changes, halve the interval.
        speed = if next < lo || next > hi || pass >= 8 {
            let middle = (lo + hi) * 0.5;
            if middle == speed { return speed; }
            middle
        } else { next };
    }
    speed
}

fn acceleration(
    position: [f64; 3],
    v: [f64; 3],
    loads: &Loads,
    rotation: &[f64;9],
    scratch: &mut Vec<[f64;3]>,
    mut external: [f64; 3],
    dt: f64,
    elapsed: f64,
    gravity: f64,
    normals: &[[f64; 3]],
) -> [f64; 3] {
    external[1] -= gravity;
    let external = outward(external, normals);
    if !loads.velocity_drives.is_empty() {
        let free = std::array::from_fn(|i| v[i]+external[i]*dt);
        let scale = dt/loads.mass;
        let drives = &loads.velocity_drives;
        if drives.len()==1 && loads.servo.is_none() {
            let delta = drives[0].project_at(rotation,free,scale,[0.;3],1.,elapsed+dt);
            return outward(std::array::from_fn(|i| external[i]+delta[i]/dt),normals);
        }
        scratch.clear();
        scratch.resize(drives.len(),[0.;3]);
        let relax = 1./drives.len() as f64;
        let mut sum = [0.;3];
        let mut end = free;
        for _ in 0..96 {
            end = std::array::from_fn(|i| {
                let base = free[i]+sum[i];
                if loads.servo.is_some() { combined_speed(loads,i,position[i],base,1./scale) }
                else { base }
            });
            let mut largest = 0_f64;
            for (drive,old) in drives.iter().zip(scratch.iter_mut()) {
                let next = drive.project_at(rotation,end,scale,*old,relax,elapsed+dt);
                for i in 0..3 {
                    let change = next[i]-old[i];
                    largest = largest.max(change.abs());
                    sum[i] += change;
                }
                *old = next;
            }
            if largest < 1e-11 { break; }
        }
        return outward(std::array::from_fn(|i| (end[i]-v[i])/dt),normals);
    }
    let Some(s) = loads.servo else {
        return external;
    };
    if !loads.extra_linear.is_empty() {
        let a = std::array::from_fn(|i| {
            let free = v[i] + external[i] * dt;
            let end = combined_speed(loads, i, position[i], free, s.mass / dt);
            (end - v[i]) / dt
        });
        return outward(a, normals);
    }
    if let Some(d) = s.position_damping {
        // Single-body form of physics_position::Servo::project. The damper
        // sees the free velocity after gravity and other world-space forces.
        let damping = d + s.gain * dt;
        let factor = s.mass / (s.mass + damping * dt);
        let a = std::array::from_fn(|i| {
            let free = v[i] + external[i] * dt;
            let request = s.gain * (s.target[i] - position[i]) - damping * free;
            let force = (request * factor).clamp(-s.max_force[i], s.max_force[i]);
            external[i] + force / s.mass
        });
        return outward(a, normals);
    }
    // A BodyVelocity is a velocity constraint, not a spring: each step it
    // applies the force that brings the velocity (after gravity) exactly to
    // the target, capped per axis by MaxForce. A real client holds sUNC's
    // stage-2 Hand (a 6.72-mass part, BodyVelocity Velocity 0, MaxForce 4000,
    // P 1250) at exactly the same position with zero velocity between
    // CFrame writes (MacSploit capture, 6 Dec 2026: y -255.5215 for 935
    // frames). A P-gain servo sags at -mass*gravity/P (-1.05 stud/s there),
    // so P doesn't enter the solve.
    let a = std::array::from_fn(|i| {
        let free = v[i] + external[i] * dt;
        let required = s.mass * (s.target[i] - free) / dt;
        let end = free + dt / s.mass * required.clamp(-s.max_force[i], s.max_force[i]);
        (end - v[i]) / dt
    });
    outward(a, normals)
}

/// Envelope of the unimpeded center path, before the scene expands it
/// by the body's rotation radius and overlap correction allowance.
pub(crate) fn motion_bounds(
    mut p: [f64;3], mut v: [f64;3], mut dt: f64, gravity: f64, loads: &Loads,
) -> ([f64;3], [f64;3]) {
    let (mut low, mut high) = (p, p);
    let rotating: f64 = loads.world_moments.iter().filter_map(|m| match *m {
        WorldMoment::Rotating {vector,arm:Some(_),..} => Some(dot(vector,vector).sqrt()/loads.mass),
        _ => None,
    }).sum();
    if rotating>0. || loads.local_linear != [0.; 3] || !loads.velocity_drives.is_empty() || !loads.positions.is_empty() {
        let alignment: f64 = loads.positions.iter().map(|d| d.reach(p,dt)).sum();
        // Rotation can redirect the entire thrust along any world axis.
        let thrust = dot(loads.local_linear, loads.local_linear).sqrt()+rotating;
        let velocity_reach = if loads.velocity_drives.is_empty() { 0. } else {
            let targets: f64 = loads.velocity_drives.iter().map(|d| d.speed_bound()).sum();
            let force = dot(loads.acceleration,loads.acceleration).sqrt()+gravity;
            dt*(dot(v,v).sqrt()+targets+dt*force)
        };
        for i in 0..3 {
            let mut speed = v[i].abs();
            let mut drive = 0.;
            for s in loads.servo.iter().chain(&loads.extra_linear) {
                if s.max_force[i].is_finite() {
                    drive += s.max_force[i] / s.mass;
                } else if s.position_damping.is_some() {
                    // Convert the spring's initial potential energy to a speed
                    // bound instead of querying every collider in the world.
                    speed += (s.target[i]-p[i]).abs()*(s.gain/s.mass).sqrt();
                } else {
                    speed += s.target[i].abs();
                }
            }
            let external = loads.acceleration[i] - if i == 1 { gravity } else { 0. };
            let reach = alignment + velocity_reach + speed*dt + 0.5*(external.abs()+thrust+drive)*dt*dt;
            low[i] -= reach;
            high[i] += reach;
        }
        return (low, high);
    }
    // Constant acceleration gives one parabola. A servo can reach its target or
    // reverse on any substep; integrate exactly the same capped impulses.
    while dt > 1e-12 {
        let h = if loads.servo.is_some() { dt.min(1./240.) } else { dt };
        let a = acceleration(p, v, loads, &rove_client_core::physics::IDENTITY_ROTATION,
            &mut Vec::new(), loads.acceleration, h, 0., gravity, &[]);
        for i in 0..3 {
            let end = v[i] + a[i]*h;
            if (v[i] < 0. && end > 0.) || (v[i] > 0. && end < 0.) {
                let turn = p[i] - 0.5*v[i]*v[i]/a[i];
                low[i] = low[i].min(turn);
                high[i] = high[i].max(turn);
            }
            p[i] += 0.5*(v[i]+end)*h;
            v[i] = end;
            low[i] = low[i].min(p[i]);
            high[i] = high[i].max(p[i]);
        }
        dt -= h;
    }
    (low, high)
}

/// How deep a Roblox client's solver lets a body sit in an anchored part
/// without pushing it out, and the share of any deeper overlap one step of
/// 1/60 s leaves (see `step`).
const ALLOWED_PENETRATION: f64 = 0.05;
/// What one 1/60 s step leaves of an overlap deeper than ALLOWED_PENETRATION:
/// EXCESS_LEFT_SCALE * excess^EXCESS_LEFT_POWER, a fit to Sober's 0.0001,
/// 0.0005 and 0.0054 left of 0.05, 0.25 and 0.5735 (see `step`).
const EXCESS_LEFT_SCALE: f64 = 0.0264;
const EXCESS_LEFT_POWER: f64 = 2.86;

pub(crate) fn overlap_push(depth:f64, dt:f64) -> f64 {
    let excess = depth-ALLOWED_PENETRATION;
    if excess<=1e-9 { return 0.; }
    let keep = (EXCESS_LEFT_SCALE * excess.powf(EXCESS_LEFT_POWER - 1.)).min(1.).powf(dt*60.);
    excess*(1.-keep)
}

#[cfg(test)]
fn step(
    frame: &PartFrame, size: [f64; 3], dt: f64, gravity: f64,
    servo: Option<Servo>, surfaces: &[OrientedSurface],
) -> Result<PartFrame, &'static str> {
    step_traced(frame, size, dt, gravity, &Loads { servo, ..Default::default() }, surfaces, &mut |_, _, _| {})
}

#[allow(dead_code)]
pub(crate) fn step_traced(
    frame: &PartFrame,
    size: [f64; 3],
    dt: f64,
    gravity: f64,
    loads: &Loads,
    surfaces: &[OrientedSurface],
    trace: &mut impl FnMut(&PartFrame, [f64;3], f64),
) -> Result<PartFrame, &'static str> {
    step_interval(frame,size,dt,gravity,loads,surfaces,trace,0.)
}

pub(crate) fn step_interval(frame:&PartFrame, size:[f64;3], dt:f64, gravity:f64, loads:&Loads,
    surfaces:&[OrientedSurface], trace:&mut impl FnMut(&PartFrame,[f64;3],f64), start_time:f64,
) -> Result<PartFrame, &'static str> {
    if !dt.is_finite() || dt <= 0. || dt > 0.25 || !gravity.is_finite() || gravity < 0. {
        return Err("invalid_simulation_interval");
    }
    if frame.angular.iter().any(|v| !v.is_finite() || v.abs() >= 1e9) {
        return Err("invalid_angular_velocity");
    }
    if let Some(s) = loads.servo {
        s.validated()?;
    }
    let (half, basis) = box_basis(size, frame.rotation)?;
    let mut linear_scratch = Vec::new();
    let split = surfaces.len()>1 && (!loads.belts.is_empty()
        || loads.contacts.windows(2).any(|pair| pair[0]!=pair[1])
        || surfaces.iter().filter(|s| {
            // A pair of partial supports can span the center even when
            // neither tile covers it. Cull distant tiles before casting.
            let radius = 0.5*dot(size,size).sqrt() + dt*dot(frame.linear,frame.linear).sqrt()
                + 0.5*dt*dt*(gravity+dot(loads.acceleration,loads.acceleration).sqrt());
            let b = s.bounds;
            let relative: [f64;3] = std::array::from_fn(|i| frame.position[i]-b.center[i]);
            let mut outside = 0;
            for j in 0..3 {
                let distance = (0..3).map(|i| relative[i]*b.rotation[3*i+j]).sum::<f64>().abs()-b.half_size[j];
                if distance > radius { return false; }
                if distance > 1e-6 { outside += 1; }
            }
            outside >= 2
        }).nth(1).is_some());
    // Without net downward acceleration a flush floor produces no sweep hit. Resolve the
    // existing face explicitly when another box supplies its normal load.
    if (loads.stack_pressure>0. && loads.acceleration[1] +
        (0..3).map(|j| frame.rotation[3+j]*loads.local_linear[j]).sum::<f64>() >= gravity-1e-9)
        || loads.water.is_some() || loads.air.is_some() || loads.primitive.is_some() || split || !loads.shapes.is_empty() || !loads.hulls.is_empty() || loads.belts.iter().any(|b| b.angular != [0.;3])
        || loads.moving_mesh.is_some() || loads.wedge.is_some() || frame.angular != [0.; 3] || loads.local_angular != [0.; 3] || loads.angular.is_some()
        || !loads.world_moments.is_empty() || !loads.orientations.is_empty() || !loads.positions.is_empty() {
        let mut result = frame.clone();
        let mut remaining = dt;
        let mut stalled = 0;
        let mut motor_scratch = Vec::new();
        let rotate_extra = loads.extra_angular.iter().any(AngularDrive::rotating_reference);
        let mut rotated = Vec::new();
        let mut impulses = Vec::new();
        let mut corrections = Vec::new();
        let mut pushes = vec![[0.;3];loads.positions.len()];
        let shared_stops = loads.positions.iter().filter(|d|d.chain_stop()).nth(1).is_some();
        let mut impulse_window = 0_f64;
        let mut steps = 0;
        let mut buoyancy = 0.;
        while remaining > 1e-12 {
            let retry = impulse_window>1e-12;
            let h = if retry {remaining.min(impulse_window)} else {remaining.min(1. / 240.)};
            let end = start_time+dt-remaining+h;
            if !retry {
                buoyancy = 0.;
                if let Some(grid)=&loads.water {
                    let vertical=result.linear[1];
                    if loads.water_step(grid,&mut result,size,gravity,h,false) {
                        // Apply lift over the same interval as gravity. Equal
                        // forces must cancel in position as well as velocity.
                        buoyancy=(result.linear[1]-vertical)/h;
                        result.linear[1]=vertical;
                        impulse_window=h;
                    }
                }
                if let Some((air,epoch)) = loads.air {
                    air.apply_owned(&mut result,size,loads.primitive.unwrap_or(1) as u8,
                        loads.mass,loads.joint_inertia(loads.inverse_moments),h,epoch+start_time+(dt-remaining));
                    impulse_window = h;
                }
            }
            let primary = loads.angular.map(|d| d.at_time(end));
            let extra = if rotate_extra {
                rotated.clear();
                rotated.extend(loads.extra_angular.iter().map(|d| d.at_time(end)));
                &rotated
            } else { &loads.extra_angular };
            let mut external = loads.acceleration;
            external[1]+=buoyancy;
            let torque_accel = loads.moments_at(&result.rotation,start_time+dt-remaining,h,&mut external);
            corrections.clear();
            for drive in loads.orientations.iter().filter(|_| !retry) {
                if let Some(c) = drive.prepare(result.position,&result.rotation,h,start_time+dt-remaining,
                    (loads.inverse_moments,loads.inverse_tensor())) {
                    corrections.push(c);
                }
            }
            let angular = if retry {
                [0.;3]
            } else if !loads.positions.is_empty() {
                torque_accel
            } else if !corrections.is_empty() {
                // Orientation drives impose a velocity before the sweep;
                // a rigid target must complete its entire turn in this step.
                let free = std::array::from_fn(|i| result.angular[i] + h *
                    (0..3).map(|j| result.rotation[3*i+j]*torque_accel[j]).sum::<f64>());
                result.angular = crate::rust_host::frame_phases::local_physics::aligned_spin(
                    &result.rotation,free,loads.inverse_moments,loads.inverse_tensor(),h,&corrections,
                    primary.as_ref(),extra,&mut impulses)?;
                [0.;3]
            } else if let Some(drive) = primary {
                drive.local_acceleration(
                    &result.rotation, result.angular, torque_accel, h,
                    extra, &mut motor_scratch, &mut impulses,loads.inverse_tensor())?
            } else { torque_accel };
            if angular.iter().any(|v| !v.is_finite() || v.abs() > 1e20) {
                return Err("invalid_body_torque");
            }
            for i in 0..3 {
                let axis = &result.rotation[3*i..3*i+3];
                for j in 0..3 {
                    external[i] += axis[j] * loads.local_linear[j];
                }
            }
            let (accel,angular) = if retry && !loads.positions.is_empty() {
                // The point solve below already folded external loads and
                // gravity into the velocity for the entire substep.
                ([0.;3],[0.;3])
            } else if loads.positions.is_empty() {
                (acceleration(result.position, result.linear, loads, &result.rotation,
                    &mut linear_scratch, external, h, start_time+dt-remaining, gravity, &[]),angular)
            } else {
                // Project every attachment against the same velocity snapshot.
                // Re-solve velocity constraints with accumulated point impulses,
                // so a brake can hold the center while the arm still turns.
                pushes.fill([0.;3]);
                let mut dv = [0.;3];
                let mut dw = [0.;3];
                let mut pose = result.clone();
                let relax = 1./loads.positions.len() as f64;
                for pass in 0..=96 {
                    let linear = std::array::from_fn(|i| result.linear[i]+dv[i]);
                    let a = acceleration(result.position,linear,loads,&result.rotation,
                        &mut linear_scratch,external,h,start_time+dt-remaining,gravity,&[]);
                    pose.linear = std::array::from_fn(|i| linear[i]+a[i]*h);
                    pose.angular = std::array::from_fn(|i| result.angular[i]+dw[i]+h*
                        (0..3).map(|j| result.rotation[3*i+j]*angular[j]).sum::<f64>());
                    if !corrections.is_empty() || loads.angular.is_some() {
                        pose.angular = crate::rust_host::frame_phases::local_physics::aligned_spin(
                            &result.rotation,pose.angular,loads.inverse_moments,loads.inverse_tensor(),h,&corrections,
                            primary.as_ref(),extra,&mut impulses)?;
                    }
                    if pass == 96 { break; }
                    let mut largest = 0_f64;
                    for (drive,old) in loads.positions.iter().zip(&mut pushes) {
                        let (next,change,spin) = drive.project(&pose,loads.mass,
                            (loads.inverse_moments,loads.inverse_tensor()),loads.center_offset(),
                            h,start_time+dt-remaining,*old,relax)?;
                        *old = next;
                        largest = largest.max(dot(change,change)).max(dot(spin,spin));
                        for i in 0..3 { dv[i] += change[i]; dw[i] += spin[i]; }
                    }
                    if largest < 1e-22 { break; }
                }
                result.linear = pose.linear;
                result.angular = pose.angular;
                ([0.;3],[0.;3])
            };
            // An impact can split a motor step into several flights. The
            // actuator already spent its impulse for this interval; applying
            // it again at a wall would recreate the same zero-time impact.
            if !retry {
                for drive in &loads.positions {
                    drive.drive_joint(&mut result,loads.mass,loads.joint_inertia(loads.inverse_moments),None,start_time+dt-remaining,h);
                }
                if !loads.positions.is_empty() || !corrections.is_empty() {
                    impulse_window = h;
                }
            }
            let mut start = result.clone();
            for i in 0..3 {
                for j in 0..3 {
                    start.angular[i] += 0.5*h*result.rotation[3*i+j]*angular[j];
                }
            }
            let moment_time = (!loads.world_moments.is_empty() && loads.positions.is_empty()
                && !retry && corrections.is_empty() && loads.angular.is_none()).then_some(start_time+dt-remaining);
            let elapsed = crate::rust_host::frame_phases::local_physics::owned_box_flight(
                &mut result, size, accel, angular, moment_time, h, surfaces, loads)?;
            let sample = start_time+dt-remaining+elapsed;
            for drive in &loads.positions {
                drive.project_stops(&mut result,loads.mass,loads.joint_inertia(loads.inverse_moments),None,sample,elapsed);
            }
            // Multiple fixed references share this one body even when there
            // is no moving pair to trigger the group solver.
            if shared_stops {
                for _ in 0..32 {
                    let mut changed = false;
                    for drive in loads.positions.iter().filter(|d|d.chain_stop()) {
                        let previous = result.clone();
                        drive.settle_link(&mut result,loads.mass,loads.joint_inertia(loads.inverse_moments),None,sample);
                        changed |= previous.changed_by_joint(&result);
                    }
                    if !changed { break; }
                }
            }
            if elapsed > 0. { trace(&start, result.position, elapsed); }
            impulse_window -= elapsed;
            // Sustained edge contact can advance in short, positive
            // intervals. Bound total work separately from zero-time hits.
            steps += 1;
            stalled = if elapsed <= 1e-12 { stalled + 1 } else { 0 };
            if stalled > 8 || steps > 1024 { return Err("contact_progress_unresolved"); }
            if result.position.iter().chain(&result.linear).chain(&result.angular)
                .any(|v| !v.is_finite() || v.abs() >= 1e9)
                || !super::physics_sender::validate_rotation(result.rotation)
            { return Err("invalid_spinning_body"); }
            remaining -= elapsed;
        }
        return Ok(result);
    }
    // A fixed orientation makes the ordinary AABB/OBB sweep exact in
    // body space. Rotate only the geometry, keeping gravity, servo limits
    // and the contact response in world coordinates.
    let tilted = basis != rove_client_core::physics::IDENTITY_ROTATION;
    let local = |v: [f64; 3]| if tilted {
        std::array::from_fn(|i| (0..3).map(|j| basis[3*j+i] * v[j]).sum())
    } else { v };
    let world = |v: [f64; 3]| if tilted {
        std::array::from_fn(|i| (0..3).map(|j| basis[3*i+j] * v[j]).sum())
    } else { v };
    let originals = surfaces;
    let mut external = loads.acceleration;
    if loads.local_linear != [0.; 3] {
        // box_basis folds quarter turns into extents; forces still use
        // the original orientation, not the optimized collision basis.
        for i in 0..3 {
            for j in 0..3 {
                external[i] += frame.rotation[3*i+j] * loads.local_linear[j];
            }
        }
    }
    let transformed;
    let surfaces = if tilted {
        let inverse = crate::character_contacts::inverse(&([0.;3], basis));
        transformed = surfaces.iter().map(|s| {
            let (center, rotation) = crate::character_contacts::mul(&inverse, &(s.bounds.center, s.bounds.rotation));
            OrientedSurface {
                node_id: s.node_id.clone(),
                bounds: OrientedBox { center, rotation, half_size: s.bounds.half_size },
            }
        }).collect::<Vec<_>>();
        transformed.as_slice()
    } else { surfaces };
    let mut result = frame.clone();
    let correction_limit = size.into_iter().fold(f64::INFINITY, f64::min).max(1.);
    let mut total_correction = 0.;
    let mut corrected = false;
    // A Roblox client's solver leaves a body ALLOWED_PENETRATION inside an
    // anchored part it overlaps and pushes out only what is deeper, most of
    // it in one frame (Sober, observer place, 9 Dec 2026: a 4x1.2x2 box with a
    // zero BodyVelocity placed 0.1, 0.3 and 0.6235 stud into a 4x1x2 anchored
    // box was 0.0501, 0.0505 and 0.0554 inside it after one 60 Hz frame and
    // 0.05 from the next frame on, so the share left grows with the depth; one placed 0.05 deep, exactly face to face
    // or 0.01 away stayed where it was). A part only face to face with
    // another stays outside it, which Roblox does not count as touching
    // (GetTouchingParts on a server: overlap under 0.0001 stud is not
    // touching, 0.001 is).
    let mut resting: Vec<usize> = Vec::new();
    let mut resting_normals: Vec<[f64; 3]> = Vec::new();
    let mut supports = Vec::new();
    for _ in 0..4 {
        let next = surfaces
            .iter()
            .enumerate()
            .filter(|(index, _)| !resting.contains(index))
            .filter_map(|(index, s)| correction(local(result.position), half, s.bounds).map(|c| (index, c)))
            .min_by(|a, b| a.1 .0.total_cmp(&b.1 .0));
        let Some((index, (depth, normal))) = next else {
            corrected = true;
            break;
        };
        let normal = world(normal);
        let excess = depth - ALLOWED_PENETRATION;
        if excess > 1e-9 {
            total_correction += excess;
            if total_correction > correction_limit + 1e-9 {
                return Err("overlap_correction_limit");
            }
            let push = overlap_push(depth,dt);
            for i in 0..3 {
                result.position[i] += push * normal[i];
            }
        }
        result.linear = outward(result.linear, &[normal]);
        if correction(local(result.position), half, surfaces[index].bounds).is_some() {
            resting.push(index);
            resting_normals.push(normal);
            supports.push((index,loads.contacts.get(index).map_or(0.,|p| p.0)));
        }
    }
    if !corrected
        && surfaces
            .iter()
            .enumerate()
            .any(|(index, s)| !resting.contains(&index) && correction(local(result.position), half, s.bounds).is_some())
    {
        return Err("overlap_correction_limit");
    }
    // Surfaces the body is still inside push it out (above) and stop motion into
    // them; they are not swept against, since a sweep starts outside.
    let mut swept = Vec::new();
    let mut total = dt;
    while total > 1e-12 {
        let mut left = total.min(1. / 240.);
        total -= left;
        // The initial overlap list is excluded from the sweep. Stop
        // applying its support once the body slides beyond the patch.
        if !resting.is_empty() && total + left < dt && result.position != frame.position {
            for i in (0..resting.len()).rev() {
                if correction(local(result.position),half,surfaces[resting[i]].bounds).is_none() {
                    resting_normals.remove(i);
                    supports.remove(i);
                    resting.remove(i);
                }
            }
        }
        // A released surface becomes eligible for another hit immediately.
        let surfaces = if resting.is_empty() {
            surfaces
        } else {
            if swept.len() != surfaces.len()-resting.len() {
                swept.clear();
                swept.extend(surfaces.iter().enumerate()
                    .filter(|(i,_)| !resting.contains(i)).map(|(_,s)| s.clone()));
            }
            swept.as_slice()
        };
        let mut normals = resting_normals.clone();
        supports.truncate(normals.len());
        for index in 0..=4 {
            let elapsed_before = start_time+dt-total-left;
            let mut supported = |dt| {
                let mut a = acceleration(result.position,result.linear,loads,&result.rotation,
                    &mut linear_scratch,external,dt,elapsed_before,gravity,&normals);
                if supports.iter().any(|&(_,mu)| mu > 0.) {
                    let mut free = if loads.servo.is_none() && loads.velocity_drives.is_empty() {
                        [external[0],external[1]-gravity,external[2]]
                    } else {
                        acceleration(result.position,result.linear,loads,&result.rotation,
                            &mut linear_scratch,external,dt,elapsed_before,gravity,&[])
                    };
                    for (&n,&(surface,mu)) in normals.iter().zip(&supports) {
                        let load = (-dot(n,free)).max(0.);
                        for i in 0..3 { free[i] += n[i]*load; }
                        let belt = loads.support_velocity(surface,result.position,n,originals[surface].bounds);
                        let relative = std::array::from_fn(|i| result.linear[i]-belt[i]);
                        let pressure = if n[1]>1.-1e-9 { loads.stack_pressure } else { 0. };
                        support_drag(&mut a,relative,dt,n,mu*(load+pressure));
                    }
                    a = outward(a,&normals);
                }
                a
            };
            let accel = supported(left);
            let end = std::array::from_fn(|i| result.linear[i] + accel[i] * left);
            let delta = std::array::from_fn(|i| (result.linear[i] + end[i]) * 0.5 * left);
            if dot(delta, delta) <= 1e-28 {
                // A stationary box still occupies its interval in the
                // synchronized path swept by another moving body.
                if !loads.peers.is_empty() {
                    trace(&result, std::array::from_fn(|i| result.position[i]+delta[i]), left);
                }
                for i in 0..3 {
                    result.position[i] += delta[i];
                }
                result.linear = end;
                break;
            }
            let delta = outward(delta, &resting_normals);
            let hit = sweep_aabb_oriented_records(local(result.position), half, local(delta), surfaces, "")
                .map_err(|_| "invalid_collision_geometry")?;
            let Some(hit) = hit else {
                trace(&result, std::array::from_fn(|i| result.position[i] + delta[i]), left);
                for i in 0..3 {
                    result.position[i] += delta[i];
                }
                result.linear = end;
                break;
            };
            let n = world(hit.hit.normal);
            if dot(n, n) < 1e-20 {
                return Err("initial_interpenetration");
            }
            let elapsed = left * hit.hit.fraction.clamp(0., 1.);
            let plane = dot(
                std::array::from_fn(|i| result.position[i] + delta[i] * hit.hit.fraction),
                n,
            );
            let a = if elapsed > 0. {
                supported(elapsed)
            } else {
                accel
            };
            let velocity = std::array::from_fn(|i| result.linear[i] + a[i] * elapsed);
            let start = result.clone();
            for i in 0..3 {
                result.position[i] += (result.linear[i] + velocity[i]) * 0.5 * elapsed;
            }
            let error = plane - dot(result.position, n);
            for i in 0..3 {
                result.position[i] += n[i] * error;
            }
            if elapsed > 0. { trace(&start, result.position, elapsed); }
            result.linear = velocity;
            let original_index = if resting.is_empty() {
                hit.surface_index
            } else {
                (0..originals.len()).filter(|i| !resting.contains(i)).nth(hit.surface_index)
                    .ok_or("invalid_collision_geometry")?
            };
            let (mu,elasticity) = loads.contacts.get(original_index).copied().unwrap_or_default();
            let speed = (-dot(velocity,n)).max(0.);
            let bounce = crate::rust_host::frame_phases::local_physics::contact_restitution(speed,elasticity);
            if crate::rust_host::frame_phases::local_physics::owned_box_impact(
                &mut result, size, originals[original_index].bounds, n, bounce, mu, loads, original_index,
            ) {
                let remaining = total + (left - elapsed);
                if remaining <= 1e-12 { break; }
                return step_interval(&result, size, remaining, gravity, loads, originals, trace,
                    start_time+dt-remaining);
            }
            result.linear = outward(velocity, &[n]);
            let belt = loads.support_velocity(original_index,result.position,n,originals[original_index].bounds);
            let slip = std::array::from_fn(|i| result.linear[i]-belt[i]);
            let tangent = dot(slip,slip).sqrt();
            let drag = if tangent > 0. { (mu*speed*(1.+bounce)/tangent).min(1.) } else { 0. };
            for k in 0..3 {
                result.linear[k] += n[k]*speed*bounce - slip[k]*drag;
            }
            let fresh = !normals.iter().any(|old| dot(*old, n) > 1. - 1e-8);
            if fresh && bounce == 0. {
                normals.push(n);
                supports.push((original_index,mu));
            }
            left -= elapsed;
            if left <= 1e-12 {
                break;
            }
            if index == 4 || (elapsed <= 1e-12 && !fresh) {
                return Err("contact_progress_unresolved");
            }
        }
    }
    if result
        .position
        .iter()
        .chain(result.linear.iter())
        .any(|v| !v.is_finite() || v.abs() >= 1e9)
    {
        return Err("simulated_state_unbounded");
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;
    #[test]
    fn spinning_box_shares_spring_load_and_matches_predicted_path() {
        let spring = Servo { position_damping: Some(479.), target: [1.,0.,0.],
            max_force: [500.;3], gain: 240., mass: 2. };
        let loads = Loads {
            servo: Some(spring),
            extra_linear: vec![Servo { target: [10.,0.,0.], max_force: [96.;3], ..spring }],
            ..Default::default()
        };
        let frame = PartFrame { id:1, position:[0.;3], rotation:rove_client_core::physics::IDENTITY_ROTATION,
            linear:[0.;3], angular:[0.,0.,5.] };
        let h = 1./240.;
        let out = step_traced(&frame,[2.;3],h,0.,&loads,&[],&mut |_,_,_| {}).unwrap();
        // 480*v = 240 - 480*v + 96. The second spring stays saturated.
        assert!((out.linear[0]-0.35).abs()<1e-10, "{out:?}");
        let (_,high) = motion_bounds(frame.position,frame.linear,h,0.,&loads);
        assert!((high[0]-out.position[0]).abs()<1e-10);
    }

    #[test]
    fn motion_bounds_for_unlimited_motors_with_rotating_thrust_stay_local() {
        let motor = Servo { position_damping: None, target:[4.,0.,0.],
            max_force:[f64::INFINITY,0.,0.], mass:2., gain:1250. };
        let loads = Loads { servo:Some(motor), local_linear:[0.,0.,2.],
            extra_linear:vec![Servo { position_damping:Some(20.),target:[0.,1.,0.],
                max_force:[0.,f64::INFINITY,0.],gain:200.,..motor }], ..Default::default() };
        let (lo,hi) = motion_bounds([0.;3],[0.;3],0.25,0.,&loads);
        assert!(hi[0]>=1. && hi[1]>=1.);
        assert!(lo.iter().chain(&hi).all(|v|v.abs()<3.));
    }

    #[test]
    fn motion_bounds_include_force_limited_turns_not_unreachable_targets() {
        let servo = Servo { position_damping: None,
            target: [-10000., 0., 10000.], max_force: [1600., 400., 0.],
            mass: 2., gain: 1250.,
        };
        let loads = Loads { servo: Some(servo), ..Default::default() };
        let (low, high) = motion_bounds([0.;3], [100.,0.,-4.], 0.25, 196.2, &loads);
        // The x-axis reverses at 0.125s; the y-axis holds against gravity
        // and the z-axis is unpowered, regardless of the requested speed.
        assert!((high[0]-6.25).abs()<1e-9 && low[0].abs()<1e-9);
        assert!(low[1].abs()<1e-9 && high[1].abs()<1e-9);
        assert!((low[2]+1.).abs()<1e-9 && high[2]==0.);
    }

    #[test]
    fn owned_dynamics_matches_independent_python_steps() {
        let cases: Value =
            serde_json::from_str(include_str!("../tests/fixtures/owned-part-dynamics.json"))
                .unwrap();
        let vec = |v: &Value| std::array::from_fn(|i| v[i].as_f64().unwrap());
        for case in cases["cases"].as_array().unwrap() {
            let frame = PartFrame {
                id: 1,
                position: vec(&case["position"]),
                rotation: rove_client_core::physics::IDENTITY_ROTATION,
                linear: vec(&case["velocity"]),
                angular: [0.; 3],
            };
            let surfaces = case["boxes"]
                .as_array()
                .unwrap()
                .iter()
                .enumerate()
                .map(|(i, b)| OrientedSurface {
                    node_id: format!("1:{i}"),
                    bounds: OrientedBox::new(vec(&b[0]), vec(&b[1]), frame.rotation).unwrap(),
                })
                .collect::<Vec<_>>();
            let s = &case["servo"];
            let servo = (!s.is_null()).then(|| Servo { position_damping: None,
                target: vec(&s["target_velocity"]),
                max_force: vec(&s["max_force"]),
                gain: s["gain"].as_f64().unwrap(),
                mass: case["mass"].as_f64().unwrap(),
            });
            let out = step(
                &frame,
                vec(&case["size"]),
                case["dt"].as_f64().unwrap(),
                case["gravity"].as_f64().unwrap(),
                servo,
                &surfaces,
            )
            .unwrap();
            for (key, got) in [
                ("expected_position", out.position),
                ("expected_velocity", out.linear),
            ] {
                for i in 0..3 {
                    assert!(
                        (got[i] - case[key][i].as_f64().unwrap()).abs() < 1e-7,
                        "{} {key}: {got:?}",
                        case["name"]
                    );
                }
            }
        }
    }
    /// Sober in the observer place (9 Dec 2026): a 4x1.2x2 box with a zero
    /// BodyVelocity placed into a 4x1x2 anchored box, read after each 60 Hz frame.
    #[test]
    fn an_overlap_is_pushed_out_to_a_real_clients_allowed_penetration() {
        let fff = OrientedSurface {
            node_id: "1:2".into(),
            bounds: OrientedBox::new([0., 0., 0.], [2., 0.5, 1.], rove_client_core::physics::IDENTITY_ROTATION).unwrap(),
        };
        let servo = Some(Servo { position_damping: None, target: [0.; 3], max_force: [4000.; 3], gain: 1250., mass: 6.72 });
        let placed = |depth: f64| PartFrame {
            id: 1,
            position: [0., 1.1 - depth, 0.],
            rotation: rove_client_core::physics::IDENTITY_ROTATION,
            linear: [0.; 3],
            angular: [0.; 3],
        };
        let surfaces = [fff];
        // (depth placed, inside after one frame, inside after the second)
        for (depth, first, second) in [(0.1, 0.0501, 0.05), (0.3, 0.0505, 0.05), (0.6235, 0.0554, 0.05)] {
            let one = step(&placed(depth), [4., 1.2, 2.], 1. / 60., 196.2, servo, &surfaces).unwrap();
            let inside = 1.1 - one.position[1];
            assert!((inside - first).abs() < 0.0006, "{depth}: {inside}");
            let two = step(&one, [4., 1.2, 2.], 1. / 60., 196.2, servo, &surfaces).unwrap();
            let inside = 1.1 - two.position[1];
            assert!((inside - second).abs() < 0.0006, "{depth}: {inside}");
        }
        // Shallower than the allowed penetration, face to face or apart: left alone.
        for depth in [0.05, 0.02, 0., -0.01] {
            let out = step(&placed(depth), [4., 1.2, 2.], 1. / 60., 196.2, servo, &surfaces).unwrap();
            assert!((out.position[1] - (1.1 - depth)).abs() < 1e-6, "{depth}: {:?}", out.position);
        }
    }

    #[test]
    fn body_velocity_holds_its_target_exactly_within_max_force() {
        // sUNC's stage-2 Hand: mass 6.72, Velocity 0, MaxForce 4000, P 1250.
        let hand = |gain: f64, max_y: f64| Servo { position_damping: None,
            target: [0.; 3],
            max_force: [4000., max_y, 4000.],
            gain,
            mass: 6.72,
        };
        let start = PartFrame {
            id: 1,
            position: [0., -255.5215, 450.],
            rotation: rove_client_core::physics::IDENTITY_ROTATION,
            linear: [0.; 3],
            angular: [0.; 3],
        };
        for gain in [1250., 10., 1e6] {
            let mut frame = start.clone();
            for _ in 0..600 {
                frame = step(&frame, [2.; 3], 1. / 60., 196.2, Some(hand(gain, 4000.)), &[]).unwrap();
            }
            assert!((frame.position[1] + 255.5215).abs() < 1e-9, "P {gain}: {:?}", frame.position);
            assert!(frame.linear.iter().all(|v| v.abs() < 1e-9), "P {gain}: {:?}", frame.linear);
        }
        // A slow part is brought to the target within one 1/240 s step when
        // the force allows it (6.72 * (1 * 240 + 196.2) < 4000).
        let mut moving = start.clone();
        moving.linear = [0.3, -1., 0.];
        let held = step(&moving, [2.; 3], 1. / 60., 196.2, Some(hand(1250., 4000.)), &[]).unwrap();
        assert!(held.linear.iter().all(|v| v.abs() < 1e-9), "{:?}", held.linear);
        // Too little force for the weight (6.72 * 196.2 = 1318.464): it sinks
        // at gravity less MaxForce / mass.
        let weak = step(&start, [2.; 3], 0.1, 196.2, Some(hand(1250., 1000.)), &[]).unwrap();
        let expected = -(196.2 - 1000. / 6.72) * 0.1;
        assert!((weak.linear[1] - expected).abs() < 1e-9, "{:?}", weak.linear);
    }
    #[test]
    fn tilted_box_lands_on_its_corner_without_hitting_empty_envelope_space() {
        let c = std::f64::consts::FRAC_1_SQRT_2;
        let frame = PartFrame {
            id: 1, position: [0., 5., 0.], linear: [0., -30., 0.], angular: [0.; 3],
            rotation: [c,-c,0., c,c,0., 0.,0.,1.],
        };
        let wall = |center, half_size| OrientedSurface {
            node_id: "1:2".into(),
            bounds: OrientedBox::new(center, half_size, rove_client_core::physics::IDENTITY_ROTATION).unwrap(),
        };
        let size = [4.,1.,1.];
        let floor = wall([0.,-1.,0.],[10.,1.,10.]);
        let hit_time = (5. - 2.5*c) / 30.;
        let landed = step(&frame, size, hit_time + 1e-9, 0., None, std::slice::from_ref(&floor)).unwrap();
        assert!((landed.position[1] - 2.5*c).abs() < 1e-7, "{landed:?}");
        assert!(landed.angular[2] < -1., "{landed:?}");
        assert!((landed.linear[1] - landed.angular[2]*1.5*c).abs() < 1e-5, "{landed:?}");
        let tipped = step(&frame, size, 0.2, 10., None, &[floor]).unwrap();
        let extent = 2.*tipped.rotation[3].abs() + 0.5*(tipped.rotation[4].abs()+tipped.rotation[5].abs());
        assert!(tipped.position[1] >= extent - 0.05, "{tipped:?}");
        assert!(tipped.rotation[3].abs() < c, "{tipped:?}");
        let post = wall([1.4,3.6,0.],[0.1,0.1,0.1]);
        let clear = step(&frame, size, 0.01, 0., None, &[post]).unwrap();
        assert!((clear.position[1]-4.7).abs() < 1e-7);
        assert_eq!(clear.linear, frame.linear);
    }

    #[test]
    fn stationary_spin_is_broken_only_by_an_offset_impact() {
        let frame = PartFrame {
            id: 1, position: [0.;3], linear: [20.,0.,0.], angular: [0.;3],
            rotation: rove_client_core::physics::IDENTITY_ROTATION,
        };
        let hit = |y, dt| {
            let post = OrientedSurface {
                node_id: "post".into(),
                bounds: OrientedBox::new([2.,y,0.], [0.5,0.5,1.], frame.rotation).unwrap(),
            };
            step(&frame, [2.,4.,2.], dt, 0., None, &[post]).unwrap()
        };
        let centered = hit(0.25, 0.05);
        assert_eq!(centered.angular, [0.;3]);
        assert_eq!(centered.linear, [0.;3]);
        for sign in [-1.,1.] {
            let result = hit(sign*1.5, 0.025 + 1e-9);
            // Nearest edge is one stud from center. Izz/m = 5/3;
            // normal impulse/m = 20/(1+3/5) = 12.5.
            assert!((result.angular[2] - sign*7.5).abs() < 1e-6, "{result:?}");
            assert!((result.linear[0] - 7.5).abs() < 1e-6, "{result:?}");
            let later = hit(sign*1.5, 0.05);
            assert!(later.rotation[3]*sign > 0.18, "{later:?}");
            let post = OrientedSurface {
                node_id: "post".into(),
                bounds: OrientedBox::new([2.,sign*1.5,0.], [0.5,0.5,1.], frame.rotation).unwrap(),
            };
            let loads = Loads { contacts:vec![(0.5,0.4)], ..Default::default() };
            let out = step_traced(&frame,[2.,4.,2.],0.025+1e-9,0.,&loads,&[post],&mut |_,_,_| {}).unwrap();
            // At the pressure point r=(1, +/-1, 0), restitution fixes
            // normal speed while friction suppresses tangential slip.
            assert!((out.linear[0]-sign*out.angular[2]+8.).abs()<1e-6,"{out:?}");
            assert!((out.linear[1]+out.angular[2]).abs()<1e-6,"{out:?}");
        }
    }

    #[test]
    fn split_round_impacts_share_bounce_and_traction() {
        let identity = rove_client_core::physics::IDENTITY_ROTATION;
        for order in [-1.,1.] {
            for (shape,cap,gap) in [(0,false,0.),(2,false,0.),(2,false,0.5),(2,true,0.)] {
                let sides = [order,-order];
                let floors = sides.map(|s| OrientedSurface {node_id:format!("belt{s}"),
                    bounds:OrientedBox::new([(10.+gap)*s,-1.,0.],[10.,1.,10.],identity).unwrap()});
                let mut loads = Loads {primitive:Some(shape),..Default::default()};
                for (index,s) in sides.into_iter().enumerate() {
                    loads.belts.push(Belt {index,center:floors[index].bounds.center,
                        linear:[0.,0.,s*100.],angular:[0.;3]});
                }
                let rotation = if cap { [0.,-1.,0.,1.,0.,0.,0.,0.,1.] } else { identity };
                let height = if cap {2.} else {1.};
                let frame = PartFrame {id:1,position:[0.,height+0.05,0.],rotation,
                    linear:[0.,-24.,0.],angular:[0.;3]};
                for mixed in [false,true] {
                    loads.contacts = sides.map(|s| (0.1,if mixed && s>0. {1.} else {0.})).to_vec();
                    let out = step_traced(&frame,[4.,2.,2.],1./240.,0.,&loads,&floors,&mut |_,_,_| {}).unwrap();
                    let rebound = if mixed {12.} else {0.};
                    assert!((out.linear[1]-rebound).abs()<1e-5,"{shape} {cap} {gap} {out:?}");
                    assert!((out.linear[2]-rebound*0.1).abs()<1e-5,"{shape} {cap} {gap} {out:?}");
                    if shape==2 { assert!(out.angular[1]<0.,"{out:?}"); }
                    else if !mixed { assert_eq!(out.angular,[0.;3]); }
                }
            }
        }
    }

    #[test]
    fn rolling_bodies_share_coplanar_conveyor_contacts_in_both_orders() {
        let rotation = rove_client_core::physics::IDENTITY_ROTATION;
        for order in [-1.,1.] {
            for (shape,gap,x) in [(0,0.,0.),(2,0.,0.),(2,0.5,0.),(2,0.,1.)] {
                let sides = [order,-order];
                let floors = sides.map(|s| OrientedSurface {node_id:format!("belt{s}"),
                    bounds:OrientedBox::new([(10.+gap)*s,-1.,0.],[10.,1.,10.],rotation).unwrap()});
                let mut loads = Loads {primitive:Some(shape),contacts:vec![(0.5,0.);2],..Default::default()};
                for (index,s) in sides.into_iter().enumerate() {
                    loads.belts.push(Belt { index,center:floors[index].bounds.center,
                        linear:[0.,0.,s*10.],angular:[0.;3] });
                }
                let frame = PartFrame {id:1,position:[x,1.,0.],rotation,linear:[0.;3],angular:[0.;3]};
                let out = step_traced(&frame,[4.,2.,2.],1./240.,120.,&loads,&floors,&mut |_,_,_| {}).unwrap();
                assert!((out.linear[2]-x*0.125).abs()<1e-7 && out.linear[1].abs()<1e-7,"{shape} {gap} {x} {out:?}");
                if shape==0 {
                    assert_eq!(out.angular,[0.;3]);
                } else {
                    let lever = if gap>0. {1.25} else {1.-x*x/4.};
                    let yaw = -0.25*lever/(19./12.);
                    assert!((out.angular[1]-yaw).abs()<1e-6,"{out:?}");
                    assert!((out.angular[0]+x*0.25).abs()<1e-6,"{out:?}");
                }
            }
        }
    }

    #[test]
    fn upright_cylinder_pivots_on_circular_rim_during_landing_and_support() {
        let rotation = [0.,-1.,0.,1.,0.,0.,0.,0.,1.];
        for split in [false,true] {
            for falling in [false,true] {
                for speed in [0.2,2.] {
                    let mut floors = Vec::new();
                    let mut loads = Loads {primitive:Some(2),..Default::default()};
                    for &x in if split {&[-10.,10.][..]} else {&[0.][..]} {
                        let center = [x,-1.,0.];
                        loads.belts.push(Belt {index:floors.len(),center,
                            linear:[0.6*speed,0.,-0.8*speed],angular:[0.;3]});
                        loads.contacts.push((0.5,0.));
                        floors.push(OrientedSurface {node_id:format!("tile{x}"),
                            bounds:OrientedBox::new(center,[10.,1.,10.],rove_client_core::physics::IDENTITY_ROTATION).unwrap()});
                    }
                    let mut p = PartFrame {id:1,position:[0.,if falling {3.001} else {3.},0.],
                        rotation,linear:[0.,if falling {-0.5} else {0.},0.],angular:[0.;3]};
                    let gravity = if falling {0.} else {-120.};
                    crate::rust_host::frame_phases::local_physics::owned_box_flight(
                        &mut p,[6.,2.,2.],[0.,gravity,0.],[0.;3],None,1./240.,&floors,&loads).unwrap();
                    let rate = ((3.*speed-0.5)/13.25_f64).min(0.25/2.75);
                    let drag = (speed-3.*rate).min(0.5*(0.5+rate));
                    for (actual,expected) in [(p.linear,[0.6*drag,rate,-0.8*drag]),
                        (p.angular,[0.8*rate,0.,0.6*rate])] {
                        for i in 0..3 {
                            assert!((actual[i]-expected[i]).abs()<1e-6,"{split} {falling} {speed} {p:?}");
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn owned_diagonal_belt_balances_edge_lift_roll_and_yaw() {
        let rotation = rove_client_core::physics::IDENTITY_ROTATION;
        let floor = OrientedSurface {node_id:"belt".into(),
            bounds:OrientedBox::new([0.,-1.,0.],[0.25,1.,10.],rotation).unwrap()};
        for speed in [0.18,2.] {
            for side in [-0.15,0.15] {
                for falling in [false,true] {
                    let belt = Belt {index:0,center:floor.bounds.center,
                        linear:[speed,0.,side],angular:[0.;3]};
                    let loads = Loads {primitive:Some(2),contacts:vec![(0.5,0.)],belts:vec![belt],..Default::default()};
                    let mut p = PartFrame {id:1,position:[0.,if falling {1.001} else {1.},0.],
                        rotation,linear:[0.,if falling {-0.5} else {0.},0.],angular:[0.;3]};
                    let gravity = if falling {0.} else {-120.};
                    crate::rust_host::frame_phases::local_physics::owned_box_flight(
                        &mut p,[4.,2.,2.],[0.,gravity,0.],[0.;3],None,1./240.,
                        std::slice::from_ref(&floor),&loads).unwrap();
                    let [x,lift,z] = p.linear;
                    let normal = 0.5+lift;
                    // Resting traction is split into two half-kicks with
                    // torque-free rotation between them. Undo the final
                    // kick and recover the first from world momentum.
                    let [roll,yaw,tilt] = if falling { p.angular } else {
                        let k = 19./12.;
                        let kick = [-2.*z,0.25*z/k,(x-0.25*normal)/k];
                        let w = std::array::from_fn(|i|p.angular[i]-0.5*kick[i]);
                        let axis = [p.rotation[0],p.rotation[3],p.rotation[6]];
                        let momentum:[f64;3] = std::array::from_fn(|i|
                            k*w[i]+(0.5-k)*dot(axis,w)*axis[i]);
                        [4.*momentum[0],2.*momentum[1]/k,2.*momentum[2]/k]
                    };
                    assert!(tilt>0. && (lift-0.25*tilt).abs()<1e-6,"{falling} {p:?}");
                    assert!((19./12.*tilt-x+0.25*normal).abs()<1e-6);
                    assert!((19./12.*yaw-0.25*z).abs()<1e-6 && (roll+2.*z).abs()<1e-6,"{falling} {p:?}");
                    let sx = speed-x-tilt;
                    let sz = side-z+roll-0.25*yaw;
                    if speed<1. { assert!(sx.hypot(sz)<1e-6); }
                    else {
                        assert!((x.hypot(z)-0.5*normal).abs()<1e-6);
                        assert!((sx*z-sz*x).abs()<1e-6 && sx*x+sz*z>0.);
                    }
                }
            }
        }
    }

    #[test]
    fn owned_cylinder_tips_about_loaded_conveyor_edge_in_either_direction() {
        let rotation = rove_client_core::physics::IDENTITY_ROTATION;
        for sign in [-1.,1.] {
            for speed in [0.15,2.] {
                for falling in [false,true] {
                    let floor = OrientedSurface {node_id:"belt".into(),
                        bounds:OrientedBox::new([0.,-1.,0.],[0.25,1.,10.],rotation).unwrap()};
                    let belt = Belt { index:0,center:floor.bounds.center,
                        linear:[sign*speed,0.,0.],angular:[0.;3] };
                    let loads = Loads {primitive:Some(2),contacts:vec![(0.5,0.)],belts:vec![belt],..Default::default()};
                    let mut p = PartFrame {id:1,position:[0.,if falling {1.001} else {1.},0.],
                        rotation,linear:[0.,if falling {-0.5} else {0.},0.],angular:[0.;3]};
                    let gravity = if falling {0.} else {-120.};
                    crate::rust_host::frame_phases::local_physics::owned_box_flight(
                        &mut p,[4.,2.,2.],[0.,gravity,0.],[0.;3],None,1./240.,
                        std::slice::from_ref(&floor),&loads).unwrap();
                    let rate = sign*p.angular[2];
                    let drag = sign*p.linear[0];
                    let normal = 0.5+p.linear[1];
                    assert!(rate>0. && (p.linear[1]-0.25*rate).abs()<1e-6,"{falling} {p:?}");
                    assert!((19./12.*rate-drag+0.25*normal).abs()<1e-6,"{p:?}");
                    assert!((drag-(speed-rate).min(0.5*normal)).abs()<1e-6,"{p:?}");
                }
            }
        }
    }

    #[test]
    fn rolling_cylinder_matches_single_and_tiled_conveyors_and_turntables() {
        let rotation = rove_client_core::physics::IDENTITY_ROTATION;
        for falling in [false,true] {
            for (speed,yaw) in [(0.3,0.),(0.,0.05),(0.,10.),(0.3,-0.05)] {
                for tiles in [&[0.][..],&[-10.,10.],&[10.,-10.]] {
                    let mut floors = Vec::new();
                    let mut loads = Loads {primitive:Some(2),..Default::default()};
                    for &x in tiles {
                        let center = [x,-1.,0.];
                        loads.belts.push(Belt {index:floors.len(),center,
                            linear:[0.,0.,speed+yaw*(0.5-x)],angular:[0.,yaw,0.]});
                        loads.contacts.push((0.5,0.5));
                        floors.push(OrientedSurface {node_id:format!("tile{x}"),
                            bounds:OrientedBox::new(center,[10.,1.,10.],rotation).unwrap()});
                    }
                    let mut p = PartFrame {id:1,position:[0.5,if falling {1.05} else {1.},0.],
                        rotation,linear:[0.,if falling {-24.} else {0.},0.],angular:[0.;3]};
                    let accel = if falling {0.} else {-120.};
                    crate::rust_host::frame_phases::local_physics::owned_box_flight(
                        &mut p,[4.,2.,2.],[0.,accel,0.],[0.;3],None,1./240.,&floors,&loads).unwrap();
                    let drag = speed/3.;
                    let budget:f64 = if falling {18.} else {0.25};
                    let cap = (budget*budget-drag*drag).sqrt()/(19./12.);
                    assert!((p.linear[2]-drag).abs()<1e-6 && (p.angular[0]+2.*drag).abs()<1e-6,
                        "{tiles:?} {falling} {p:?}");
                    assert!((p.angular[1]-yaw.clamp(-cap,cap)).abs()<1e-6,"{tiles:?} {falling} {p:?}");
                }
            }
        }
    }

    #[test]
    fn tiled_turntable_matches_continuous_surface_for_offset_centers() {
        let rotation = rove_client_core::physics::IDENTITY_ROTATION;
        for (shape,x,z) in [(1,0.,0.),(2,0.,0.),(3,0.,1.),(4,0.75,-0.75)] {
            let body_rotation = if shape==2 { [0.,-1.,0.,1.,0.,0.,0.,0.,1.] } else { rotation };
            for falling in [false,true] {
                for rate in [-20.,0.1] {
                    let simulate = |tiles:&[f64]| {
                        let mut floors = Vec::new();
                        let mut loads = Loads { primitive:Some(shape), ..Default::default() };
                        for &cx in tiles {
                            let center = [cx,-1.,0.];
                            floors.push(OrientedSurface {node_id:format!("tile{cx}"),
                                bounds:OrientedBox::new(center,[10.,1.,10.],rotation).unwrap()});
                            loads.belts.push(Belt { index:loads.contacts.len(),center,
                                linear:[-rate*z,0.,rate*(x-cx)],angular:[0.,rate,0.] });
                            loads.contacts.push((0.5,0.5));
                        }
                        let mut p = PartFrame {id:1,position:[0.,if falling {3.05} else {3.},0.],
                            rotation:body_rotation,linear:[0.,if falling {-24.} else {0.},0.],angular:[0.;3]};
                        crate::rust_host::frame_phases::local_physics::owned_box_flight(
                            &mut p,[6.;3],[0.,-120.,0.],[0.;3],None,1./240.,&floors,&loads).unwrap();
                        p
                    };
                    let single = simulate(&[0.]);
                    assert!(single.angular[1]*rate>0.);
                    for tiles in [[-10.,10.],[10.,-10.]] {
                        let split = simulate(&tiles);
                        for i in 0..3 {
                            assert!((single.linear[i]-split.linear[i]).abs()<1e-6 &&
                                (single.angular[i]-split.angular[i]).abs()<1e-6,
                                "{shape} {falling} {rate}: {single:?} {split:?}");
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn flat_wedge_impacts_share_turntable_grip_and_split_floor_rebound() {
        let rotation = rove_client_core::physics::IDENTITY_ROTATION;
        for (shape,x,z) in [(3,0.,1.),(4,0.75,-0.75)] {
            for split in [false,true] {
                let mut floors = Vec::new();
                let mut loads = Loads { primitive:Some(shape), ..Default::default() };
                for side in if split { vec![-1.,1.] } else { vec![0.] } {
                    let center = [side*10.25,-1.,0.];
                    loads.belts.push(Belt { index:floors.len(),center:[x,-1.,z],
                        linear:[0.;3],angular:[0.,if split {0.} else {0.5},0.] });
                    loads.contacts.push((0.5,if side<0. {0.} else if side>0. {1.} else {0.5}));
                    floors.push(OrientedSurface {node_id:format!("tile{side}"),
                        bounds:OrientedBox::new(center,[10.,1.,10.],rotation).unwrap()});
                }
                let mut p = PartFrame {id:1,position:[0.,3.05,0.],rotation,
                    linear:[0.,-24.,0.],angular:[0.;3]};
                crate::rust_host::frame_phases::local_physics::owned_box_flight(
                    &mut p,[6.;3],[0.;3],[0.;3],None,1./240.,&floors,&loads).unwrap();
                assert!((p.linear[1]-12.).abs()<1e-5,"{shape} {split} {p:?}");
                let expected = if split {0.} else {0.5};
                assert!((p.angular[1]-expected).abs()<1e-5,"{shape} {split} {p:?}");
                assert!(p.angular[0].hypot(p.angular[2])<1e-6);
                assert!(p.linear[0].hypot(p.linear[2])<1e-6);
            }
        }
    }

    #[test]
    fn owned_corner_wedge_tip_friction_preserves_rebound_and_angular_impulse() {
        let floor = OrientedSurface {node_id:"floor".into(),
            bounds:OrientedBox::new([0.,-1.,0.],[50.,1.,50.],rove_client_core::physics::IDENTITY_ROTATION).unwrap()};
        // Turn the pyramid upside down. Its apex is the unique contact.
        let rotation = [1.,0.,0.,0.,-1.,0.,0.,0.,-1.];
        let arm = [2.25,-4.5,2.25];
        let tensor = [[6.975,1.35,-0.675],[1.35,8.55,1.35],[-0.675,1.35,6.975]];
        for friction in [0.,0.2,1.] {
            let loads = Loads {primitive:Some(4),contacts:vec![(friction,0.5)],..Default::default()};
            let v = [8.,-24.,-3.];
            let mut p = PartFrame {id:1,position:[0.,3.05,0.],rotation,linear:v,angular:[0.;3]};
            let elapsed = crate::rust_host::frame_phases::local_physics::owned_box_flight(
                &mut p,[6.;3],[0.;3],[0.;3],None,1./240.,std::slice::from_ref(&floor),&loads).unwrap();
            assert!((elapsed-0.05/24.).abs()<1e-6,"{p:?}");
            let j:[f64;3] = std::array::from_fn(|i|2.*(p.linear[i]-v[i]));
            let rebound = p.linear[1]+p.angular[2]*arm[0]-p.angular[0]*arm[2];
            assert!((rebound-12.).abs()<1e-5,"{friction} {rebound} {p:?}");
            assert!(j[0].hypot(j[2])<=friction*j[1]+1e-7);
            if friction>0. { assert!(j[0].hypot(j[2])>0.1); }
            let vx = p.linear[0]+p.angular[1]*arm[2]-p.angular[2]*arm[1];
            let vz = p.linear[2]+p.angular[0]*arm[1]-p.angular[1]*arm[0];
            if friction == 0.2 {
                assert!((j[0].hypot(j[2])-friction*j[1]).abs()<1e-6);
                assert!(j[0]*vx+j[2]*vz < 0.);
                assert!((j[0]*vz-j[2]*vx).abs()<1e-5,"slip {vx} {vz}, impulse {j:?}");
            }
            if friction == 1. {
                assert!(j[0].hypot(j[2]) < friction*j[1]-1e-6, "{j:?}");
                assert!(vx.hypot(vz)<1e-5,"residual slip: {vx} {vz}");
            }
            for i in 0..3 {
                let (a,b) = ((i+1)%3,(i+2)%3);
                let angular = arm[a]*j[b]-arm[b]*j[a];
                // The sweep locates the contact within a microstud.
                assert!((dot(tensor[i],p.angular)-angular).abs()<1e-4,"{friction} {i} {p:?}");
            }
        }
    }

    #[test]
    fn owned_cylinder_impact_balances_pitch_within_contact_patch() {
        let floor = OrientedSurface {node_id:"ground".into(),
            bounds:OrientedBox::new([0.,-1.,0.],[50.,1.,50.],rove_client_core::physics::IDENTITY_ROTATION).unwrap()};
        let loads = Loads {primitive:Some(2),contacts:vec![(0.5,0.5)],..Default::default()};
        for cap in [false,true] {
            for sign in [-1.,1.] {
                let rotation = if cap { [0.,-1.,0.,1.,0.,0.,0.,0.,1.] } else { rove_client_core::physics::IDENTITY_ROTATION };
                let height = if cap { 2. } else { 1. };
                let frame = PartFrame { id:1,position:[0.,height+0.05,0.],rotation,
                    linear:[sign*3.,-20.,6.],angular:[0.;3] };
                let out = step_traced(&frame,[4.,2.,2.],1./240.,0.,&loads,std::slice::from_ref(&floor),&mut |_,_,_| {}).unwrap();
                assert!(out.linear[0].abs()<1e-5 && (out.linear[1]-10.).abs()<1e-5,"{cap} {out:?}");
                let roll = if cap { 0. } else { 4. };
                assert!((out.linear[2]-roll).abs()<1e-5 && (out.angular[0]-roll).abs()<1e-5,"{cap} {out:?}");
                assert!(out.angular[2].abs()<1e-5,"{cap} {out:?}");
                let edge = OrientedSurface { node_id:"edge".into(),
                    bounds:OrientedBox::new([sign*0.8,-1.,0.],[0.15,1.,5.],
                        rove_client_core::physics::IDENTITY_ROTATION).unwrap() };
                let drop = PartFrame { linear:[0.,-20.,0.], ..frame };
                let smooth = Loads { primitive:Some(2),contacts:vec![(0.,0.5)],..Default::default() };
                let tip = step_traced(&drop,[4.,2.,2.],0.002501,0.,&smooth,&[edge],&mut |_,_,_| {}).unwrap();
                assert!(tip.angular[2]*sign>1.,"{cap} {tip:?}");
                assert!(tip.linear[1]<10.,"{cap} {tip:?}");
            }
        }
    }

    #[test]
    fn owned_ball_rolls_without_slipping_under_gravity_and_applied_force() {
        let rotation = rove_client_core::physics::IDENTITY_ROTATION;
        let floor = OrientedSurface {node_id:"ground".into(),
            bounds:OrientedBox::new([0.,-1.,0.],[50.,1.,50.],rotation).unwrap()};
        for (speed,push) in [(5.,0.),(0.,7.)] {
            let mut frame = PartFrame { id:1,position:[0.,1.,0.],rotation,linear:[speed,0.,0.],angular:[0.,0.,-speed] };
            let loads = Loads {primitive:Some(0),contacts:vec![(0.5,0.)],acceleration:[push,0.,0.],..Default::default()};
            for _ in 0..60 {
                frame = step_traced(&frame,[2.;3],1./60.,120.,&loads,std::slice::from_ref(&floor),&mut |_,_,_| {}).unwrap();
            }
            assert!((frame.position[1]-1.).abs()<1e-6 && frame.linear[1].abs()<1e-6,"{frame:?}");
            assert!((frame.linear[0]-5.).abs()<1e-6 && (frame.angular[2]+5.).abs()<1e-6,"{frame:?}");
            assert!((frame.position[0]-(speed+5.)*0.5).abs()<1e-6,"{frame:?}");
        }
    }

    #[test]
    fn owned_bouncing_box_loses_twist_on_impact() {
        let rotation = rove_client_core::physics::IDENTITY_ROTATION;
        let floor = OrientedSurface { node_id:"floor".into(),
            bounds:OrientedBox::new([0.,-1.,0.],[20.,1.,20.],rotation).unwrap() };
        let loads = Loads { contacts:vec![(0.5,0.5)], ..Default::default() };
        for speed in [0.,3.,6.,10.] {
            let frame = PartFrame { id:1,position:[0.,1.01,0.],rotation,linear:[speed,-8.,0.],angular:[0.,10.,0.] };
            let out = step_traced(&frame,[2.;3],1./240.,0.,&loads,std::slice::from_ref(&floor),&mut |_,_,_| {}).unwrap();
            let drag = speed.min(6.);
            let expected = 10.-(36.-drag*drag).sqrt()*2./std::f64::consts::PI.sqrt();
            assert!((out.angular[1]-expected).abs()<1e-5,"{expected} {out:?}");
            assert!((out.linear[0]-speed+drag).abs()<1e-6 && (out.linear[1]-4.).abs()<1e-6,"{out:?}");
        }
    }

    #[test]
    fn owned_twist_shares_traction_with_sliding_and_stops_at_surface_speed() {
        let rotation = rove_client_core::physics::IDENTITY_ROTATION;
        let floor = OrientedSurface { node_id:"floor".into(),
            bounds:OrientedBox::new([0.,-1.,0.],[20.,1.,20.],rotation).unwrap() };
        for (yaw,target,speed) in [(0.,20.,0.),(0.,20.,0.15),(0.,20.,1.),(4.,0.,0.),(-0.1,0.,0.),(0.,-0.1,0.)] {
            let frame = PartFrame { id:1,position:[0.,1.,0.],rotation,linear:[0.;3],angular:[0.,yaw,0.] };
            let belt = Belt { index:0, center:floor.bounds.center, linear:[speed,0.,0.], angular:[0.,target,0.] };
            let loads = Loads { belts:vec![belt], contacts:vec![(0.5,0.)], ..Default::default() };
            let out = step_traced(&frame,[2.;3],1./240.,120.,&loads,std::slice::from_ref(&floor),&mut |_,_,_| {}).unwrap();
            let drag = speed.min(0.25);
            let cap = (0.25*0.25-drag*drag).sqrt()*2./std::f64::consts::PI.sqrt();
            let expected = yaw+(target-yaw).clamp(-cap,cap);
            assert!((out.angular[1]-expected).abs()<1e-7,"{expected} {out:?}");
            assert!((out.linear[0]-drag).abs()<1e-7);
        }
    }

    #[test]
    fn split_stationary_tiles_share_impacts_and_support_across_a_gap() {
        let rotation = rove_client_core::physics::IDENTITY_ROTATION;
        for order in [-1.,1.] {
            for gap in [0.,0.5] {
                let sides = [order,-order];
                let floors = sides.map(|s| OrientedSurface {
                    node_id:format!("tile{s}"),
                    bounds:OrientedBox::new([(10.+gap)*s,-1.,0.],[10.,1.,20.],rotation).unwrap(),
                });
                let loads = Loads { contacts:sides.map(|s| if s>0. {(1.,1.)} else {(0.,0.)}).to_vec(),
                    ..Default::default() };
                for x in [-0.25,0.,0.25] {
                    let mut frame = PartFrame { id:1,position:[x,3.,0.],rotation,
                        linear:[0.,-240.,0.],angular:[0.;3] };
                    let hit = step_traced(&frame,[4.,2.,4.],1./60.,0.,&loads,&floors,&mut |_,_,_| {}).unwrap();
                    let share = (2.+x-gap)/(4.-2.*gap);
                    assert!((hit.linear[1]-240.*share).abs()<1e-5,"{x} {gap} {hit:?}");
                    if gap > 0. {
                        let uniform = Loads { contacts:vec![(0.,0.5);2], ..Default::default() };
                        let out = step_traced(&frame,[4.,2.,4.],1./60.,0.,&uniform,&floors,&mut |_,_,_| {}).unwrap();
                        assert!((out.linear[1]-120.).abs()<1e-6 && dot(out.angular,out.angular)<1e-10,"{out:?}");
                    }
                    frame.position[1] = 1.;
                    frame.linear = [0.,0.,10.];
                    let out = step_traced(&frame,[4.,2.,4.],1./240.,120.,&loads,&floors,&mut |_,_,_| {}).unwrap();
                    assert!((out.linear[2]-(10.-0.5*share)).abs()<1e-6,"{out:?}");
                    assert!(out.angular[1]>0. && out.linear[1].abs()<1e-7,"{out:?}");
                }
            }
        }
    }

    #[test]
    fn split_belts_share_load_and_yaw_in_either_order() {
        let rotation = rove_client_core::physics::IDENTITY_ROTATION;
        for order in [-1.,1.] {
            let floors = [order,-order].map(|s| OrientedSurface {
                node_id:format!("floor{s}"),
                bounds:OrientedBox::new([10.*s,-1.,0.],[10.,1.,20.],rotation).unwrap(),
            });
            let mut loads = Loads { contacts:vec![(0.5,0.);2], ..Default::default() };
            for (index,s) in [order,-order].into_iter().enumerate() {
                loads.belts.push(Belt {index,center:floors[index].bounds.center,
                    linear:[0.,0.,10.*s],angular:[0.;3]});
            }
            for x in [-1.,0.,1.] {
                let frame = PartFrame { id:1,position:[x,1.,0.],rotation,linear:[0.;3],angular:[0.;3] };
                let out = step_traced(&frame,[4.,2.,4.],1./60.,120.,&loads,&floors,&mut |_,_,_| {}).unwrap();
                assert!((out.linear[2]-x*0.5).abs()<0.001,"{out:?}");
                if x == 0. {
                    assert!((out.angular[1]+0.375).abs()<0.001,"{out:?}");
                    assert!(dot(out.linear,out.linear)<1e-8);
                }
            }
            for yaw in [0.,3.] {
                for mixed in [false,true] {
                    let frame = PartFrame { id:1,position:[0.,3.,0.],rotation,
                        linear:[0.,-240.,0.],angular:[0.,yaw,0.] };
                    for belt in &mut loads.belts {
                        let side = belt.center[0].signum();
                        belt.linear[2] = 100.*side;
                        loads.contacts[belt.index] = (0.1, if mixed && side>0. {1.} else {0.});
                    }
                    let out = step_traced(&frame,[4.,2.,4.],1./60.,0.,&loads,&floors,&mut |_,_,_| {}).unwrap();
                    let expected = if mixed {120.} else {0.};
                    assert!((out.linear[1]-expected).abs()<0.01,"{out:?}");
                    if !mixed { assert!(out.linear[2].abs()<0.001,"{out:?}"); }
                }
            }
        }
    }

    #[test]
    fn sliding_beyond_an_overlapping_floor_releases_support() {
        let rotation = rove_client_core::physics::IDENTITY_ROTATION;
        let floor = OrientedSurface { node_id:"floor".into(),
            bounds:OrientedBox::new([0.,-1.,0.],[1.;3],rotation).unwrap() };
        let frame = PartFrame { id:1,position:[1.9,0.98,0.],rotation,
            linear:[24.,0.,0.],angular:[0.;3] };
        let loads = Loads { contacts:vec![(0.5,0.)], ..Default::default() };
        let out = step_traced(&frame,[2.;3],0.2,10.,&loads,&[floor],&mut |_,_,_| {}).unwrap();
        assert!(out.linear[1] < -1.9 && out.linear[0] > 23.95,"{out:?}");
    }

    #[test]
    fn sustained_friction_stops_sliding_and_holds_small_pushes() {
        let rot = rove_client_core::physics::IDENTITY_ROTATION;
        let floor = OrientedSurface {
            node_id:"floor".into(),
            bounds:OrientedBox::new([0.,-1.,0.],[20.,1.,20.],rot).unwrap(),
        };
        for (height,yaw) in [(1.,0.),(0.98,0.),(1.,2.)] {
            for (speed,push,expected) in [(3.,0.,2.),(0.3,0.,0.),(0.,4.,0.),(0.,7.,0.4)] {
                let frame = PartFrame { id:1,position:[0.,height,0.],rotation:rot,
                    linear:[speed,0.,0.],angular:[0.,yaw,0.] };
                let loads = Loads { contacts:vec![(0.5,0.)], acceleration:[push,0.,0.], ..Default::default() };
                let out = step_traced(&frame,[2.;3],0.2,10.,&loads,std::slice::from_ref(&floor),
                    &mut |_,_,_| {}).unwrap();
                assert!((out.linear[0]-expected).abs()<1e-7,"{frame:?} {out:?}");
                assert!(out.linear[1].abs()<1e-7);
                assert!(out.position[0]>=-1e-9);
                if speed == 3. { assert!((out.position[0]-0.5).abs()<1e-7); }
            }
        }
    }

    #[test]
    fn spinning_box_lands_and_slides_on_a_floor_without_losing_yaw() {
        let mut frame = PartFrame {
            id: 1, position: [0., 2., 0.], rotation: rove_client_core::physics::IDENTITY_ROTATION,
            linear: [3., -2., 0.], angular: [0., 4., 0.],
        };
        let floor = OrientedSurface {
            node_id: "floor".into(),
            bounds: OrientedBox::new([0.,-1.,0.], [20.,1.,20.], frame.rotation).unwrap(),
        };
        for tick in 1..=60 {
            frame = step(&frame, [4.,2.,1.], 1./60., 196.2, None, std::slice::from_ref(&floor))
                .unwrap_or_else(|err| panic!("tick {tick}: {err} {frame:?}"));
            assert!(frame.position[1] >= 1.-1e-6, "{frame:?}");
        }
        assert!((frame.position[0] - 3.).abs() < 1e-6);
        assert!((frame.position[1] - 1.).abs() < 1e-6);
        assert!(frame.linear[1].abs() < 1e-6);
        assert!((frame.rotation[0] - 4_f64.cos()).abs() < 1e-6);
        assert!((frame.angular[1] - 4.).abs() < 1e-6);
        let released = step(&frame, [4.,2.,1.], 0.05, 196.2, None, &[]).unwrap();
        assert!(released.position[1] < 0.8);
    }

    #[test]
    fn owned_spin_advances_in_free_flight_and_hits_a_post_between_clear_poses() {
        let frame = PartFrame {
            id: 1, position: [0.; 3], rotation: rove_client_core::physics::IDENTITY_ROTATION,
            linear: [0.; 3], angular: [0.,0.,std::f64::consts::PI * 10.],
        };
        let size = [8.,0.2,0.2];
        let free = step(&frame, size, 0.1, 10., None, &[]).unwrap();
        assert!((free.rotation[0]+1.).abs() < 1e-8);
        assert!((free.position[1]+0.05).abs() < 1e-8);
        assert_eq!(free.angular, frame.angular);
        let post = OrientedSurface {
            node_id: "post".into(),
            bounds: OrientedBox::new([2.,2.,0.], [0.1,0.1,1.], frame.rotation).unwrap(),
        };
        let hit = step(&frame, size, 0.1, 0., None, &[post]).unwrap();
        assert!(hit.angular[2].abs() < frame.angular[2], "{hit:?}");
        assert!(hit.position[0] > 0. && hit.position[1] < 0., "{hit:?}");
        assert!(super::super::physics_sender::validate_rotation(hit.rotation));
    }

    #[test]
    fn owned_dynamics_rejects_unsupported_motion_atomically() {
        let mut frame = PartFrame {
            id: 1,
            position: [0.; 3],
            rotation: rove_client_core::physics::IDENTITY_ROTATION,
            linear: [0.; 3],
            angular: [f64::NAN, 0., 0.],
        };
        assert_eq!(
            step(&frame, [2.; 3], 0.01, 10., None, &[]).unwrap_err(),
            "invalid_angular_velocity"
        );
        frame.angular = [0.; 3];
        assert!(step(&frame, [2.; 3], 0., 10., None, &[]).is_err());
        assert!(step(&frame, [2.; 3], 1., 10., None, &[]).is_err());
        let wall = OrientedSurface {
            node_id: "1:2".into(),
            bounds: OrientedBox::new([0.; 3], [10.; 3], frame.rotation).unwrap(),
        };
        assert_eq!(
            step(&frame, [2.; 3], 0.01, 10., None, &[wall]).unwrap_err(),
            "overlap_correction_limit"
        );
        assert_eq!(frame.position, [0.; 3]);
    }
}
