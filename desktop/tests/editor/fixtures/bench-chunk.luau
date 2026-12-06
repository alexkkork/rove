-- NAME: a chunk of a typical script, repeated to make the 5,000-line benchmark
local Players_NAME = game:GetService("Players")
local RunService_NAME = game:GetService("RunService")
local player_NAME = Players_NAME.LocalPlayer

local Config_NAME = {
	speed = 16,
	jump = 50,
	enabled = true,
	names = { "alpha", "beta", "gamma" },
}

local function getCharacter_NAME(): Model?
	local character = player_NAME.Character
	if not character then
		character = player_NAME.CharacterAdded:Wait()
	end
	return character
end

local function setSpeed_NAME(value: number)
	local character = getCharacter_NAME()
	local humanoid = character and character:FindFirstChildOfClass("Humanoid")
	if humanoid then
		humanoid.WalkSpeed = math.clamp(value, 0, 100)
		humanoid.JumpPower = Config_NAME.jump
	end
end

local connection_NAME
connection_NAME = RunService_NAME.Heartbeat:Connect(function(dt)
	if not Config_NAME.enabled then
		connection_NAME:Disconnect()
		return
	end
	for index, name in ipairs(Config_NAME.names) do
		local label = string.format("%s %d %.2f", name, index, dt)
		if #label > 200 then
			warn(label)
		end
	end
end)

task.spawn(function()
	local ok, err = pcall(setSpeed_NAME, Config_NAME.speed)
	if not ok then
		warn("could not set speed: " .. tostring(err))
	end
end)

print(`ready: {player_NAME.Name} {#Config_NAME.names}`)
