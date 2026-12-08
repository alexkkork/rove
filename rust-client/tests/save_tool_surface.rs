#![cfg(feature = "rust-host")]
//! What a place-saving script (UniversalSynSaveInstance and the like) needs from the engine,
//! checked through the same path an executed script takes.
//!
//! Such a script reads every property Roblox's API lists, on every instance, and treats the
//! answers as a real client's: a property that reads on one instance reads on all of them,
//! each value has the type the API declares, the two names of an asset address agree, and
//! the names a place file stores properties by are readable through `gethiddenproperty`.

use headless_luau::runtime_owner::{successful, Runtime};
use serde_json::{json, Value};
use std::time::{Duration, Instant};

fn hex(text: &str) -> String {
    text.bytes().map(|byte| format!("{byte:02x}")).collect()
}

/// A small received world: every instance is server-owned and arrived complete, holding
/// only the properties a server sends, which leaves out whatever has its class default.
fn world() -> Value {
    let node = |id: &str, class: &str, name: &str, parent: Value, properties: Value| {
        json!({
            "id": id, "class_name": class, "name": name, "parent": parent,
            "properties": properties, "server_owned": true, "received_creation_complete": true,
        })
    };
    let content = |address: &str| json!({"$content": {"source_type": 1, "uri_hex": hex(address)}});
    json!({
        "version": 1, "sequence": 1,
        "services": {"Workspace": "ws", "Players": "players"},
        "local_player": "player",
        "nodes": [
            node("game", "DataModel", "Game", Value::Null, json!({})),
            node("ws", "Workspace", "Workspace", json!("game"), json!({"Gravity": 196.2})),
            node("players", "Players", "Players", json!("game"), json!({"LocalPlayer": {"$ref": "player"}})),
            node("player", "Player", "Tester", json!("players"), json!({"UserId": 12})),
            // Servers send an unset Content as null; neither name of the pair may read nil.
            node("nullicon", "ImageLabel", "NullIcon", json!("ws"), json!({"ImageContent": null})),
            // An address that is not valid UTF-8, as either name.
            node("bytetex", "Decal", "ByteTexture", json!("ws"), json!({"Texture": {"$bytes_hex": "eea6d4"}})),
            node("bytecontent", "Decal", "ByteContent", json!("ws"), json!({"TextureContent": {"$content": {"source_type": 1, "uri_hex": "eea6d4"}}})),
            node("halfnull", "ImageLabel", "HalfNull", json!("ws"), json!({"Image": "rbxassetid://3", "ImageContent": null})),
            // Two parts of one class: the second was sent a property the first has at its default.
            node("plain", "Part", "Plain", json!("ws"), json!({
                "Anchored": true, "size": {"$vector3": [4.0, 1.0, 2.0]},
            })),
            node("studded", "Part", "Studded", json!("ws"), json!({
                "Anchored": false, "size": {"$vector3": [2.0, 2.0, 2.0]},
                "Color3uint8": {"$color3": [1.0, 0.0, 0.0]},
                "Material": {"$enum": {"type": "Material", "name": "Neon", "value": 288}},
                "CollisionGroupReplicate": "Vehicles",
            })),
            // Asset addresses sent under one of their two names only.
            node("label", "ImageLabel", "Label", json!("ws"), json!({"ImageContent": content("rbxassetid://11")})),
            node("sound", "Sound", "Sound", json!("ws"), json!({"AudioContent": content("rbxassetid://22")})),
            node("old_sound", "Sound", "OldSound", json!("ws"), json!({"SoundId": "rbxassetid://33"})),
            node("mesh", "MeshPart", "Mesh", json!("ws"), json!({"MeshContent": "rbxassetid://44"})),
            // Both names sent, the same asset spelled two ways.
            node("emitter", "ParticleEmitter", "Emitter", json!("ws"), json!({
                "Texture": "http://www.roblox.com/asset/?id=77",
                "TextureContent": content("rbxassetid://77"),
            })),
            // Sent as plain numbers, with no schema saying they are an enum and a flag.
            node("numbered", "Part", "Numbered", json!("ws"), json!({"Material": 288, "CastShadow": 0})),
            // A child named like a property of its parent.
            node("wind", "Folder", "Wind", json!("ws"), json!({})),
            node("model", "Model", "Model", json!("ws"), json!({})),
            // An instance of a class that cannot be created, and singleton settings objects.
            node("terrain", "Terrain", "Terrain", json!("ws"), json!({})),
            // CharacterMesh keeps its asset ids as numbers.
            node("charmesh", "CharacterMesh", "CharacterMesh", json!("ws"), json!({"MeshId": 123, "BaseTextureId": 0})),
            node("charmesh2", "CharacterMesh", "CharacterMesh2", json!("ws"), json!({"MeshId": 0, "MeshContent": content("rbxassetid://456")})),
            // A package link sent only its Content form.
            node("package", "PackageLink", "PackageLink", json!("ws"), json!({"PackageContentSerialize": content("rbxassetid://789")})),
            node("chatwin", "ChatWindowConfiguration", "ChatWindowConfiguration", json!("game"), json!({})),
        ],
    })
}

/// Runs `source` as an executed script and returns the list of failed checks it reports.
fn failures(source: &str) -> Vec<String> {
    let mut runtime = Runtime::new(world(), 64).unwrap();
    let prelude = r#"
        local failed = {}
        local function check(name, f)
            local ok, result = pcall(f)
            if not ok then
                table.insert(failed, name .. ": " .. tostring(result))
            elseif result ~= true then
                table.insert(failed, name .. ": got " .. tostring(result))
            end
        end
    "#;
    let response = runtime
        .call(json!({
            "op": "execute",
            "source": format!("{prelude}\n{source}\nreturn failed"),
            "timeout_ms": 500,
            "resume_across_frames": true,
        }))
        .unwrap();
    successful(&response).unwrap();
    let job = response["job_id"].as_u64().unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let result = runtime.status(job).unwrap();
        if result["completed"] == true {
            successful(&result).unwrap();
            return match &result["values"][0] {
                Value::Object(rows) => rows.values().map(|row| row.to_string()).collect(),
                Value::Array(rows) => rows.iter().map(|row| row.to_string()).collect(),
                _ => Vec::new(),
            };
        }
        assert!(Instant::now() < deadline, "script did not complete: {result}");
        successful(&runtime.poll().unwrap()).unwrap();
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn assert_passes(source: &str) {
    let failed = failures(source);
    assert!(failed.is_empty(), "failed checks:\n{}", failed.join("\n"));
}

#[test]
fn globals_and_services_a_save_script_starts_with() {
    assert_passes(
        r#"
        local Http = game:GetService("HttpService")
        -- Roblox's version, which the script uses to fetch the matching API dump.
        check("version()", function() return string.match(version(), "^%d+%.%d+%.%d+%.%d+$") ~= nil end)
        check("PlaceVersion", function() return type(game.PlaceVersion) == "number" end)

        -- JSONEncode never fails over a value JSON has no form for.
        check("JSONEncode function", function()
            local decoded = Http:JSONDecode(Http:JSONEncode({ keep = 1, drop = function() end }))
            return decoded.keep == 1 and decoded.drop == nil
        end)
        check("JSONEncode mixed table", function() return Http:JSONEncode({ 1, 2, named = 3 }) == "[1,2]" end)
        check("JSONEncode plain values unchanged", function()
            return Http:JSONEncode({ ok = true, values = { 1, 2 } }) == '{"ok":true,"values":[1,2]}'
        end)

        -- Roblox's own date format tokens, in both English locales.
        local stamp = DateTime.fromUnixTimestamp(1700000000)
        check("date en-gb", function() return stamp:FormatUniversalTime("LL LTS", "en-gb") == "14 November 2023 22:13:20" end)
        check("date en-us", function() return stamp:FormatUniversalTime("LL LTS", "en-us") == "November 14, 2023 10:13:20 PM" end)
        check("date tokens", function() return stamp:FormatUniversalTime("YYYY-MM-DD HH:mm:ss", "en-us") == "2023-11-14 22:13:20" end)
        check("date escape", function() return stamp:FormatUniversalTime("[YYYY] YY ddd", "en-us") == "YYYY 23 Tue" end)

        -- EncodingService and the compression helpers, on more than a quarter megabyte.
        local Encoding = game:GetService("EncodingService")
        local big = string.rep("0123456789abcdef", 40000)
        check("Base64 round trip", function()
            local encoded = Encoding:Base64Encode(buffer.fromstring("\1\0\0\0\1"))
            return buffer.tostring(encoded) == "AQAAAAE=" and buffer.tostring(Encoding:Base64Decode(encoded)) == "\1\0\0\0\1"
        end)
        check("CompressBuffer", function()
            local packed = Encoding:CompressBuffer(buffer.fromstring(big), Enum.CompressionAlgorithm.Zstd, 9)
            return string.sub(buffer.tostring(packed), 1, 4) == "\40\181\47\253"
                and Encoding:GetDecompressedBufferSize(packed, Enum.CompressionAlgorithm.Zstd) == #big
                and buffer.tostring(Encoding:DecompressBuffer(packed, Enum.CompressionAlgorithm.Zstd)) == big
        end)
        check("zstdcompress with a level", function()
            local packed = zstdcompress(big, 9)
            return #packed < #big / 10 and zstddecompress(packed) == big
        end)
        check("appendfile in pieces", function()
            writefile("pieces.bin", "")
            for _ = 1, 64 do appendfile("pieces.bin", "\0\1\2\255") end
            local same = readfile("pieces.bin") == string.rep("\0\1\2\255", 64)
            delfile("pieces.bin")
            return same
        end)

        -- A method the engine does not implement is still there to be passed to pcall.
        check("unimplemented method", function()
            local service = game:GetService("AssetService")
            -- (GetGamePlacesAsync, used here before, is implemented since c6f7198a.)
            local method = service.SavePlaceAsync
            return type(method) == "function" and not pcall(method, service)
        end)
        check("no such member still fails", function()
            return not pcall(function() return workspace.NotAMemberOfAnything end)
        end)
        check("saveinstance runs UniversalSynSaveInstance, the built-in writer stays reachable", function()
            return type(synsaveinstance) == "function" and saveinstance ~= synsaveinstance
                and type(saveinstance(workspace.Plain, { ReturnString = true })) == "string"
        end)
        check("chat flag is an enum", function()
            return typeof(game:GetService("TextChatService").PlatformIntegratedChat) == "EnumItem"
        end)
    "#,
    );
}

#[test]
fn reflection_service_describes_classes_and_properties() {
    assert_passes(
        r#"
        local Reflection = game:GetService("ReflectionService")
        local all = SecurityCapabilities.new(unpack(Enum.SecurityCapability:GetEnumItems()))
        local filter = { Security = all, ExcludeDisplay = true, ExcludeInherited = true }
        check("SecurityCapabilities", function()
            local some = SecurityCapabilities.new(Enum.SecurityCapability.Basic, Enum.SecurityCapability.Audio)
            return typeof(some) == "SecurityCapabilities"
                and some:Contains(Enum.SecurityCapability.Basic)
                and not some:Contains(Enum.SecurityCapability.Network)
                and some:Add(Enum.SecurityCapability.Network):Contains(Enum.SecurityCapability.Network)
                and some:Remove(Enum.SecurityCapability.Audio) == SecurityCapabilities.new(Enum.SecurityCapability.Basic)
                and all:Contains(some)
        end)
        check("GetClass", function()
            local part = Reflection:GetClass("Part", filter)
            return part.Name == "Part" and part.Serialized == true and part.Superclass == "FormFactorPart"
                and part.Permits.New ~= nil and part.Permits.GetService == nil
        end)
        check("GetClass service", function()
            local permits = Reflection:GetClass("Workspace", filter).Permits
            return permits.GetService ~= nil and permits.New == nil
        end)
        check("GetClass unknown", function() return Reflection:GetClass("NotAClass", filter) == nil end)
        check("GetClasses", function() return #Reflection:GetClasses(filter) > 900 end)
        check("GetClasses IsA", function()
            local parts = Reflection:GetClasses({ IsA = "BasePart" })
            return #parts > 10 and #parts < 60
        end)
        local function named(list, name)
            for _, row in list do if row.Name == name then return row end end
        end
        check("own properties", function()
            local own = Reflection:GetPropertiesOfClass("MeshPart", filter)
            local content, anchored = named(own, "MeshContent"), named(own, "Anchored")
            return content.Type.EngineType == "Content" and content.Serialized == true and content.Owner == "MeshPart"
                and anchored == nil
        end)
        check("inherited properties and engine type names", function()
            local every = Reflection:GetPropertiesOfClass("MeshPart", { ExcludeDisplay = true })
            local frame, material, anchored = named(every, "CFrame"), named(every, "Material"), named(every, "Anchored")
            return frame.Type.EngineType == "CoordinateFrame" and frame.Owner == "BasePart"
                and material.Type.EngineType == "Enum" and material.Type.EnumType == "Material"
                and anchored.Type.EngineType == "bool" and next(anchored.Permits) ~= nil
        end)
        check("object reference type", function()
            local primary = named(Reflection:GetPropertiesOfClass("Model", filter), "PrimaryPart")
            return primary.Type.EngineType == "RefType" and primary.Type.InstanceType == "BasePart"
        end)
        check("a property scripts cannot read has no permits", function()
            local hidden = named(Reflection:GetPropertiesOfClass("Instance", filter), "AttributesSerialize")
            return hidden.Serialized == true and next(hidden.Permits) == nil
        end)
        check("unknown class has no properties", function() return Reflection:GetPropertiesOfClass("NotAClass", filter) == nil end)
    "#,
    );
}

#[test]
fn a_property_reads_on_every_instance_of_its_class_with_its_declared_type() {
    assert_passes(
        r#"
        local plain, studded = workspace.Plain, workspace.Studded
        -- Left out by the server because it has the class default: it reads as that default.
        check("omitted property is the default", function()
            return studded.Material == Enum.Material.Neon and plain.Material == Enum.Material.Plastic
                and typeof(plain.TopSurface) == "EnumItem" and plain.TopSurface == studded.TopSurface
        end)
        check("omitted number, colour and reference", function()
            return type(plain.Reflectance) == "number" and typeof(plain.Color) == "Color3"
                and plain.CustomPhysicalProperties == nil and typeof(plain.PivotOffset) == "CFrame"
        end)
        check("received numbers have their declared type", function()
            local part = workspace.Numbered
            return typeof(part.Material) == "EnumItem" and part.Material == Enum.Material.Neon
                and part.CastShadow == false
        end)
        check("collision group id without definitions", function()
            return plain.CollisionGroupId == 0 and type(studded.CollisionGroupId) == "number"
        end)
        check("every saved property reads on instances with no default anywhere", function()
            local terrain = workspace.Terrain
            local chat = game:FindFirstChild("ChatWindowConfiguration")
            return type(terrain.Anchored) == "boolean" and type(terrain.Reflectance) == "number"
                and typeof(terrain.TopSurface) == "EnumItem" and typeof(terrain.Velocity) == "Vector3"
                and typeof(chat.BackgroundColor3) == "Color3" and typeof(chat.TextColor3) == "Color3"
        end)
        check("never-replicated property", function()
            return plain.SourceAssetId == -1 and game.SourceAssetId == -1
        end)

        -- The two names of an asset address agree, whichever one was sent.
        local label, sound, old = workspace.Label, workspace.Sound, workspace.OldSound
        check("address sent as Content", function()
            return label.Image == "rbxassetid://11" and typeof(label.ImageContent) == "Content"
                and label.ImageContent.Uri == "rbxassetid://11"
        end)
        check("sound address through its Content name", function()
            return sound.SoundId == "rbxassetid://22" and sound.AudioContent.Uri == "rbxassetid://22"
        end)
        check("address sent as text", function()
            return old.SoundId == "rbxassetid://33" and old.AudioContent.Uri == "rbxassetid://33"
        end)
        check("Content held as text is still a Content", function()
            local mesh = workspace.Mesh
            return typeof(mesh.MeshContent) == "Content" and mesh.MeshContent.Uri == "rbxassetid://44"
                and mesh.MeshId == "rbxassetid://44"
        end)
        check("numeric asset ids agree with their Content values", function()
            local mesh = workspace.CharacterMesh
            return mesh.MeshId == 123 and mesh.MeshContent.Uri == "rbxassetid://123"
                and mesh.BaseTextureId == 0 and (mesh.BaseTextureContent.Uri or "") == ""
                and workspace.CharacterMesh2.MeshId == 456
                and gethiddenproperty(workspace.PackageLink, "PackageIdSerialize") == "rbxassetid://789"
        end)
        check("both names sent: written the same way", function()
            local emitter = workspace.Emitter
            return emitter.Texture == "rbxassetid://77" and emitter.TextureContent.Uri == "rbxassetid://77"
        end)
        check("a non-empty default reads the same under both names", function()
            local fresh = Instance.new("ParticleEmitter")
            return fresh.Texture ~= "" and fresh.TextureContent.Uri == fresh.Texture
        end)
        check("no address at all", function()
            local fresh = Instance.new("ImageLabel")
            return fresh.Image == "" and typeof(fresh.ImageContent) == "Content"
        end)
        check("setting one name changes the other", function()
            label.Image = "rbxassetid://55"
            local first = label.ImageContent.Uri == "rbxassetid://55"
            label.ImageContent = Content.fromUri("rbxassetid://66")
            local second = label.Image == "rbxassetid://66"
            label.Image = ""
            return first and second and label.Image == "" and (label.ImageContent.Uri or "") == ""
        end)

        -- A property is found before a child of the same name; an object reference is not.
        check("child named like a property", function()
            local ok, value = pcall(function() return workspace.Wind end)
            return workspace:FindFirstChild("Wind") ~= nil and (not ok or typeof(value) ~= "Instance")
        end)
        check("ordinary children still resolve", function()
            return workspace.Plain == plain and workspace.Model.ClassName == "Model"
        end)
    "#,
    );
}

#[test]
fn stored_names_read_through_gethiddenproperty() {
    assert_passes(
        r#"
        local plain, studded = workspace.Plain, workspace.Studded
        check("size", function()
            return gethiddenproperty(plain, "size") == plain.Size and gethiddenproperty(studded, "size") == Vector3.new(2, 2, 2)
        end)
        check("Color3uint8", function()
            return gethiddenproperty(studded, "Color3uint8") == studded.Color and gethiddenproperty(plain, "Color3uint8") == plain.Color
        end)
        check("stored names on an instance made here", function()
            local part = Instance.new("Part")
            part.Size = Vector3.new(3, 4, 5); part.Color = Color3.new(1, 0.5, 0.25); part.Shape = Enum.PartType.Ball
            return gethiddenproperty(part, "size") == Vector3.new(3, 4, 5)
                and gethiddenproperty(part, "Color3uint8") == part.Color
                and gethiddenproperty(part, "shape") == Enum.PartType.Ball
        end)
        check("attributes in the stored form", function()
            local holder = Instance.new("Folder")
            local none = gethiddenproperty(holder, "AttributesSerialize") == ""
            holder:SetAttribute("test", "test")
            return none and gethiddenproperty(holder, "AttributesSerialize") == "\1\0\0\0\4\0\0\0test\2\4\0\0\0test"
        end)
        check("tags in the stored form", function()
            local holder = Instance.new("Folder")
            holder:AddTag("one")
            return gethiddenproperty(holder, "Tags") == "one"
        end)
        check("pivot only once set", function()
            local model = Instance.new("Model")
            local unset = gethiddenproperty(model, "WorldPivotData") == nil
            model.WorldPivot = CFrame.new(1, 2, 3)
            return unset and gethiddenproperty(model, "WorldPivotData") == CFrame.new(1, 2, 3)
        end)
        check("received instance: defaults for what was not sent", function()
            return gethiddenproperty(workspace.Model, "NeedsPivotMigration") == false
                and gethiddenproperty(workspace.Model, "ScaleFactor") == 1
                and gethiddenproperty(workspace.Model, "ModelMeshData") == ""
                and gethiddenproperty(plain, "SerializedOverrides") == ""
                and gethiddenproperty(plain, "SourceAssetId") == -1
                and gethiddenproperty(plain, "DefinesCapabilities") == false
        end)
        check("stored enums of abstract classes", function()
            return typeof(gethiddenproperty(workspace.Label, "Sink")) == "EnumItem"
                and typeof(gethiddenproperty(workspace.Mesh, "FluidFidelityInternal")) == "EnumItem"
                and typeof(gethiddenproperty(plain, "formFactorRaw")) == "EnumItem"
        end)
        check("a destroyed instance stays readable", function()
            local part = Instance.new("Part")
            part:SetAttribute("kept", true)
            part:Destroy()
            return gethiddenproperty(part, "AttributesSerialize") ~= nil
                and type(gethiddenproperty(part, "DefinesCapabilities")) == "boolean"
                and typeof(gethiddenproperty(part, "size")) == "Vector3"
        end)
        check("Capabilities has its default", function()
            return typeof(plain.Capabilities) == "SecurityCapabilities"
                and typeof(gethiddenproperty(plain, "Capabilities")) == "SecurityCapabilities"
        end)
        check("the checks a save script runs first", function()
            local desc = Instance.new("HumanoidDescription")
            desc:SetEmotes({ Hello = { 3576686446 } })
            local stored = desc:GetEmotes()
            return type(gethiddenproperty(game, "ForceR15")) == "boolean"
                and type(gethiddenproperty(desc, "EmotesDataInternal")) == "string"
                and stored.Hello[1] == 3576686446
                and typeof(gethiddenproperty(workspace, "StreamOutBehavior")) == "EnumItem"
        end)
        check("a property that does not exist still fails", function()
            return not pcall(gethiddenproperty, plain, "NotAProperty")
        end)
        check("a stored-only name stays out of reach of an ordinary read", function()
            return not pcall(function() return plain.AttributesSerialize end)
                and not pcall(function() return plain.SerializedOverrides end)
        end)
    "#,
    );
}

#[test]
fn a_wait_inside_a_coroutine_resumed_by_script_code_comes_back() {
    // A save script hands slow calls to a worker thread, yields, and is resumed by that
    // worker with `coroutine.resume`; from then on it runs inside the worker. Its next
    // wait must still wake it. The same holds for any `coroutine.wrap` body that waits.
    assert_passes(
        r#"
        check("coroutine.wrap body that waits", function()
            local finished, leaked = false, nil
            leaked = coroutine.wrap(function()
                local waited = task.wait(0.02)
                finished = type(waited) == "number"
            end)()
            task.wait(0.2)
            return finished and leaked == nil
        end)
        check("coroutine.resume reports an ordinary yield", function()
            local finished = false
            local thread = coroutine.create(function() task.wait(); wait(); finished = true end)
            local results = table.pack(coroutine.resume(thread))
            local suspended = coroutine.status(thread) == "suspended"
            task.wait(0.3)
            return results.n == 1 and results[1] == true and suspended and finished
        end)
        check("worker hand-off, then waits", function()
            local me = coroutine.running()
            task.spawn(function()
                task.wait()
                while coroutine.status(me) ~= "suspended" do task.wait() end
                coroutine.resume(me, "answer")
            end)
            local answer = coroutine.yield()
            local first = task.wait()
            local ok = pcall(task.wait)
            return answer == "answer" and type(first) == "number" and ok
        end)
    "#,
    );
}

/// Text and asset properties never hold nil, so a save script can measure every value it
/// reads: Roblox refuses nil, booleans and tables there and keeps the old value, and turns a
/// number into its text. (MM2 assigns a vote icon `Image = nil`; storing it broke saves.)
#[test]
fn text_and_asset_properties_refuse_values_roblox_refuses() {
    assert_passes(
        r#"
        local img = Instance.new("ImageLabel")
        img.Image = "rbxassetid://1"
        for _, bad in { nil, true, {}, function() end } do
            check("Image = " .. typeof(bad), function()
                local ok, message = pcall(function() img.Image = bad end)
                return not ok and string.find(message, "ContentId expected, got " .. typeof(bad), 1, true) ~= nil
            end)
            check("Image kept after " .. typeof(bad), function() return img.Image == "rbxassetid://1" end)
            check("hidden Image kept after " .. typeof(bad), function() return gethiddenproperty(img, "Image") == "rbxassetid://1" end)
        end
        check("ImageContent = nil", function()
            local ok, message = pcall(function() img.ImageContent = nil end)
            return not ok and string.find(message, "Content expected, got nil", 1, true) ~= nil
        end)
        check("Image = number becomes text", function()
            img.Image = 12345
            return img.Image == "12345" and type(gethiddenproperty(img, "Image")) == "string"
        end)
        check("Name = nil", function()
            local part = Instance.new("Part"); part.Name = "Keep"
            return not pcall(function() part.Name = nil end) and part.Name == "Keep"
        end)
        check("Name = number", function()
            local part = Instance.new("Part"); part.Name = 7
            return part.Name == "7"
        end)
        img.Image = "rbxassetid://1"
        for label, bad in { enum = Enum.Material.Plastic, vector = Vector3.one, instance = workspace } do
            check("Image = " .. label, function()
                return not pcall(function() img.Image = bad end) and img.Image == "rbxassetid://1"
            end)
        end
        check("ImageContent = number", function()
            return not pcall(function() img.ImageContent = 8 end) and img.Image == "rbxassetid://1"
        end)
        check("sethiddenproperty Image nil", function()
            return not pcall(sethiddenproperty, img, "Image", nil) and gethiddenproperty(img, "Image") == "rbxassetid://1"
        end)
        check("Content values still assign", function()
            img.ImageContent = Content.fromUri("rbxassetid://9")
            return img.Image == "rbxassetid://9"
        end)
        "#,
    );
}

/// A null a server sent for one name of an asset address reads as no address, and never
/// hides the address the other name holds (MM2's map-vote icons broke saves this way).
#[test]
fn a_null_asset_address_reads_as_empty_not_nil() {
    assert_passes(
        r#"
        local function reads(inst, key, want)
            check(inst.Name .. "." .. key, function()
                local value = inst[key]
                local shown = typeof(value) == "Content" and (value.Uri or "") or value
                return shown == want or ("got " .. typeof(value) .. " " .. tostring(shown))
            end)
            check("hidden " .. inst.Name .. "." .. key, function()
                local value = gethiddenproperty(inst, key)
                local shown = typeof(value) == "Content" and (value.Uri or "") or value
                return shown == want or ("got " .. typeof(value) .. " " .. tostring(shown))
            end)
        end
        reads(workspace.NullIcon, "Image", "")
        reads(workspace.NullIcon, "ImageContent", "")
        reads(workspace.HalfNull, "Image", "rbxassetid://3")
        reads(workspace.HalfNull, "ImageContent", "rbxassetid://3")
        "#,
    );
}

/// Studio refuses a file whose two address names differ, so an address that is not valid
/// UTF-8 (a player-entered id in Brookhaven) must read as the same bytes through both.
#[test]
fn an_address_that_is_not_text_reads_the_same_through_both_names() {
    assert_passes(
        r#"
        for _, name in { "ByteTexture", "ByteContent" } do
            local decal = workspace[name]
            check(name .. " Texture", function()
                return decal.Texture == "\xee\xa6\xd4" or ("got " .. typeof(decal.Texture))
            end)
            check(name .. " TextureContent", function()
                local c = decal.TextureContent
                return typeof(c) == "Content" and c.Uri == "\xee\xa6\xd4" or ("got " .. typeof(c))
            end)
            check(name .. " hidden pair", function()
                local t, c = gethiddenproperty(decal, "Texture"), gethiddenproperty(decal, "TextureContent")
                return t == "\xee\xa6\xd4" and typeof(c) == "Content" and c.Uri == t
            end)
        end
        "#,
    );
}
