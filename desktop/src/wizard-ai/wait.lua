-- Rove AI's wait_for: the in-game half. The app prepends NONCE and ARGS_JSON
-- and the explorer's helpers (paths, resolve, emit, encode), and runs this in
-- each client it waits on. It watches the conditions it is given (signals
-- where Roblox has them, light polling where it doesn't), and answers once:
-- when they are met (any or all), when the time is up, or when the app asks
-- it to stop (Stop in the chat). Every connection is disconnected before it
-- answers. It reads the game and changes nothing.
--
-- Conditions (one table each, "kind" plus fields):
--   player_joined  player (name, display name or user id): in the server
--   player_left    player: not in the server (or left while watching)
--   instance_exists / instance_gone  path
--   property       path, property, op (== != > < >= <= contains), value
--   chat_message   from?, contains?, matches? (a Lua pattern)
--   gui_text       contains: text the player can see on screen
--   character      the local player has a living character
--   luau           expression (true when it returns a truthy value),
--                  checked every every_seconds (min 1)
local SPEC = HttpService:JSONDecode(ARGS_JSON)
local TextChatService = game:GetService("TextChatService")
local me = Players.LocalPlayer
local env = (typeof(getgenv) == "function" and getgenv()) or _G
env.__rove_ai_waits = env.__rove_ai_waits or {}
local registry = env.__rove_ai_waits
registry[NONCE] = "running"

local started = os.clock()
local deadline = started + math.max(1, tonumber(SPEC.timeout) or 60)
local matchAll = SPEC.match == "all"
local conns = {}
local conditions = {}

local function since()
	return math.floor((os.clock() - started) * 10 + 0.5) / 10
end

local function connect(signal, fn)
	local ok, c = pcall(signal.Connect, signal, fn)
	if ok and c then
		table.insert(conns, c)
	end
	return ok
end

local function show(v)
	local t = typeof(v)
	if t == "Instance" then
		return pathOf(v)
	elseif t == "number" then
		return tostring(math.floor(v * 1000 + 0.5) / 1000)
	elseif t == "Vector3" then
		return string.format("%g, %g, %g", v.X, v.Y, v.Z)
	elseif t == "EnumItem" then
		return v.Name
	end
	return tostring(v)
end

local function lower(s)
	return string.lower(tostring(s or ""))
end

-- A player by name, display name or user id.
local function matchesPlayer(p, who)
	if not p then
		return false
	end
	local id = tonumber(who)
	if id and p.UserId == id then
		return true
	end
	return lower(p.Name) == lower(who) or lower(p.DisplayName) == lower(who)
end

local function findPlayer(who)
	for _, p in Players:GetPlayers() do
		if matchesPlayer(p, who) then
			return p
		end
	end
	return nil
end

-- A GuiObject is seen when it and everything above it is Visible and its
-- ScreenGui is Enabled.
local function shown(gui)
	local node = gui
	for _ = 1, 40 do
		if not node then
			return false
		end
		if node:IsA("GuiObject") then
			if not node.Visible then
				return false
			end
		elseif node:IsA("LayerCollector") then
			return node.Enabled
		else
			return true
		end
		node = node.Parent
	end
	return false
end

local function screenHas(needle)
	local pg = me and me:FindFirstChildOfClass("PlayerGui")
	if not pg then
		return nil
	end
	for _, g in pg:GetDescendants() do
		if g:IsA("TextLabel") or g:IsA("TextButton") or g:IsA("TextBox") then
			local ok, text = pcall(function()
				return g.Text
			end)
			if ok and type(text) == "string" and string.find(string.lower(text), needle, 1, true) and shown(g) then
				return text
			end
		end
	end
	return nil
end

local function compare(actual, op, wanted)
	local a, w = tonumber(actual), tonumber(wanted)
	if typeof(actual) == "number" and w then
		a = actual
	end
	if op == "==" then
		if a and w then
			return a == w
		end
		return show(actual) == tostring(wanted)
	elseif op == "!=" or op == "~=" then
		if a and w then
			return a ~= w
		end
		return show(actual) ~= tostring(wanted)
	elseif op == "contains" then
		return string.find(string.lower(show(actual)), string.lower(tostring(wanted)), 1, true) ~= nil
	end
	if not (a and w) then
		return false
	end
	if op == ">" then
		return a > w
	elseif op == "<" then
		return a < w
	elseif op == ">=" then
		return a >= w
	elseif op == "<=" then
		return a <= w
	end
	return false
end

-- ---------- one watcher per condition ----------
-- Each has test() -> met, detail (the current truth) and may latch (an event
-- that happened stays met). poll is how often test() runs (signals also run it).

local function watcher(c, index)
	local w = { index = index, kind = c.kind, met = false, detail = "not yet", poll = 0.5, latched = false }
	local kind = c.kind
	if kind == "player_joined" then
		w.test = function()
			local p = findPlayer(c.player)
			if p then
				return true, p.Name .. " is in the server"
			end
			return false, tostring(c.player) .. " is not in the server"
		end
		connect(Players.PlayerAdded, function(p)
			if matchesPlayer(p, c.player) then
				w.latched, w.met, w.detail, w.at = true, true, p.Name .. " joined", since()
			end
		end)
		w.poll = 2
	elseif kind == "player_left" then
		w.test = function()
			if findPlayer(c.player) then
				return false, tostring(c.player) .. " is still in the server"
			end
			return true, tostring(c.player) .. " is not in the server"
		end
		connect(Players.PlayerRemoving, function(p)
			if matchesPlayer(p, c.player) then
				w.latched, w.met, w.detail, w.at = true, true, p.Name .. " left", since()
			end
		end)
		w.poll = 2
	elseif kind == "instance_exists" or kind == "instance_gone" then
		w.test = function()
			local ok, node = pcall(resolve, c.path)
			if kind == "instance_exists" then
				return ok, ok and ("it exists: " .. pathOf(node)) or tostring(node)
			end
			return not ok, ok and "it is still there" or "it is gone"
		end
	elseif kind == "property" then
		local op = c.op or "=="
		w.test = function()
			local ok, node = pcall(resolve, c.path)
			if not ok then
				return false, tostring(node)
			end
			local got, value = pcall(function()
				return node[c.property]
			end)
			if not got then
				return false, "can't read " .. tostring(c.property) .. ": " .. tostring(value)
			end
			if c.value == nil then
				return true, c.property .. " is " .. show(value)
			end
			return compare(value, op, c.value), c.property .. " is " .. show(value)
		end
		-- the property's own signal runs the test at once
		local ok, node = pcall(resolve, c.path)
		if ok then
			pcall(function()
				connect(node:GetPropertyChangedSignal(c.property), function()
					w.next = 0
				end)
			end)
		end
	elseif kind == "chat_message" then
		local who, needle, pattern = c.from, c.contains and lower(c.contains), c.matches
		local function seen(from, text)
			if w.latched or type(text) ~= "string" then
				return
			end
			if who and not (matchesPlayer(from, who) or (type(from) == "string" and lower(from) == lower(who))) then
				return
			end
			if needle and not string.find(string.lower(text), needle, 1, true) then
				return
			end
			if pattern then
				local ok, hit = pcall(string.match, text, pattern)
				if not (ok and hit) then
					return
				end
			end
			local name = typeof(from) == "Instance" and from.Name or tostring(from)
			w.latched, w.met, w.detail, w.at = true, true, name .. " said “" .. string.sub(text, 1, 200) .. "”", since()
		end
		connect(TextChatService.MessageReceived, function(m)
			local source = m.TextSource
			local player = source and Players:GetPlayerByUserId(source.UserId)
			seen(player or (source and source.Name) or "?", m.Text)
		end)
		local chat = game:GetService("ReplicatedStorage"):FindFirstChild("DefaultChatSystemChatEvents")
		local done = chat and chat:FindFirstChild("OnMessageDoneFiltering")
		if done then
			connect(done.OnClientEvent, function(data)
				if type(data) == "table" then
					seen(Players:FindFirstChild(tostring(data.FromSpeaker)) or data.FromSpeaker, data.Message)
				end
			end)
		end
		w.test = function()
			return false, "no matching message yet"
		end
		w.poll = 1e9
	elseif kind == "gui_text" then
		local needle = lower(c.contains)
		w.test = function()
			local text = screenHas(needle)
			if text then
				return true, "on screen: " .. string.sub(text, 1, 120)
			end
			return false, "not on screen"
		end
		w.poll = 1
	elseif kind == "character" then
		w.test = function()
			local char = me and me.Character
			local hum = char and char:FindFirstChildOfClass("Humanoid")
			if hum and hum.Health > 0 and char:FindFirstChild("HumanoidRootPart") then
				return true, "the character is there"
			end
			return false, char and "the character is dead or has no Humanoid" or "no character"
		end
		if me then
			connect(me.CharacterAdded, function()
				w.next = 0
			end)
		end
	elseif kind == "luau" then
		local source = tostring(c.expression or "")
		local fn = loadstring("return " .. source)
		if not fn then
			fn = loadstring(source)
		end
		if not fn then
			local _, why = loadstring("return " .. source)
			w.error = "the expression doesn't compile: " .. tostring(why)
		end
		local failures = 0
		w.test = function()
			if not fn then
				return false, w.error
			end
			local ok, value = pcall(fn)
			if not ok then
				failures += 1
				return false, "error: " .. tostring(value)
			end
			return value ~= nil and value ~= false, "returned " .. show(value)
		end
		w.poll = math.max(1, tonumber(c.every_seconds) or 2)
	else
		w.error = "unknown condition " .. tostring(kind)
		w.test = function()
			return false, w.error
		end
		w.poll = 1e9
	end
	w.next = 0
	return w
end

for i, c in SPEC.conditions or {} do
	conditions[i] = watcher(c, i)
end

local function finish(outcome)
	for _, c in conns do
		pcall(function()
			c:Disconnect()
		end)
	end
	registry[NONCE] = nil
	local rows = {}
	for _, w in conditions do
		rows[#rows + 1] = { index = w.index, kind = w.kind, met = w.met, detail = w.detail, at = w.at, error = w.error }
	end
	emit(encode({ outcome = outcome, waited = since(), place_id = game.PlaceId, job_id = game.JobId, conditions = rows }))
end

for _, w in conditions do
	if w.error then
		return finish("bad_condition")
	end
end

local function evaluate(force)
	local now = os.clock()
	local any, all = false, true
	for _, w in conditions do
		if not w.latched and (force or now >= w.next) then
			w.next = now + w.poll
			local ok, met, detail = pcall(w.test)
			if not ok then
				met, detail = false, "error: " .. tostring(met)
			end
			if met and not w.met then
				w.at = since()
			end
			w.met, w.detail = met == true, detail
		end
		any = any or w.met
		all = all and w.met
	end
	return matchAll and all or (not matchAll and any)
end

if evaluate(true) then
	return finish("met")
end
-- Signals mark latched conditions themselves; polling covers the rest.
while true do
	task.wait(0.25)
	if registry[NONCE] == "stop" then
		evaluate(true)
		return finish("cancelled")
	end
	if evaluate(false) then
		return finish("met")
	end
	if os.clock() >= deadline then
		evaluate(true)
		return finish("timeout")
	end
end
