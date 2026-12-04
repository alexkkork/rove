//! Roblox members Rove was missing, found by probing every class against
//! Roblox's API dump in live games and ranking by use in real game scripts.
//! Behaviour that composes existing APIs (GuiObject tweens, Team:GetPlayers)
//! is written in Luau over those APIs; client-side constants are defaults.
use super::world::{self, WorldRef};
use mlua::{Function, Lua, MultiValue, Table, Value};
use serde_json::{json, Value as Json};

const COMPAT_KEY: &str = "__rove_compat_members";

const COMPAT_LUAU: &str = r#"
local M = {}
local active = setmetatable({}, { __mode = "k" })

-- GuiObject:TweenPosition/TweenSize/TweenSizeAndPosition (Roblox defaults:
-- Out, Quad, 1 s, no override). Returns whether the tween will play; a
-- running tween blocks a new one unless override is true. The callback gets
-- Enum.TweenStatus.Completed or Canceled.
local function guiTween(obj, goal, direction, style, time, override, callback)
    local running = active[obj]
    if running then
        if not override then
            return false
        end
        running:Cancel()
    end
    -- Like Roblox, the enum arguments may also be item names or values.
    local function item(enum, value, default)
        if value == nil then
            return default
        end
        if typeof(value) == "EnumItem" then
            return value
        end
        for _, candidate in enum:GetEnumItems() do
            if candidate.Name == value or candidate.Value == value then
                return candidate
            end
        end
        error("Unable to cast value to " .. tostring(enum), 0)
    end
    local info = TweenInfo.new(
        tonumber(time) or 1,
        item(Enum.EasingStyle, style, Enum.EasingStyle.Quad),
        item(Enum.EasingDirection, direction, Enum.EasingDirection.Out)
    )
    local tween = game:GetService("TweenService"):Create(obj, info, goal)
    active[obj] = tween
    tween.Completed:Connect(function(state)
        if active[obj] == tween then
            active[obj] = nil
        end
        if callback then
            task.spawn(callback, state == Enum.PlaybackState.Completed and Enum.TweenStatus.Completed or Enum.TweenStatus.Canceled)
        end
    end)
    tween:Play()
    return true
end

function M.TweenPosition(obj, position, direction, style, time, override, callback)
    return guiTween(obj, { Position = position }, direction, style, time, override, callback)
end
function M.TweenSize(obj, size, direction, style, time, override, callback)
    return guiTween(obj, { Size = size }, direction, style, time, override, callback)
end
function M.TweenSizeAndPosition(obj, size, position, direction, style, time, override, callback)
    return guiTween(obj, { Size = size, Position = position }, direction, style, time, override, callback)
end

function M.TeamGetPlayers(team)
    local out = {}
    local ok, players = pcall(game.FindService, game, "Players")
    if not ok or not players then
        return out
    end
    for _, player in players:GetPlayers() do
        if player.Team == team then
            table.insert(out, player)
        end
    end
    return out
end

function M.Remove(inst)
    inst.Parent = nil
end

-- No VR headset: head tracking is off and the user CFrame is identity.
function M.GetUserCFrame()
    return CFrame.identity
end
function M.GetUserCFrameEnabled()
    return false
end
function M.Nothing() end
-- Emotes need the avatar's emote catalog, which a headless client doesn't
-- load: report "not played" like Roblox does for an unknown emote.
function M.PlayEmote()
    return false
end

-- Humanoid:GetRelativeVelocityAtFloor(): the root's velocity relative to the
-- part it stands on (moving platforms), zero without a root.
function M.GetRelativeVelocityAtFloor(humanoid)
    local root = humanoid.RootPart
    if not root then
        return Vector3.zero
    end
    local velocity = root.AssemblyLinearVelocity
    if humanoid.FloorMaterial == Enum.Material.Air then
        return velocity
    end
    local params = RaycastParams.new()
    params.FilterType = Enum.RaycastFilterType.Exclude
    params.FilterDescendantsInstances = { humanoid.Parent }
    local reach = humanoid.HipHeight + root.Size.Y / 2 + 1.5
    local hit = workspace:Raycast(root.Position, Vector3.new(0, -reach, 0), params)
    if hit and hit.Instance then
        local ok, floor = pcall(hit.Instance.GetVelocityAtPosition, hit.Instance, hit.Position)
        if ok and typeof(floor) == "Vector3" then
            return velocity - floor
        end
    end
    return velocity
end

-- Player:GetCameraState(): the camera the player's input is relative to.
function M.GetCameraState(player)
    local camera = workspace.CurrentCamera
    if not camera then
        return { CFrame = CFrame.identity, Focus = CFrame.identity, FieldOfView = 70, ViewportSize = Vector2.new(1920, 1080) }
    end
    return {
        CFrame = camera.CFrame,
        Focus = camera.Focus,
        FieldOfView = camera.FieldOfView,
        ViewportSize = camera.ViewportSize,
    }
end

-- Path2D, following Roblox's implementation (RobloxPlayer, Path2D methods).
-- Control points live here, keyed by instance id: Roblox keeps them off the
-- property list, reachable only through these methods.
local paths = {}
local MAX_POINTS = 100 -- Path2D:GetMaxControlPoints()

local function points(id)
    local list = paths[id]
    if not list then
        list = {}
        paths[id] = list
    end
    return list
end

local function checkPoint(point)
    if typeof(point) ~= "Path2DControlPoint" then
        error("Variant cast failed", 0)
    end
    return point
end

local function checkIndex(method, index, last)
    index = tonumber(index) or 0
    index = index >= 0 and math.floor(index) or math.ceil(index)
    if index < 1 or index > last then
        error(string.format("Path2D:%s() at index %d access out of bounds", method, index), 0)
    end
    return index
end

-- The parent a Path2D draws in: a GuiBase2d, else "invalid parent".
local function drawingParent(path)
    local parent = path.Parent
    if parent == nil or not parent:IsA("GuiBase2d") then
        error("Attempting to use Path2D with invalid parent", 0)
    end
    return parent
end

function M.Path2DGetControlPoints(id)
    return table.clone(points(id))
end
function M.Path2DSetControlPoints(id, list)
    if type(list) ~= "table" then
        error("Unable to cast " .. typeof(list) .. " to Array", 0)
    end
    local copy = {}
    for i, point in ipairs(list) do
        if i > MAX_POINTS then
            break
        end
        copy[i] = checkPoint(point)
    end
    paths[id] = copy
    if #list > MAX_POINTS then
        error(string.format("Path2D:SetControlPoints() only supports %d control points.", MAX_POINTS), 0)
    end
end
function M.Path2DGetControlPoint(id, index)
    local list = points(id)
    return list[checkIndex("GetControlPoint", index, #list)]
end
function M.Path2DInsertControlPoint(path, id, index, point)
    local list = points(id)
    index = checkIndex("InsertControlPoint", index, #list + 1)
    if #list >= MAX_POINTS then
        error(string.format("Path2D:InsertControlPoint() only supports %d control points.", MAX_POINTS), 0)
    end
    checkPoint(point)
    drawingParent(path)
    table.insert(list, index, point)
end
function M.Path2DRemoveControlPoint(id, index)
    local list = points(id)
    table.remove(list, checkIndex("RemoveControlPoint", index, #list))
end
function M.Path2DUpdateControlPoint(path, id, index, point)
    local list = points(id)
    index = checkIndex("UpdateControlPoint", index, #list)
    checkPoint(point)
    drawingParent(path)
    list[index] = point
end
function M.Path2DGetMaxControlPoints()
    return MAX_POINTS
end

-- Geometry. Points resolve against the parent's absolute rectangle
-- (position + scale * size + offset; tangents relative). Between two points
-- a segment is a cubic Bezier when the first point's RightTangent and the
-- second's LeftTangent are both non-zero, a quadratic one (the non-zero
-- handle as control point) when one is, else a line. A closed path with at
-- least three points adds the segment back to the first point. Segments are
-- kept as polynomials p(t) = c0 + c1 t + c2 t^2 + c3 t^3.
local function parentRect(path)
    local parent = drawingParent(path)
    local ok, position, size = pcall(function()
        return parent.AbsolutePosition, parent.AbsoluteSize
    end)
    if not ok or typeof(position) ~= "Vector2" or typeof(size) ~= "Vector2" then
        return 0, 0, 0, 0
    end
    return position.X, position.Y, size.X, size.Y
end

-- All geometry is float32 like Roblox's (checked value for value against a
-- live Roblox server: GetLength, positions, tangents and the arc-length
-- variants all match to the bit). f32() rounds after every operation.
local function f32(x)
    return (string.unpack("<f", string.pack("<f", x)))
end
local function v2add(a, b) return { f32(a[1] + b[1]), f32(a[2] + b[2]) } end
local function v2sub(a, b) return { f32(a[1] - b[1]), f32(a[2] - b[2]) } end
local function v2mul(a, k) return { f32(a[1] * k), f32(a[2] * k) } end
local function v2len(a) return f32(math.sqrt(f32(f32(a[1] * a[1]) + f32(a[2] * a[2])))) end
local ZERO = { 0, 0 }

local function resolve(udim, w, h)
    return { f32(f32(udim.X.Scale * w) + udim.X.Offset), f32(f32(udim.Y.Scale * h) + udim.Y.Offset) }
end

local function buildSegments(path, id)
    local px, py, w, h = parentRect(path)
    px, py, w, h = f32(px), f32(py), f32(w), f32(h)
    local list = points(id)
    local abs = {}
    for i, point in ipairs(list) do
        local pos = resolve(point.Position, w, h)
        abs[i] = {
            p = { f32(px + pos[1]), f32(py + pos[2]) },
            l = resolve(point.LeftTangent, w, h),
            r = resolve(point.RightTangent, w, h),
        }
    end
    if path.Closed and #abs >= 3 then
        abs[#abs + 1] = abs[1]
    end
    local segs = {}
    for i = 1, #abs - 1 do
        local a, b = abs[i], abs[i + 1]
        local p0, p3, out, inn = a.p, b.p, a.r, b.l
        local hasOut = out[1] ~= 0 or out[2] ~= 0
        local hasIn = inn[1] ~= 0 or inn[2] ~= 0
        local seg
        if hasOut and hasIn then
            local x1, x2 = v2add(p0, out), v2add(p3, inn)
            seg = {
                curve = true, kind = 2, p0 = p0,
                A = v2mul(v2sub(x1, p0), 3),
                B = v2add(v2mul(v2add(p0, x2), 3), v2mul(x1, -6)),
                C = v2sub(v2add(v2mul(v2sub(x1, x2), 3), p3), p0),
            }
        elseif hasOut then
            local c = v2add(out, p0)
            local d = v2sub(c, p0)
            seg = { curve = true, kind = 1, p0 = p0, A = v2add(d, d), B = v2add(v2sub(p0, v2add(c, c)), p3), C = ZERO }
        elseif hasIn then
            local c = v2add(inn, p3)
            local d = v2sub(c, p0)
            seg = { curve = true, kind = 1, p0 = p0, A = v2add(d, d), B = v2add(p3, v2sub(p0, v2add(c, c))), C = ZERO }
        else
            seg = { curve = false, kind = 0, p0 = p0, A = p3 }
        end
        segs[i] = seg
    end
    return segs, list
end

-- P(t) - p0 = ((C t + B) t + A) t
local function evalRel(seg, t)
    return v2mul(v2add(seg.A, v2mul(v2add(v2mul(seg.C, t), seg.B), t)), t)
end
local function evaluate(seg, t)
    local v = seg.curve and v2add(seg.A, v2mul(v2add(v2mul(seg.C, t), seg.B), t)) or v2sub(seg.A, seg.p0)
    return v2add(seg.p0, v2mul(v, t))
end
-- P'(t) = A + (2B + 3C t) t
local function derivative(seg, t)
    if seg.curve then
        return v2add(seg.A, v2mul(v2add(v2add(seg.B, seg.B), v2mul(seg.C, f32(t * 3))), t))
    end
    return v2sub(seg.A, seg.p0)
end

-- Arc length: split an interval while its two half chords exceed its chord
-- by more than 1e-5 (points relative to the segment start).
local function adaptive(seg, t0, t1, st, en, chord, depth)
    local tm = f32(f32(t0 + t1) * 0.5)
    local m = evalRel(seg, tm)
    local left, right = v2len(v2sub(m, st)), v2len(v2sub(en, m))
    local sum = f32(left + right)
    -- The tolerance is a double literal: the comparison is in double.
    if depth < 40 and chord + 0.00001 < sum then
        return f32(adaptive(seg, t0, tm, st, m, left, depth + 1) + adaptive(seg, tm, t1, m, en, right, depth + 1))
    end
    return sum
end

local function segmentLength(seg)
    if not seg.curve then
        return v2len(v2sub(seg.A, seg.p0))
    end
    local e = evalRel(seg, 1)
    return adaptive(seg, 0, 1, ZERO, e, v2len(e), 0)
end

local function locate(segs, t)
    local n = #segs
    local scaled = f32(t * n)
    local index = math.floor(math.clamp(scaled, 0, n - 1))
    return segs[index + 1], f32(scaled - index)
end

-- t along the arc length -> (segment, local parameter): the remaining
-- length is turned into a parameter with 32 RK4 steps of dt/ds = 1/|P'(t)|.
local SIXTH = f32(1 / 6)
local function arcLocate(segs, t)
    local total = 0
    for _, seg in ipairs(segs) do
        total = f32(total + segmentLength(seg))
    end
    local target = f32(total * t)
    for _, seg in ipairs(segs) do
        local length = segmentLength(seg)
        if target <= length then
            if not seg.curve then
                return seg, length ~= 0 and f32(target / length) or 0
            end
            local h = f32(target * 0.03125)
            local B2, C3 = v2add(seg.B, seg.B), v2mul(seg.C, 3)
            local function rate(u)
                return f32(h / v2len(v2add(seg.A, v2mul(v2add(B2, v2mul(C3, u)), u))))
            end
            local u = 0
            for _ = 1, 32 do
                local k1 = rate(u)
                local k2 = rate(f32(u + f32(k1 * 0.5)))
                local k3 = rate(f32(u + f32(k2 * 0.5)))
                local k4 = rate(f32(u + k3))
                u = f32(u + f32(f32(f32(k1 + f32(f32(k2 + k3) + f32(k2 + k3))) + k4) * SIXTH))
            end
            return seg, u
        end
        target = f32(target - length)
    end
    return segs[1], 0
end

local function clampT(t)
    t = f32(tonumber(t) or 0)
    if not (t >= 0) then
        return 0
    end
    return math.min(t, 1)
end

-- An absolute point as Roblox returns it: scale within the parent's
-- rectangle, or whole-pixel offsets when that rectangle has no area.
local function toUDim2(path, p)
    local px, py, w, h = parentRect(path)
    px, py, w, h = f32(px), f32(py), f32(w), f32(h)
    local area = math.abs(f32(w * h))
    if area == 0 or area <= f32(f32(area + 1) * 0.00001) then
        local x, y = p[1], p[2]
        local ix = x >= 0 and math.floor(x) or math.ceil(x)
        local iy = y >= 0 and math.floor(y) or math.ceil(y)
        return UDim2.fromOffset(ix, iy)
    end
    return UDim2.fromScale(f32(f32(p[1] - px) / w), f32(f32(p[2] - py) / h))
end

local function querySegments(path, id, method)
    if #points(id) <= 1 then
        error("Path2D:" .. method .. "() attempting to query with zero segments", 0)
    end
    return (buildSegments(path, id))
end

function M.Path2DGetSegmentCount(path, id)
    return #(buildSegments(path, id))
end

function M.Path2DGetLength(path, id)
    local total = 0
    for _, seg in ipairs((buildSegments(path, id))) do
        total = f32(total + segmentLength(seg))
    end
    return total
end

function M.Path2DGetPositionOnCurve(path, id, t)
    local seg, u = locate(querySegments(path, id, "GetPositionOnCurve"), clampT(t))
    return toUDim2(path, evaluate(seg, u))
end

function M.Path2DGetPositionOnCurveArcLength(path, id, t)
    local seg, u = arcLocate(querySegments(path, id, "GetPositionOnCurveArcLength"), clampT(t))
    return toUDim2(path, evaluate(seg, u))
end

function M.Path2DGetTangentOnCurve(path, id, t)
    local seg, u = locate(querySegments(path, id, "GetTangentOnCurve"), clampT(t))
    local d = derivative(seg, u)
    return Vector2.new(d[1], d[2])
end

function M.Path2DGetTangentOnCurveArcLength(path, id, t)
    local seg, u = arcLocate(querySegments(path, id, "GetTangentOnCurveArcLength"), clampT(t))
    local d = derivative(seg, u)
    return Vector2.new(d[1], d[2])
end

-- A segment's extents as Roblox computes them (RobloxPlayer sub_103ACE4D0):
-- the curve is turned back into Bezier control points, its end points
-- bound it, and the extremes inside come from the Bernstein form.
local function extend(seg, minX, minY, maxX, maxY)
    local function add(x, y)
        minX, minY = math.min(minX, x), math.min(minY, y)
        maxX, maxY = math.max(maxX, x), math.max(maxY, y)
    end
    local p0 = seg.p0
    if seg.kind == 0 then
        add(p0[1], p0[2])
        add(seg.A[1], seg.A[2])
    elseif seg.kind == 1 then
        local c = v2add(p0, v2mul(seg.A, 0.5))
        local p3 = v2add(seg.B, v2sub(v2add(c, c), p0))
        add(p0[1], p0[2])
        add(p3[1], p3[2])
        local outside = false
        for axis = 1, 2 do
            local lo, hi = math.min(p0[axis], p3[axis]), math.max(p0[axis], p3[axis])
            if c[axis] < lo or c[axis] > hi then
                outside = true
            end
        end
        if outside then
            local e = {}
            for axis = 1, 2 do
                local a, b, q = p0[axis], c[axis], p3[axis]
                local t = f32(f32(a - b) / f32(f32(a - f32(b + b)) + q))
                if not (t >= 0) then t = 0 end
                if t > 1 then t = 1 end
                local u = f32(1 - t)
                e[axis] = f32(f32(q * f32(t * t)) + f32(u * f32(f32(a * u) + f32(b * f32(t + t)))))
            end
            add(e[1], e[2])
        end
    else
        local third = f32(1 / 3)
        local x1 = v2add(p0, v2mul(seg.A, third))
        local x1x2 = v2add(x1, x1)
        local x2 = v2add(v2sub(x1x2, p0), v2mul(seg.B, third))
        local p3 = v2add(seg.C, v2add(p0, v2mul(v2sub(x2, x1), 3)))
        add(p0[1], p0[2])
        add(p3[1], p3[2])
        for axis = 1, 2 do
            local a0, b1, b2, a3 = p0[axis], x1[axis], x2[axis], p3[axis]
            local k1, k2 = f32(b1 * 3), f32(b2 * 3)
            local qa = f32(f32(f32(k1 - a0) - k2) + a3)
            local qb = f32(f32(a0 - x1x2[axis]) + b2)
            local disc = f32(f32(qb * qb) - f32(f32(b1 - a0) * qa))
            if disc >= 0 and qa ~= 0 then
                local r = f32(math.sqrt(math.abs(disc)))
                for _, t in { f32(f32(-qb - r) / qa), f32(f32(r - qb) / qa) } do
                    if not (t >= 0) then t = 0 end
                    if t > 1 then t = 1 end
                    local u = f32(1 - t)
                    local v = f32(f32(f32(u * f32(u * u)) * a0)
                        + f32(t * f32(f32(f32(u * u) * k1) + f32(t * f32(f32(t * a3) + f32(u * k2))))))
                    if axis == 1 then
                        minX, maxX = math.min(minX, v), math.max(maxX, v)
                    else
                        minY, maxY = math.min(minY, v), math.max(maxY, v)
                    end
                end
            end
        end
    end
    return minX, minY, maxX, maxY
end

function M.Path2DGetBoundingRect(path, id)
    local minX, minY, maxX, maxY = math.huge, math.huge, -math.huge, -math.huge
    local segs = buildSegments(path, id)
    for _, seg in ipairs(segs) do
        minX, minY, maxX, maxY = extend(seg, minX, minY, maxX, maxY)
    end
    if #segs == 0 then
        minX, minY, maxX, maxY = 0, 0, 0, 0
    end
    local thickness = path.Thickness
    local pad = thickness ~= 0 and f32((thickness + 1) * 0.5) or 0
    return Rect.new(f32(minX - pad), f32(minY - pad), f32(maxX + pad), f32(maxY + pad))
end

-- Client answers a headless client still gives (checked on a Roblox server):
-- Camera:GetPanSpeed()/GetTiltSpeed() are 0, the inspect menu starts enabled,
-- the emotes menu closed, the audio listener is the camera, and with no tool
-- equipped the tool icon is "".
local inspectMenuEnabled = true
function M.ZeroSpeed() return 0 end
function M.GetInspectMenuEnabled() return inspectMenuEnabled end
function M.SetInspectMenuEnabled(_, enabled)
    if enabled == nil then
        error("Argument 1 missing or nil", 0)
    end
    inspectMenuEnabled = enabled and true or false
end
function M.GetListener() return Enum.ListenerType.Camera, nil end
function M.GetCurrentLocalToolIcon()
    local player = game:GetService("Players").LocalPlayer
    local character = player and player.Character
    local tool = character and character:FindFirstChildOfClass("Tool")
    return tool and tool.TextureId or ""
end

function M.NumPlayers(players)
    return #players:GetPlayers()
end

return M
"#;

fn compat(lua: &Lua) -> mlua::Result<Table> {
    if let Ok(table) = lua.named_registry_value::<Table>(COMPAT_KEY) {
        return Ok(table);
    }
    let table: Table = lua.load(COMPAT_LUAU).set_name("=rove-compat").call(())?;
    lua.set_named_registry_value(COMPAT_KEY, table.clone())?;
    Ok(table)
}

fn call(lua: &Lua, ctx: &WorldRef, id: &str, name: &str, args: MultiValue) -> mlua::Result<MultiValue> {
    let f: Function = compat(lua)?.get(name)?;
    let mut all = MultiValue::new();
    all.push_back(world::instance(lua, ctx, id)?);
    all.extend(args);
    f.call(all)
}

/// Path2D methods get the instance and its id (control points are stored by id).
fn call_path(lua: &Lua, ctx: &WorldRef, id: &str, name: &str, with_instance: bool, args: MultiValue) -> mlua::Result<MultiValue> {
    let f: Function = compat(lua)?.get(name)?;
    let mut all = MultiValue::new();
    if with_instance {
        all.push_back(world::instance(lua, ctx, id)?);
    }
    all.push_back(Value::String(lua.create_string(id)?));
    all.extend(args);
    f.call(all)
}

macro_rules! path_method {
    ($fn_name:ident, $name:literal, $with_instance:expr) => {
        fn $fn_name(lua: &Lua, ctx: &WorldRef, id: &str, args: MultiValue) -> mlua::Result<MultiValue> {
            call_path(lua, ctx, id, $name, $with_instance, args)
        }
    };
}
path_method!(path_get_control_points, "Path2DGetControlPoints", false);
path_method!(path_set_control_points, "Path2DSetControlPoints", false);
path_method!(path_get_control_point, "Path2DGetControlPoint", false);
path_method!(path_insert_control_point, "Path2DInsertControlPoint", true);
path_method!(path_remove_control_point, "Path2DRemoveControlPoint", false);
path_method!(path_update_control_point, "Path2DUpdateControlPoint", true);
path_method!(path_get_max_control_points, "Path2DGetMaxControlPoints", false);
path_method!(path_get_segment_count, "Path2DGetSegmentCount", true);
path_method!(path_get_position_on_curve, "Path2DGetPositionOnCurve", true);
path_method!(path_get_position_on_curve_arc, "Path2DGetPositionOnCurveArcLength", true);
path_method!(path_get_tangent_on_curve, "Path2DGetTangentOnCurve", true);
path_method!(path_get_tangent_on_curve_arc, "Path2DGetTangentOnCurveArcLength", true);
path_method!(path_get_length, "Path2DGetLength", true);
path_method!(path_get_bounding_rect, "Path2DGetBoundingRect", true);

macro_rules! compat_method {
    ($fn_name:ident, $name:literal) => {
        fn $fn_name(lua: &Lua, ctx: &WorldRef, id: &str, args: MultiValue) -> mlua::Result<MultiValue> {
            call(lua, ctx, id, $name, args)
        }
    };
}
compat_method!(tween_position, "TweenPosition");
compat_method!(tween_size, "TweenSize");
compat_method!(tween_size_and_position, "TweenSizeAndPosition");
compat_method!(team_get_players, "TeamGetPlayers");
compat_method!(remove, "Remove");
compat_method!(get_user_cframe, "GetUserCFrame");
compat_method!(get_user_cframe_enabled, "GetUserCFrameEnabled");
compat_method!(nothing, "Nothing");
compat_method!(play_emote, "PlayEmote");
compat_method!(relative_velocity_at_floor, "GetRelativeVelocityAtFloor");
compat_method!(get_camera_state, "GetCameraState");
compat_method!(zero_speed, "ZeroSpeed");
compat_method!(get_inspect_menu_enabled, "GetInspectMenuEnabled");
compat_method!(set_inspect_menu_enabled, "SetInspectMenuEnabled");
compat_method!(get_listener, "GetListener");
compat_method!(get_current_local_tool_icon, "GetCurrentLocalToolIcon");

fn num_players(lua: &Lua, ctx: &WorldRef, id: &str) -> mlua::Result<Option<Value>> {
    if ctx.borrow().nodes.class_name(id) != Some("Players") {
        return Ok(None);
    }
    Ok(call(lua, ctx, id, "NumPlayers", MultiValue::new())?.into_iter().next())
}

/// Resident memory of this client in MB (Stats:GetTotalMemoryUsageMb()).
fn resident_mb() -> f64 {
    let pages = std::fs::read_to_string("/proc/self/statm")
        .ok()
        .and_then(|s| s.split_whitespace().nth(1).and_then(|v| v.parse::<f64>().ok()));
    match pages {
        Some(pages) => pages * 4096.0 / (1024.0 * 1024.0),
        None => 512.0,
    }
}
fn stats_total_memory(_: &Lua, _: &WorldRef, _: &str, _: MultiValue) -> mlua::Result<MultiValue> {
    Ok(MultiValue::from_vec(vec![Value::Number(resident_mb())]))
}
/// Per-tag memory (Enum.DeveloperMemoryTag): Luau heap for LuaHeap, a share
/// of the total for the rest.
/// The tag is a reflection enum cast (checked on a server): an item, its value (2.5
/// truncates) or its exact name; nil is "Argument 1 missing or nil", anything else
/// "Unable to cast <type> to DeveloperMemoryTag".
fn stats_memory_for_tag(lua: &Lua, _: &WorldRef, _: &str, args: MultiValue) -> mlua::Result<MultiValue> {
    let value = super::enums::cast_enum_arg(lua, "DeveloperMemoryTag", args.front(), 1)?;
    let name = super::enums::catalog_items("DeveloperMemoryTag")
        .unwrap_or_default()
        .into_iter()
        .find(|(_, v)| *v == value)
        .map(|(name, _)| name)
        .unwrap_or_default();
    let mb = match name.as_str() {
        "LuaHeap" | "Script" => lua.used_memory() as f64 / (1024.0 * 1024.0),
        "Internal" => resident_mb() * 0.4,
        _ => resident_mb() * 0.05,
    };
    Ok(MultiValue::from_vec(vec![Value::Number(mb)]))
}

pub(super) fn install(ctx: &WorldRef) {
    for class in ["GuiObject"] {
        world::register_method(ctx, class, "TweenPosition", tween_position);
        world::register_method(ctx, class, "TweenSize", tween_size);
        world::register_method(ctx, class, "TweenSizeAndPosition", tween_size_and_position);
    }
    world::register_method(ctx, "Team", "GetPlayers", team_get_players);
    world::register_method(ctx, "Instance", "Remove", remove);
    world::register_getter(ctx, "NumPlayers", num_players);
    for class in ["UserInputService", "VRService"] {
        world::register_method(ctx, class, "GetUserCFrame", get_user_cframe);
        world::register_method(ctx, class, "GetUserCFrameEnabled", get_user_cframe_enabled);
        world::register_method(ctx, class, "RecenterUserHeadCFrame", nothing);
    }
    world::register_method(ctx, "Humanoid", "PlayEmote", play_emote);
    world::register_method(ctx, "Humanoid", "GetAppliedDescription", applied_description);
    world::register_method(ctx, "TextChannel", "DisplaySystemMessage", display_system_message);
    world::register_method(ctx, "UserSettings", "IsUserFeatureEnabled", user_feature_enabled);
    // Older analytics calls only send telemetry; a headless client has none
    // to send, so they do nothing instead of erroring in game scripts.
    for name in ["FireLogEvent", "FireCustomEvent", "FireEvent", "FireInGameEconomyEvent", "FirePlayerProgressionEvent"] {
        world::register_method(ctx, "AnalyticsService", name, analytics_noop);
    }
    world::register_method(ctx, "Humanoid", "GetRelativeVelocityAtFloor", relative_velocity_at_floor);
    world::register_method(ctx, "Player", "GetCameraState", get_camera_state);
    world::register_method(ctx, "Camera", "GetPanSpeed", zero_speed);
    world::register_method(ctx, "Camera", "GetTiltSpeed", zero_speed);
    world::register_method(ctx, "GuiService", "GetInspectMenuEnabled", get_inspect_menu_enabled);
    world::register_method(ctx, "GuiService", "SetInspectMenuEnabled", set_inspect_menu_enabled);
    world::register_method(ctx, "SoundService", "GetListener", get_listener);
    world::register_method(ctx, "ContextActionService", "GetCurrentLocalToolIcon", get_current_local_tool_icon);
    world::register_method(ctx, "Stats", "GetTotalMemoryUsageMb", stats_total_memory);
    world::register_method(ctx, "Stats", "GetMemoryUsageMbForTag", stats_memory_for_tag);
    for (name, method) in [
        ("GetControlPoints", path_get_control_points as world::Method),
        ("SetControlPoints", path_set_control_points),
        ("GetControlPoint", path_get_control_point),
        ("InsertControlPoint", path_insert_control_point),
        ("RemoveControlPoint", path_remove_control_point),
        ("UpdateControlPoint", path_update_control_point),
        ("GetMaxControlPoints", path_get_max_control_points),
        ("GetSegmentCount", path_get_segment_count),
        ("GetPositionOnCurve", path_get_position_on_curve),
        ("GetPositionOnCurveArcLength", path_get_position_on_curve_arc),
        ("GetTangentOnCurve", path_get_tangent_on_curve),
        ("GetTangentOnCurveArcLength", path_get_tangent_on_curve_arc),
        ("GetLength", path_get_length),
        ("GetBoundingRect", path_get_bounding_rect),
    ] {
        world::register_method(ctx, "Path2D", name, method);
    }
}

/// Client-side values Roblox gives these properties when the server doesn't
/// send one (a public server, a client with no VR or on-screen keyboard).
pub(super) fn client_default(class: &str, key: &str) -> Option<Json> {
    // Built only for the one property that needs it: this function is asked
    // about every name a read falls back to defaults for (each `parent.Child`
    // index among them), and nearly always answers None.
    let identity = || json!({"$cframe":{"position":[0,0,0],"rotation":[1,0,0,0,1,0,0,0,1]}});
    Some(match (class, key) {
        ("DataModel", "PrivateServerId" | "VIPServerId") => json!(""),
        ("DataModel", "PrivateServerOwnerId" | "VIPServerOwnerId") => json!(0),
        ("DataModel", "MatchmakingType") => json!({"$enum":{"type":"MatchmakingType","name":"Default","value":0}}),
        ("DataModel", "GearGenreSetting") => json!({"$enum":{"type":"GearGenreSetting","name":"AllGenres","value":0}}),
        ("Workspace", "FilteringEnabled") => json!(true),
        // Place settings read before Workspace's own properties arrive get
        // Roblox's defaults (a Roblox server: Gravity 196.2; sUNC's game reads it).
        ("Workspace", "Gravity") => json!(196.1999969482422),
        ("Workspace", "AirDensity") => json!(0.0012000000569969416),
        ("Workspace", "FallenPartsDestroyHeight") => json!(-500.0),
        ("Workspace", "GlobalWind") => json!({"$vector3":[0,0,0]}),
        ("Players", "BubbleChat") => json!(false),
        ("Players", "ClassicChat") => json!(true),
        ("Player", "AutoJumpEnabled" | "CanLoadCharacterAppearance") => json!(true),
        ("Player", "GameplayPaused" | "HasRobloxSubscription") => json!(false),
        ("Player", "HealthDisplayDistance" | "NameDisplayDistance") => json!(100),
        ("Player", "FollowUserId") => json!(0),
        ("Player", "PartyId") => json!(""),
        ("Player", "RespawnLocation") => Json::Null,
        ("UserInputService", "MouseIcon") => json!(""),
        ("UserInputService", "ModalEnabled" | "OnScreenKeyboardVisible") => json!(false),
        ("UserInputService", "OnScreenKeyboardPosition" | "OnScreenKeyboardSize") => json!({"$vector2":[0,0]}),
        ("UserInputService", "UserHeadCFrame") => identity(),
        ("PlayerGui", "SelectionImageObject") => Json::Null,
        // A desktop window is landscape (inferred; not measurable on a server,
        // which has no PlayerGui).
        ("PlayerGui", "CurrentScreenOrientation") => json!({"$enum":{"type":"ScreenOrientation","name":"LandscapeLeft","value":0}}),
        ("LocalizationService", "RobloxLocaleId" | "SystemLocaleId") => json!("en-us"),
        // Measured on a Roblox server (no VR device): input is the head, follow cam on.
        ("VRService", "GuiInputUserCFrame") => json!({"$enum":{"type":"UserCFrame","name":"Head","value":0}}),
        ("VRService", "ThirdPersonFollowCamEnabled") => json!(true),
        ("Tool", "TextureId") => json!(""),
        ("Script" | "LocalScript", "RunContext") => json!({"$enum":{"type":"RunContext","name":"Legacy","value":0}}),
        ("LocalizationService", "ForcePlayModeGameLocaleId" | "ForcePlayModeRobloxLocaleId") => json!(""),
        ("Lighting", "ShadowColor") => json!({"$color3":[178.0 / 255.0, 178.0 / 255.0, 184.0 / 255.0]}),
        _ => return None,
    })
}

/// `Humanoid:GetAppliedDescription()`: a copy of the HumanoidDescription the
/// character wears (the engine keeps it as a child of the Humanoid), or a
/// default one. Each call returns a new copy, as on Roblox. Emote menus read
/// its emote list.
fn applied_description(lua: &Lua, ctx: &WorldRef, id: &str, _args: MultiValue) -> mlua::Result<MultiValue> {
    let humanoid = world::instance(lua, ctx, id)?;
    let copy: Value = lua
        .load("local h = ... local d = h:FindFirstChildOfClass('HumanoidDescription') return d and d:Clone() or Instance.new('HumanoidDescription')")
        .call(humanoid)?;
    Ok(MultiValue::from_vec(vec![copy]))
}

/// `TextChannel:DisplaySystemMessage(text)`: a system line in the local chat
/// window. A headless client has no window, so the line goes to the client's
/// output instead of failing the game's chat script.
fn display_system_message(lua: &Lua, _ctx: &WorldRef, _id: &str, args: MultiValue) -> mlua::Result<MultiValue> {
    let text = match args.into_iter().next() {
        Some(Value::String(s)) => s.to_string_lossy().to_string(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Integer(n)) => n.to_string(),
        _ => return Err(mlua::Error::RuntimeError("Argument 1 missing or nil".into())),
    };
    let print: mlua::Function = lua.globals().get("print")?;
    print.call::<()>(format!("[system message] {text}"))?;
    Ok(MultiValue::new())
}

/// `UserSettings():IsUserFeatureEnabled(name)`: Roblox's per-user feature
/// flags. A client that hasn't been enrolled in any reads false for each.
fn user_feature_enabled(_lua: &Lua, _ctx: &WorldRef, _id: &str, args: MultiValue) -> mlua::Result<MultiValue> {
    match args.into_iter().next() {
        Some(Value::String(_)) => Ok(MultiValue::from_vec(vec![Value::Boolean(false)])),
        _ => Err(mlua::Error::RuntimeError("Argument 1 missing or nil".into())),
    }
}

fn analytics_noop(_lua: &Lua, _ctx: &WorldRef, _id: &str, _args: MultiValue) -> mlua::Result<MultiValue> {
    Ok(MultiValue::new())
}

