-- A load test bot (loadtest.rs). Rove prepends RUN, SLOT and CONFIG_JSON and
-- runs this in the bot's client through the normal execute path. The bot
-- plays like a player would: the Humanoid walks and jumps, chat goes through
-- the game's chat, remotes go through FireServer/InvokeServer. Every 5 s it
-- prints one tagged line (taken out of the console by the client manager)
-- with what it saw: players in the server, remote calls it made, chat lines,
-- the game's own server clock if one was named, and teleports.
local HttpService = game:GetService("HttpService")
local Players = game:GetService("Players")
local CFG = HttpService:JSONDecode(CONFIG_JSON)
local MARK = "@@rove-api@@ lt:" .. RUN .. " "
local me = Players.LocalPlayer
local env = (getgenv and getgenv()) or _G
env.LOADTEST = { run = RUN, bot = SLOT, bots = CFG.bots, seed = CFG.seed }

local rng = Random.new((CFG.seed or 1) * 7919 + SLOT * 104729)
local fired, failed = {}, {}
local chatSent, chatFailed, errors, teleports = 0, 0, 0, 0
local invokeN, invokeSum, invokeMax = 0, 0, 0

local function send(kind, data)
	data.k = kind
	print(MARK .. HttpService:JSONEncode(data))
end

local function warnOnce(key, text)
	if not failed["!" .. key] then
		failed["!" .. key] = true
		warn("[load test] " .. text)
	end
end

-- Workspace.Map["Spawn Point"], game.ReplicatedStorage.X, workspace.X
local function resolve(path)
	if type(path) ~= "string" or path == "" then
		return nil
	end
	local parts, i, n = {}, 1, #path
	while i <= n do
		local c = string.sub(path, i, i)
		if c == "." then
			i += 1
		elseif c == "[" then
			local q = string.sub(path, i + 1, i + 1)
			local close = string.find(path, q .. "]", i + 2, true)
			if not close then
				return nil
			end
			table.insert(parts, string.sub(path, i + 2, close - 1))
			i = close + 2
		else
			local stop = i
			while stop <= n and not string.find(string.sub(path, stop, stop), "[%.%[]") do
				stop += 1
			end
			table.insert(parts, string.sub(path, i, stop - 1))
			i = stop
		end
	end
	local node = game
	for k, name in parts do
		if k == 1 and (name == "game" or name == "Game") then
			continue
		end
		local nextNode
		if node == game then
			if name == "workspace" or name == "Workspace" then
				nextNode = workspace
			else
				local ok, service = pcall(game.GetService, game, name)
				nextNode = ok and service or game:FindFirstChild(name)
			end
		else
			nextNode = node:FindFirstChild(name) or node:WaitForChild(name, 5)
		end
		if not nextNode then
			return nil
		end
		node = nextNode
	end
	return node
end

local function character()
	local char = me.Character or me.CharacterAdded:Wait()
	local hum = char:FindFirstChildOfClass("Humanoid") or char:WaitForChild("Humanoid", 10)
	local root = char:FindFirstChild("HumanoidRootPart") or char:WaitForChild("HumanoidRootPart", 10)
	return char, hum, root
end

me.OnTeleport:Connect(function(state)
	teleports += 1
	send("e", { ev = "teleport", st = tostring(state) })
end)

-- The game's own server clock, if the creator named one: a value (or an
-- attribute, "Path@Name") the server updates. Its update rate is the
-- server's real rate as clients receive it.
local clockUpdates, clockStart, clockLast = 0, nil, nil
if type(CFG.server_clock) == "string" and CFG.server_clock ~= "" then
	task.spawn(function()
		local path, attr = string.match(CFG.server_clock, "^(.-)@([%w_]+)$")
		local target = resolve(path or CFG.server_clock)
		if not target then
			warnOnce("clock", "server clock " .. CFG.server_clock .. " was not found")
			return
		end
		local function read()
			local v
			if attr then
				v = target:GetAttribute(attr)
			else
				v = target.Value
			end
			return type(v) == "number" and v or nil
		end
		local signal = attr and target:GetAttributeChangedSignal(attr) or target.Changed
		signal:Connect(function()
			clockUpdates += 1
			local v = read()
			if v then
				clockStart = clockStart or { v, os.clock() }
				clockLast = { v, os.clock() }
			end
		end)
	end)
end

-- Telemetry, every 5 s.
task.spawn(function()
	local lastClock = 0
	while true do
		task.wait(5)
		local data = { p = #Players:GetPlayers(), c = chatSent, cf = chatFailed, e = errors, tp = teleports }
		if next(fired) then
			local f = {}
			for path, count in fired do
				f[path] = count
			end
			data.f = f
			table.clear(fired)
		end
		local ff = {}
		for path, count in failed do
			if string.sub(path, 1, 1) ~= "!" then
				ff[path] = count
			end
		end
		if next(ff) then
			data.ff = ff
			for path in ff do
				failed[path] = nil
			end
		end
		if invokeN > 0 then
			data.iv = { invokeN, math.floor(invokeSum * 1000), math.floor(invokeMax * 1000) }
			invokeN, invokeSum, invokeMax = 0, 0, 0
		end
		if CFG.server_clock then
			data.cu = clockUpdates - lastClock
			lastClock = clockUpdates
			if clockStart and clockLast and clockLast[2] > clockStart[2] then
				data.cr = (clockLast[1] - clockStart[1]) / (clockLast[2] - clockStart[2])
			end
		end
		chatSent, chatFailed = 0, 0
		send("t", data)
	end
end)

local behaviour = CFG.behaviour or { kind = "idle" }

local function wander(radius, jumpChance)
	local origin
	while true do
		local ok, err = pcall(function()
			local _, hum, root = character()
			if not hum or not root or hum.Health <= 0 then
				task.wait(1)
				return
			end
			origin = origin or root.Position
			local angle = rng:NextNumber(0, math.pi * 2)
			local dist = rng:NextNumber(radius * 0.2, radius)
			local goal = origin + Vector3.new(math.cos(angle) * dist, 0, math.sin(angle) * dist)
			local done = false
			local conn = hum.MoveToFinished:Connect(function()
				done = true
			end)
			hum:MoveTo(goal)
			local deadline = os.clock() + 8
			while not done and os.clock() < deadline do
				if rng:NextNumber() < jumpChance / 4 then
					hum.Jump = true
				end
				task.wait(0.25)
			end
			conn:Disconnect()
			if rng:NextNumber() < jumpChance then
				hum.Jump = true
			end
			task.wait(rng:NextNumber(0.5, 3))
		end)
		if not ok then
			errors += 1
			warnOnce("wander", "wander: " .. tostring(err))
			task.wait(2)
		end
	end
end

-- A safe, fixed list: nothing a creator's own game would filter or mind.
local LINES = {
	"hi", "hello", "gg", "nice game", "where do i go", "this is fun", "lol", "ok",
	"brb", "back", "anyone here?", "cool map", "how do i play", "wow", "good luck",
	"lets go", "nice", "thanks", "see you", "test test",
}

local function chatOnce(text)
	local TextChatService = game:GetService("TextChatService")
	local ok, err = pcall(function()
		if TextChatService.ChatVersion == Enum.ChatVersion.TextChatService then
			local folder = TextChatService:FindFirstChild("TextChannels") or TextChatService:WaitForChild("TextChannels", 5)
			local channel = folder and (folder:FindFirstChild("RBXGeneral") or folder:FindFirstChildOfClass("TextChannel"))
			if not channel then
				error("no chat channel", 0)
			end
			channel:SendAsync(text)
		else
			local events = game:GetService("ReplicatedStorage"):FindFirstChild("DefaultChatSystemChatEvents")
			local say = events and events:FindFirstChild("SayMessageRequest")
			if not say then
				error("no chat", 0)
			end
			say:FireServer(text, "All")
		end
	end)
	if ok then
		chatSent += 1
	else
		chatFailed += 1
		warnOnce("chat", "chat: " .. tostring(err))
	end
end

local function chatty(every, alsoWander)
	if alsoWander then
		task.spawn(wander, 30, 0.2)
	end
	task.wait(rng:NextNumber(2, every))
	while true do
		chatOnce(LINES[rng:NextInteger(1, #LINES)])
		task.wait(every * rng:NextNumber(0.7, 1.3))
	end
end

local function stress(list, perSecond)
	local calls = {}
	for _, r in list do
		local argsFn = function() end
		if type(r.args) == "string" and string.find(r.args, "%S") then
			local fn, err = loadstring("return " .. r.args)
			if not fn then
				errors += 1
				warn("[load test] arguments for " .. r.path .. " don't parse: " .. tostring(err))
				continue
			end
			argsFn = fn
		end
		table.insert(calls, { path = r.path, kind = r.kind, args = argsFn })
	end
	if #calls == 0 then
		return
	end
	local inFlight = 0
	local gap = 1 / math.max(perSecond, 0.01)
	task.wait(rng:NextNumber(0, gap))
	local index = rng:NextInteger(1, #calls)
	while true do
		local call = calls[index]
		index = index % #calls + 1
		local remote = call.remote
		if remote == nil then
			remote = resolve(call.path) or false
			call.remote = remote
			if not remote then
				warnOnce("missing:" .. call.path, call.path .. " was not found")
			end
		end
		if remote then
			local okArgs, packed = pcall(function()
				return table.pack(call.args())
			end)
			if not okArgs then
				failed[call.path] = (failed[call.path] or 0) + 1
				warnOnce("args:" .. call.path, "arguments for " .. call.path .. ": " .. tostring(packed))
			elseif remote:IsA("RemoteFunction") then
				if inFlight < 4 then
					inFlight += 1
					task.spawn(function()
						local t0 = os.clock()
						local ok, err = pcall(remote.InvokeServer, remote, table.unpack(packed, 1, packed.n))
						local dt = os.clock() - t0
						inFlight -= 1
						if ok then
							fired[call.path] = (fired[call.path] or 0) + 1
							invokeN += 1
							invokeSum += dt
							invokeMax = math.max(invokeMax, dt)
						else
							failed[call.path] = (failed[call.path] or 0) + 1
							warnOnce("invoke:" .. call.path, call.path .. ": " .. tostring(err))
						end
					end)
				end
			elseif remote:IsA("RemoteEvent") or remote:IsA("UnreliableRemoteEvent") then
				local ok, err = pcall(remote.FireServer, remote, table.unpack(packed, 1, packed.n))
				if ok then
					fired[call.path] = (fired[call.path] or 0) + 1
				else
					failed[call.path] = (failed[call.path] or 0) + 1
					warnOnce("fire:" .. call.path, call.path .. ": " .. tostring(err))
				end
			else
				warnOnce("class:" .. call.path, call.path .. " is a " .. remote.ClassName .. ", not a remote")
				call.remote = false
			end
		end
		task.wait(gap)
	end
end

send("e", { ev = "ready" })
task.spawn(function()
	if behaviour.kind == "wander" then
		wander(behaviour.radius or 40, behaviour.jump_chance or 0.3)
	elseif behaviour.kind == "chatty" then
		chatty(behaviour.every_seconds or 45, behaviour.wander == true)
	elseif behaviour.kind == "stress" then
		stress(behaviour.remotes or {}, behaviour.per_second or 1)
	end
end)
