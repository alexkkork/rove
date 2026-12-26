//! Engine methods read a property the server never sent (it holds its default, or the
//! instance is still arriving) as a script's read of it does: TweenService tweens start
//! from that value, and GetPivot, GetBoundingBox, GetExtentsSize and GetMass measure the
//! part a script reads instead of failing with "property 'X' unavailable in snapshot".
use super::{install_bindings, playback, world};
use serde_json::json;
use std::{cell::RefCell, rc::Rc};

/// A received Lighting service holding only ClockTime and Brightness, as live servers
/// send it (FogEnd, FogStart, ColorShift_Bottom, ExposureCompensation, Ambient,
/// FogColor and EnvironmentDiffuseScale hold their defaults and are left out), and a
/// received Model whose one Part is still arriving (its material is known, its CFrame,
/// Size, Shape and PivotOffset are not) or, with `complete`, was received whole without
/// its default-valued properties. Loose is a part still arriving with only Anchored.
fn received_world(complete: bool) -> (mlua::Lua, world::WorldRef) {
    let snapshot = json!({
        "version": 1,
        "sequence": 0,
        "services": {"Workspace": "workspace", "Lighting": "lighting", "MaterialService": "materials"},
        "nodes": [
            {"id": "game", "class_name": "DataModel", "name": "game"},
            {"id": "workspace", "class_name": "Workspace", "name": "Workspace", "parent": "game"},
            {"id": "lighting", "class_name": "Lighting", "name": "Lighting", "parent": "game",
             "properties": {"ClockTime": 14.5, "Brightness": 2}, "server_owned": true,
             "received_creation_complete": complete},
            {"id": "materials", "class_name": "MaterialService", "name": "MaterialService", "parent": "game",
             "properties": {}, "server_owned": true, "received_creation_complete": true},
            {"id": "crate", "class_name": "Model", "name": "Crate", "parent": "workspace",
             "properties": {}, "server_owned": true, "received_creation_complete": complete},
            {"id": "body", "class_name": "Part", "name": "Body", "parent": "crate",
             "properties": {"Anchored": true, "Material": {"$enum": {"type": "Material", "value": 256}},
                            "MaterialVariant": "", "CustomPhysicalProperties": null},
             "server_owned": true, "received_creation_complete": complete},
            {"id": "loose", "class_name": "Part", "name": "Loose", "parent": "workspace",
             "properties": {"Anchored": true}, "server_owned": true,
             "received_creation_complete": complete}
        ]
    });
    let ctx = Rc::new(RefCell::new(world::World::from_snapshot(&snapshot, None).unwrap()));
    let lua = mlua::Lua::new();
    install_bindings(&lua, &ctx).unwrap();
    (lua, ctx)
}

#[test]
fn tweens_of_unsent_lighting_properties_start_from_the_value_a_script_reads() -> mlua::Result<()> {
    for complete in [false, true] {
        let (lua, ctx) = received_world(complete);
        lua.load(r#"
            local L = game:GetService("Lighting")
            local TS = game:GetService("TweenService")
            goals = {
                FogEnd = 100, FogStart = 10, ExposureCompensation = 1, EnvironmentDiffuseScale = 1,
                ColorShift_Bottom = Color3.new(1, 0, 0), Ambient = Color3.new(0, 1, 0),
                FogColor = Color3.new(0, 0, 1), ClockTime = 6, Brightness = 3,
            }
            starts = {}
            for key in goals do
                starts[key] = L[key]
            end
            assert(starts.FogEnd == 100000, tostring(starts.FogEnd))
            tweens = {}
            for key, goal in goals do
                -- Each goal in its own tween, as LightingController:TweenProperties does.
                local tween = TS:Create(L, TweenInfo.new(1, Enum.EasingStyle.Linear), {[key] = goal})
                tween:Play()
                table.insert(tweens, tween)
            end
        "#).exec()?;
        playback::step(&lua, &ctx, 0.5)?;
        lua.load(r#"
            local L = game:GetService("Lighting")
            local function near(a, b) return math.abs(a - b) <= 1e-3 * math.max(1, math.abs(b)) end
            for key, goal in goals do
                local start, now = starts[key], L[key]
                if typeof(goal) == "Color3" then
                    assert(near(now.R, (start.R + goal.R) / 2) and near(now.G, (start.G + goal.G) / 2)
                        and near(now.B, (start.B + goal.B) / 2), key .. " " .. tostring(now))
                else
                    assert(near(now, (start + goal) / 2), key .. " " .. tostring(now))
                end
            end
            for _, tween in tweens do
                assert(tween.PlaybackState == Enum.PlaybackState.Playing, tostring(tween.PlaybackState))
            end
        "#).exec()?;
        for _ in 0..6 {
            playback::step(&lua, &ctx, 0.1)?;
        }
        lua.load(r#"
            local L = game:GetService("Lighting")
            assert(L.FogEnd == 100 and L.ExposureCompensation == 1 and L.ColorShift_Bottom == Color3.new(1, 0, 0),
                tostring(L.FogEnd))
            for _, tween in tweens do
                assert(tween.PlaybackState == Enum.PlaybackState.Completed, tostring(tween.PlaybackState))
            end
        "#).exec()?;
    }
    Ok(())
}

#[test]
fn tweens_of_a_received_parts_unsent_properties_start_from_the_value_a_script_reads() -> mlua::Result<()> {
    for complete in [false, true] {
        let (lua, ctx) = received_world(complete);
        lua.load(r#"
            local body = workspace.Crate.Body
            local TS = game:GetService("TweenService")
            reflectance, color, transparency = body.Reflectance, body.Color, body.Transparency
            TS:Create(body, TweenInfo.new(1, Enum.EasingStyle.Linear), {Reflectance = 1, Color = Color3.new(1, 1, 1)}):Play()
            TS:Create(body, TweenInfo.new(1, Enum.EasingStyle.Linear), {Transparency = 1}):Play()
        "#).exec()?;
        playback::step(&lua, &ctx, 0.5)?;
        lua.load(r#"
            local body = workspace.Crate.Body
            local function near(a, b) return math.abs(a - b) <= 1e-3 end
            assert(near(body.Reflectance, (reflectance + 1) / 2), tostring(body.Reflectance))
            assert(near(body.Transparency, (transparency + 1) / 2), tostring(body.Transparency))
            assert(near(body.Color.R, (color.R + 1) / 2) and near(body.Color.B, (color.B + 1) / 2), tostring(body.Color))
        "#).exec()?;
    }
    Ok(())
}

#[test]
fn pivot_bounds_and_mass_of_a_part_still_arriving_use_what_a_script_reads() -> mlua::Result<()> {
    for complete in [false, true] {
        let (lua, _ctx) = received_world(complete);
        lua.load(r#"
            local crate = workspace.Crate
            local body = crate.Body
            local size, cframe = body.Size, body.CFrame
            assert(typeof(size) == "Vector3" and typeof(cframe) == "CFrame")
            local function nearv(a, b) return (a - b).Magnitude <= 1e-4 end
            assert(nearv(body:GetPivot().Position, cframe.Position), tostring(body:GetPivot()))
            assert(nearv(crate:GetPivot().Position, cframe.Position), tostring(crate:GetPivot()))
            local boxFrame, boxSize = crate:GetBoundingBox()
            assert(nearv(boxSize, size) and nearv(boxFrame.Position, cframe.Position), tostring(boxSize))
            assert(nearv(crate:GetExtentsSize(), size), tostring(crate:GetExtentsSize()))
            assert(nearv(crate.WorldPivot.Position, cframe.Position), tostring(crate.WorldPivot))
            -- Plastic's density by the size a script reads, in float32 like Roblox.
            local mass = body:GetMass()
            assert(math.abs(mass - size.X * size.Y * size.Z * 0.7) < 1e-3, tostring(mass))
            assert(body.Mass == mass, tostring(body.Mass))
        "#).exec()?;
        // A received part's material is never made up: a MaterialService override may
        // still apply to whatever material it turns out to have.
        lua.load(format!(r#"
            assert(pcall(function() return workspace.Loose:GetMass() end) == {complete})
        "#)).exec()?;
        // A move still needs the part's real pose: it does not write a made-up one over
        // the pose still to arrive.
        lua.load(format!(r#"
            local crate = workspace.Crate
            local moved = pcall(function() crate:PivotTo(CFrame.new(5, 0, 0)) end)
            assert(moved == {complete}, tostring(moved))
            assert(math.abs(crate.Body.Position.X - (moved and 5 or 0)) < 1e-4, tostring(crate.Body.Position))
        "#)).exec()?;
    }
    Ok(())
}

#[test]
fn raycasts_skip_a_part_still_arriving_without_failing() -> mlua::Result<()> {
    let (lua, _ctx) = received_world(false);
    lua.load(r#"
        local hit = workspace:Raycast(Vector3.new(0, 50, 0), Vector3.new(0, -100, 0))
        assert(hit == nil, hit and hit.Instance:GetFullName())
        local done = Instance.new("Part")
        done.Anchored = true
        done.Size = Vector3.new(4, 1, 4)
        done.Parent = workspace
        hit = workspace:Raycast(Vector3.new(0, 50, 0), Vector3.new(0, -100, 0))
        assert(hit and hit.Instance == done, hit and hit.Instance:GetFullName())
    "#).exec()
}
