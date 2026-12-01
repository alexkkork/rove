-- quick local check with tests/fixtures/world_snapshot.json
local passed = {}
local function check(name, condition)
    assert(condition, name)
    table.insert(passed, name)
end

local workspace = game:GetService("Workspace")
local player = game:GetService("Players").LocalPlayer
check("received humanoid", player.Character.Humanoid.Health == 100)

local part = Instance.new("Part")
part.Name = "RustHostProbe"
part.Parent = workspace
check("part defaults", part.Shape == Enum.PartType.Block and part.Material == Enum.Material.Plastic)
part.Size = Vector3.new(2, 3, 4)
check("local mass", math.abs(part:GetMass() - 16.8) < 0.0001)
part.Material = Enum.Material.Metal
check("mass after material change", math.abs(part:GetMass() - 188.4) < 0.0001)
part:ResetPropertyToDefault("Material")
check("property reset", not part:IsPropertyModified("Material") and part.Material == Enum.Material.Plastic)
check("instance selector", #workspace:QueryDescendants("Part#RustHostProbe") == 1)

local handle = InstanceHandle.new(part)
check("instance handle", handle:Get() == part and handle:Wait(0.01) == part)
check("settings singleton", settings() == settings() and settings():IsA("GenericSettings"))
check("stats singleton", Stats() == stats() and stats() == game:GetService("Stats"))

local received
local event = Instance.new("BindableEvent")
local connection = event.Event:Connect(function(...)
    received = table.pack(...)
end)
check("engine types", typeof(part) == "Instance" and typeof(handle) == "InstanceHandle"
    and typeof(event.Event) == "RBXScriptSignal" and typeof(connection) == "RBXScriptConnection")
firesignal(event.Event, 42, nil, "rust")
task.wait()
check("signal tuple", received.n == 3 and received[1] == 42 and received[2] == nil and received[3] == "rust")

local dock = DockWidgetPluginGuiInfo.new(Enum.InitialDockState.Float, true, false, 100, 90, 40, 30)
check("typed values", dock.InitialDockState == Enum.InitialDockState.Float and typeof(CFrame.new()) == "CFrame")

local navFloor = Instance.new("Part")
navFloor.Anchored = true
navFloor.CanCollide = true
navFloor.Size = Vector3.new(60, 2, 60)
navFloor.Position = Vector3.new(200, -1, 0)
navFloor.Parent = workspace

local navWall = Instance.new("Part")
navWall.Anchored = true
navWall.CanCollide = true
navWall.Size = Vector3.new(4, 14, 16)
navWall.Position = Vector3.new(200, 7, 0)
navWall.Parent = workspace

local path = game:GetService("PathfindingService"):CreatePath({
    AgentRadius = 2,
    AgentHeight = 5,
    AgentCanJump = true,
    WaypointSpacing = 4,
})
path:ComputeAsync(Vector3.new(188, 2, 0), Vector3.new(212, 2, 0))
local waypoints = path:GetWaypoints()
local pathOk = path.Status == Enum.PathStatus.Success and #waypoints >= 2
navWall:Destroy()
navFloor:Destroy()
path:Destroy()
check("pathfinding around obstacle", pathOk)

local along = CFrame.lookAlong(Vector3.new(1, 2, 3), Vector3.new(1, 0, 0))
local rotBetween = CFrame.fromRotationBetweenVectors(Vector3.new(1, 0, 0), Vector3.new(0, 1, 0))
local lerpedUdim2 = UDim2.new(0, 0, 0, 0):Lerp(UDim2.new(1, 20, 0.5, 10), 0.5)
check("cframe and value types",
    along.Position == Vector3.new(1, 2, 3)
    and (along.LookVector - Vector3.new(1, 0, 0)).Magnitude < 0.0001
    and ((rotBetween * Vector3.new(1, 0, 0)) - Vector3.new(0, 1, 0)).Magnitude < 0.0001
    and Color3.fromHex("#336699"):ToHex() == "336699"
    and lerpedUdim2 == UDim2.new(0.5, 10, 0.25, 5))

local st = SharedTable.new({ a = 10, b = 20 })
local stCount = 0
local stSum = 0
for k, v in st do
    if k == "a" or k == "b" then
        stCount += 1
        stSum += v
    end
end
check("shared table iteration", #st == 2 and SharedTable.size(st) == 2 and stCount == 2 and stSum == 30)

local httpService = game:GetService("HttpService")
local guid = httpService:GenerateGUID(false)
local starterGui = game:GetService("StarterGui")
starterGui:SetCoreGuiEnabled(Enum.CoreGuiType.Backpack, false)
local backpackDisabled = starterGui:GetCoreGuiEnabled(Enum.CoreGuiType.Backpack) == false
starterGui:SetCoreGuiEnabled(Enum.CoreGuiType.Backpack, true)
local backpackRestored = starterGui:GetCoreGuiEnabled(Enum.CoreGuiType.Backpack) == true
local collectionService = game:GetService("CollectionService")
local tagTarget = Instance.new("Part")
tagTarget.Parent = workspace
collectionService:AddTag(tagTarget, "rove-smoke-tag")
local tagged = collectionService:GetTagged("rove-smoke-tag")
local tagOk = collectionService:HasTag(tagTarget, "rove-smoke-tag")
    and #tagged == 1
    and tagged[1] == tagTarget
tagTarget:Destroy()
check("engine services", #guid == 36 and httpService:UrlEncode("a b") == "a%20b"
    and backpackDisabled and backpackRestored and tagOk)

local tweenService = game:GetService("TweenService")
local quadMid = tweenService:GetValue(0.5, Enum.EasingStyle.Quad, Enum.EasingDirection.InOut)
local tweenFrame = Instance.new("Frame")
tweenFrame.Size = UDim2.new(0, 0, 0, 0)
local tween = tweenService:Create(
    tweenFrame,
    TweenInfo.new(0.01, Enum.EasingStyle.Linear, Enum.EasingDirection.Out),
    { Size = UDim2.new(1, 20, 0.5, 10) }
)
tween:Play()
task.wait(0.025)
local sound = Instance.new("Sound")
local soundIdle = sound.IsPlaying == false
local tweenOk = math.abs(quadMid - 0.5) < 0.0001
    and tweenFrame.Size == UDim2.new(1, 20, 0.5, 10)
    and tween.PlaybackState == Enum.PlaybackState.Completed
tweenFrame:Destroy()
sound:Destroy()
check("tween and sound playback", tweenOk and soundIdle)

setfpscap(144)
local fpsCapped = getfpscap() == 144
setfpscap(0)
local fpsReset = getfpscap() == 0
local lz4Sample = "rove-ram-test-rove-ram-test"
local lz4Ok = lz4decompress(lz4compress(lz4Sample), #lz4Sample) == lz4Sample
local derivedKey = crypt.pbkdf2("rove-secret", "rove-salt", 10, 32, "sha256")
local pbkdf2Ok = #derivedKey == 32
    and derivedKey == crypt.pbkdf2("rove-secret", "rove-salt", 10, 32, "sha256")
local nonExecFuncs = filtergc("function", { IgnoreExecutor = true })
local leakedExec = false
for _, fn in ipairs(nonExecFuncs) do
    if isexecutorclosure(fn) then
        leakedExec = true
        break
    end
end
local line = Drawing.new("Line")
line.Visible = true
local drawCreated = isrenderobj(line)
cleardrawcache()
local drawCleared = not isrenderobj(line)
check("executor and crypto helpers",
    fpsCapped and fpsReset
    and type(isrbxactive()) == "boolean"
    and lz4Ok
    and crypt.hex.encode("Hi") == "4869"
    and pbkdf2Ok
    and type(nonExecFuncs) == "table" and #nonExecFuncs > 0 and not leakedExec
    and drawCreated and drawCleared)

local flyPart = Instance.new("Part")
flyPart.Anchored = false
flyPart.CanCollide = false
flyPart.Size = Vector3.new(2, 2, 2)
flyPart.CFrame = CFrame.new(0, 20, 0)
flyPart.Parent = workspace
local bodyVel = Instance.new("BodyVelocity")
bodyVel.MaxForce = Vector3.new(1e6, 1e6, 1e6)
bodyVel.Velocity = Vector3.new(0, 30, 0)
bodyVel.Parent = flyPart
workspace:StepPhysics(0.1, { flyPart })
local flyOk = flyPart.Position.Y > 22.0

local impulsePart = Instance.new("Part")
impulsePart.Anchored = false
impulsePart.CanCollide = false
impulsePart.Size = Vector3.new(2, 2, 2)
impulsePart.CFrame = CFrame.new(10, 20, 0)
impulsePart.Parent = workspace
impulsePart:ApplyImpulse(Vector3.new(impulsePart:GetMass() * 40, 0, 0))
workspace:StepPhysics(0.05, { impulsePart })
local impulseOk = impulsePart.Position.X > 11.5

local touchTarget = Instance.new("Part")
touchTarget.Parent = workspace
local touchCount = 0
touchTarget.Touched:Connect(function(hit)
    if hit == impulsePart then
        touchCount += 1
    end
end)
firetouchtransmitter(touchTarget, impulsePart, 0)
task.wait()

local myChar = player.Character
local myHrp = myChar.HumanoidRootPart
local savedPivot = myChar:GetPivot()
local otherChar = Instance.new("Model")
otherChar.Name = "TargetCharacter"
local otherHum = Instance.new("Humanoid")
otherHum.Parent = otherChar
local otherHrp = Instance.new("Part")
otherHrp.Name = "HumanoidRootPart"
otherHrp.Anchored = true
otherHrp.Size = Vector3.new(2, 2, 1)
otherHrp.CFrame = CFrame.new(60, 8, -20)
otherHrp.Parent = otherChar
local otherHead = Instance.new("Part")
otherHead.Name = "Head"
otherHead.Anchored = true
otherHead.Size = Vector3.new(1, 1, 1)
otherHead.CFrame = CFrame.new(60, 9.5, -20)
otherHead.Parent = otherChar
otherChar.PrimaryPart = otherHrp
otherChar.Parent = workspace

-- Teleport LocalPlayer to another player's character (.Position = and :PivotTo)
myHrp.Position = otherHrp.Position + Vector3.new(0, 0, 4)
local tpToOtherPosOk = (myHrp.Position - Vector3.new(60, 8, -16)).Magnitude < 0.001
myChar:PivotTo(otherChar:GetPivot() * CFrame.new(0, 0, 6))
local tpToOtherPivotOk = (myHrp.Position - Vector3.new(60, 8, -14)).Magnitude < 0.001

-- Bring another player's character to LocalPlayer
myChar:PivotTo(CFrame.new(12, 5, 10))
otherChar:PivotTo(myHrp.CFrame * CFrame.new(0, 0, -4))
local bringOtherPivotOk = (otherHrp.Position - Vector3.new(12, 5, 6)).Magnitude < 0.001
    and (otherHead.Position - Vector3.new(12, 6.5, 6)).Magnitude < 0.001
otherHrp.Position = myHrp.Position + Vector3.new(3, 0, 0)
local bringOtherPosOk = (otherHrp.Position - Vector3.new(15, 5, 10)).Magnitude < 0.001
myChar:PivotTo(savedPivot)

setsimulationradius(1000, 2000)
local simRadiusOk = getsimulationradius() == 1000

local teleportService = game:GetService("TeleportService")
teleportService:SetTeleportSetting("rove_wave9", "ready")
local tpOpts = Instance.new("TeleportOptions")
tpOpts.ShouldReserveServer = true
tpOpts:SetTeleportData({ mode = "smoke" })
local tpData = tpOpts:GetTeleportData()
local teleportServiceOk = teleportService:GetTeleportSetting("rove_wave9") == "ready"
    and type(tpData) == "table" and tpData.mode == "smoke"
local serverTimeOk = workspace:GetServerTimeNow() > 1700000000

flyPart:Destroy()
impulsePart:Destroy()
touchTarget:Destroy()
otherChar:Destroy()
tpOpts:Destroy()

check("physics, teleport and simradius",
    flyOk and impulseOk and touchCount == 1
    and tpToOtherPosOk and tpToOtherPivotOk and bringOtherPivotOk and bringOtherPosOk
    and simRadiusOk and teleportServiceOk and serverTimeOk)

-- Check 20: Parallel Luau + Actors/CommChannel, saveinstance/GetObjects/FFlags,
-- Terrain voxels + Raycast + physics landing, Camera wallcheck, Tool/Accessory/Resize/BreakJoints,
-- SpringConstraint/RopeConstraint, MarketplaceService/Lighting, and UIPageLayout/UIAspectRatioConstraint
local smokeActor = Instance.new("Actor")
smokeActor.Name = "SmokeActor"
smokeActor.Parent = workspace
local chId, commCh = create_comm_channel()
local commReply = nil
commCh.Event:Connect(function(v)
    commReply = v
end)
-- Roblox (checked): outside an Actor these raise "may only be called from a
-- script that is a descendant of an Actor"; the script stays serial.
local rootPar = not pcall(task.desynchronize) and isparallel() == false
local rootSync = not pcall(task.synchronize) and isparallel() == false
local actorListed = #getactors() >= 1
run_on_actor(smokeActor, [[
    local id = ...
    task.desynchronize()
    local p = isparallel()
    task.synchronize()
    get_comm_channel(id):Fire(p and not isparallel() and "actor-ok" or "bad")
]], chId)
task.wait()
local actorOk = rootPar and rootSync and actorListed and commReply == "actor-ok"
smokeActor:Destroy()

local saveModel = Instance.new("Model")
saveModel.Name = "SmokeSavedModel"
local saveCore = Instance.new("Part")
saveCore.Name = "Core"
saveCore.Anchored = true
saveCore.Size = Vector3.new(4, 2, 6)
saveCore.CFrame = CFrame.new(5, 10, -15)
saveCore.Parent = saveModel
saveModel.PrimaryPart = saveCore
local savedPath = saveinstance(saveModel, { FilePath = "smoke_model.rbxmx", Native = true })
local loadedObjs = game:GetObjects(getcustomasset(savedPath))
local loadedModel = loadedObjs and loadedObjs[1]
local saveOk = savedPath == "smoke_model.rbxmx"
    and loadedModel ~= nil
    and loadedModel.Name == "SmokeSavedModel"
    and loadedModel.PrimaryPart ~= nil
    and (loadedModel.PrimaryPart.Position - Vector3.new(5, 10, -15)).Magnitude < 0.001
if loadedModel then
    loadedModel:Destroy()
end
saveModel:Destroy()
if isfile("smoke_model.rbxmx") then
    delfile("smoke_model.rbxmx")
end
setfflag("RoveWave10Smoke", "true")
local fflagOk = tostring(getfflag("FFlagRoveWave10Smoke")) == "true"

workspace.Terrain:FillBlock(CFrame.new(0, 42, 0), Vector3.new(16, 4, 16), Enum.Material.Grass)
local mats, occs = workspace.Terrain:ReadVoxels(
    Region3.new(Vector3.new(-4, 40, -4), Vector3.new(4, 44, 4)),
    4
)
local terrainRayParams = RaycastParams.new()
terrainRayParams.FilterType = Enum.RaycastFilterType.Exclude
terrainRayParams.FilterDescendantsInstances = { myChar }
local terrainRay = workspace:Raycast(Vector3.new(0, 52, 0), Vector3.new(0, -20, 0), terrainRayParams)
local terrainDrop = Instance.new("Part")
terrainDrop.Anchored = false
terrainDrop.Size = Vector3.new(2, 2, 2)
terrainDrop.CFrame = CFrame.new(0, 46, 0)
terrainDrop.Parent = workspace
workspace:StepPhysics(0.3, { terrainDrop })
local terrainOk = mats.Size == Vector3.new(2, 1, 2)
    and mats[1][1][1] == Enum.Material.Grass
    and occs[1][1][1] > 0
    and terrainRay ~= nil
    and terrainRay.Instance == workspace.Terrain
    and terrainRay.Material == Enum.Material.Grass
    and math.abs(terrainDrop.Position.Y - 45.0) < 0.1
terrainDrop:Destroy()
workspace.Terrain:Clear()

local cam = workspace.CurrentCamera
local savedCamCf = cam.CFrame
cam.CFrame = CFrame.new(0, 80, 0)
local wallPart = Instance.new("Part")
wallPart.Anchored = true
wallPart.Size = Vector3.new(10, 10, 2)
wallPart.CFrame = CFrame.new(0, 80, -10)
wallPart.Parent = workspace
local obscuring = cam:GetPartsObscuringTarget({ Vector3.new(0, 80, -20) }, {})
local ignoredObscuring = cam:GetPartsObscuringTarget({ Vector3.new(0, 80, -20) }, { wallPart })
local wallcheckOk = #obscuring == 1 and obscuring[1] == wallPart and #ignoredObscuring == 0
wallPart:Destroy()
cam.CFrame = savedCamCf

local tool = Instance.new("Tool")
local toolActivated = 0
tool.Activated:Connect(function()
    toolActivated += 1
end)
tool:Activate()
task.wait()

local rigChar = Instance.new("Model")
local rigHum = Instance.new("Humanoid")
rigHum.Parent = rigChar
local rigHead = Instance.new("Part")
rigHead.Name = "Head"
rigHead.Anchored = true
rigHead.Size = Vector3.new(2, 1, 1)
rigHead.CFrame = CFrame.new(30, 10, 0)
rigHead.Parent = rigChar
rigChar.Parent = workspace
local acc = Instance.new("Accessory")
local handlePart = Instance.new("Part")
handlePart.Name = "Handle"
handlePart.Size = Vector3.new(1, 1, 1)
handlePart.Parent = acc
rigHum:AddAccessory(acc)
local accOk = #rigHum:GetAccessories() == 1 and handlePart:FindFirstChild("AccessoryWeld") ~= nil
local resizeOk = rigHead:Resize(Enum.NormalId.Top, 2) and math.abs(rigHead.Size.Y - 3) < 0.001
rigChar:BreakJoints()
local breakOk = handlePart:FindFirstChild("AccessoryWeld") == nil
tool:Destroy()
rigChar:Destroy()

local anchorTop = Instance.new("Part")
anchorTop.Anchored = true
anchorTop.CanCollide = false
anchorTop.CFrame = CFrame.new(-40, 30, 0)
anchorTop.Parent = workspace
local topAtt = Instance.new("Attachment", anchorTop)

local springBob = Instance.new("Part")
springBob.Anchored = false
springBob.CanCollide = false
springBob.Size = Vector3.new(2, 2, 2)
springBob.CFrame = CFrame.new(-40, 20, 0)
springBob.Parent = workspace
local springAtt = Instance.new("Attachment", springBob)
local spring = Instance.new("SpringConstraint")
spring.Attachment0 = topAtt
spring.Attachment1 = springAtt
spring.FreeLength = 4
spring.Stiffness = 2000
spring.Damping = 20
spring.MaxForce = 1e6
spring.Parent = anchorTop

local ropeBob = Instance.new("Part")
ropeBob.Anchored = false
ropeBob.CanCollide = false
ropeBob.Size = Vector3.new(2, 2, 2)
ropeBob.CFrame = CFrame.new(-40, 18, 0)
ropeBob.Parent = workspace
local ropeAtt = Instance.new("Attachment", ropeBob)
local rope = Instance.new("RopeConstraint")
rope.Attachment0 = topAtt
rope.Attachment1 = ropeAtt
rope.Length = 6
rope.Parent = anchorTop

workspace:StepPhysics(0.1, { springBob, ropeBob })
local constraintsOk = springBob.Position.Y > 21.0
    and (ropeBob.Position - anchorTop.Position).Magnitude <= 6.1
anchorTop:Destroy()
springBob:Destroy()
ropeBob:Destroy()

local mps = game:GetService("MarketplaceService")
local prodInfo = mps:GetProductInfo(1818)
local mpsOk = type(prodInfo) == "table" and prodInfo.AssetId == 1818

local lighting = game:GetService("Lighting")
lighting:SetMinutesAfterMidnight(720)
local sunDir = lighting:GetSunDirection()
local lightingOk = math.abs(lighting.ClockTime - 12) < 0.01
    and math.abs(sunDir.Magnitude - 1) < 0.01

local screenGui = Instance.new("ScreenGui")
screenGui.Parent = game:GetService("CoreGui")
local pageHost = Instance.new("Frame")
pageHost.Size = UDim2.fromOffset(200, 100)
pageHost.Parent = screenGui
local aspect = Instance.new("UIAspectRatioConstraint")
aspect.AspectRatio = 1.5
aspect.Parent = pageHost
local pageLayout = Instance.new("UIPageLayout")
pageLayout.Parent = pageHost
local page1 = Instance.new("Frame")
page1.Name = "Page1"
page1.Size = UDim2.fromScale(1, 1)
page1.Parent = pageHost
local page2 = Instance.new("Frame")
page2.Name = "Page2"
page2.Size = UDim2.fromScale(1, 1)
page2.Parent = pageHost
local initialPage = pageLayout.CurrentPage
pageLayout:Next()
local nextPage = pageLayout.CurrentPage
local hostSize = pageHost.AbsoluteSize
local uiOk = initialPage == page1
    and nextPage == page2
    and math.abs(hostSize.X / hostSize.Y - 1.5) < 0.02
screenGui:Destroy()

check("actors, saveinstance, terrain, camera, constraints and ui",
    actorOk and saveOk and fflagOk and terrainOk and wallcheckOk
    and toolActivated == 1 and accOk and resizeOk and breakOk
    and constraintsOk and mpsOk and lightingOk and uiOk)

part:Destroy()
event:Destroy()
return { passed = #passed, checks = passed }
