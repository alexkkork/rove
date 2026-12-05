-- Rove AI's character skills. The app prepends three locals (NONCE, ACTION,
-- ARGS_JSON) and runs this in one client through the normal execute path.
-- The character moves the way a player's does: the Humanoid walks
-- (MoveTo, along a PathfindingService path when there is one), jumps and
-- sits, and Rove's physics sends the motion and the touches to the server,
-- which decides what happens (a Seat seats the character when it is
-- touched). Nothing is teleported unless the action says so.
--   sit      seat path, or the nearest free Seat/VehicleSeat: walk to it and
--            sit when the server seats the character
--   stand    leave the seat (Humanoid.Jump), or stand up from Sit
--   jump     one jump
--   walk_to  a position {x,y,z} or a part path
--   touch    walk into a part so the character touches it
-- The answer is one JSON value, printed in chunks tagged with NONCE.
local HttpService = game:GetService("HttpService")
local Players = game:GetService("Players")
local PathfindingService = game:GetService("PathfindingService")
local ARGS = HttpService:JSONDecode(ARGS_JSON)
local me = Players.LocalPlayer

local function emit(value)
	local text = HttpService:JSONEncode(value)
	local size, n, pos = 3000, #text, 1
	local chunks = {}
	repeat
		local stop = math.min(n, pos + size - 1)
		while stop < n and stop > pos do
			local b = string.byte(text, stop + 1)
			if b >= 0x80 and b < 0xC0 then
				stop -= 1
			else
				break
			end
		end
		chunks[#chunks + 1] = string.sub(text, pos, stop)
		pos = stop + 1
	until pos > n
	for k, c in chunks do
		print(string.format("[rove-ai %s %d/%d] %s|", NONCE, k, #chunks, c))
	end
end

local function fail(message)
	emit({ error = message })
end

-- Workspace.Map["Spawn Point"].Seat, game.Workspace.X, workspace.X
local function resolve(path)
	if type(path) ~= "string" or path == "" then
		return nil
	end
	local parts = {}
	local i, n = 1, #path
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
		if node == game and (name == "workspace" or name == "Workspace") then
			node = workspace
		else
			local nextNode = node:FindFirstChild(name)
			if not nextNode and node == game then
				local ok, service = pcall(game.GetService, game, name)
				nextNode = ok and service or nil
			end
			if not nextNode then
				return nil
			end
			node = nextNode
		end
	end
	return node
end

local function vec(v)
	return { math.floor(v.X * 100 + 0.5) / 100, math.floor(v.Y * 100 + 0.5) / 100, math.floor(v.Z * 100 + 0.5) / 100 }
end

local function character()
	local char = me and me.Character
	local hum = char and char:FindFirstChildOfClass("Humanoid")
	local root = hum and (hum.RootPart or char:FindFirstChild("HumanoidRootPart"))
	if not (char and hum and root) then
		return nil
	end
	if hum.Health <= 0 then
		return nil
	end
	return char, hum, root
end

local function state(hum, root)
	return {
		position = vec(root.Position),
		state = hum:GetState().Name,
		seat = hum.SeatPart and hum.SeatPart:GetFullName() or nil,
		sit = hum.Sit,
	}
end

-- Walk to `goal` (a Vector3), along a computed path when there is one,
-- jumping where the path says to. Stops early when `done()` is true.
local function walk(hum, root, goal, timeout, done, part)
	local deadline = os.clock() + timeout
	local waypoints
	local ok, path = pcall(function()
		local p = PathfindingService:CreatePath({ AgentCanJump = true })
		p:ComputeAsync(root.Position, goal)
		return p
	end)
	if ok and path and path.Status == Enum.PathStatus.Success then
		waypoints = path:GetWaypoints()
	end
	local how = waypoints and #waypoints > 1 and "path" or "straight"
	if not waypoints or #waypoints < 2 then
		waypoints = { { Position = goal, Action = Enum.PathWaypointAction.Walk } }
	end
	for index, point in waypoints do
		if index == 1 and #waypoints > 1 then
			continue
		end
		if done and done() then
			break
		end
		if point.Action == Enum.PathWaypointAction.Jump then
			hum.Jump = true
		end
		local target = point.Position
		if index == #waypoints then
			target = goal
		end
		if part and index == #waypoints then
			hum:MoveTo(target, part)
		else
			hum:MoveTo(target)
		end
		local reached = false
		local conn = hum.MoveToFinished:Connect(function(r)
			reached = true
		end)
		while not reached and os.clock() < deadline do
			if done and done() then
				break
			end
			local flat = Vector3.new(target.X - root.Position.X, 0, target.Z - root.Position.Z)
			if flat.Magnitude < 1.5 then
				break
			end
			task.wait(0.1)
		end
		conn:Disconnect()
		if os.clock() >= deadline then
			break
		end
	end
	return how
end

local function nearestSeat(root)
	local best, bestDistance = nil, ARGS.max_distance or 400
	for _, d in workspace:GetDescendants() do
		if (d:IsA("Seat") or d:IsA("VehicleSeat")) and not d.Disabled and d.Occupant == nil then
			local distance = (d.Position - root.Position).Magnitude
			if distance < bestDistance then
				best, bestDistance = d, distance
			end
		end
	end
	return best
end

local char, hum, root = character()
if not char then
	return fail("This client has no living character to move.")
end
local before = state(hum, root)
local timeout = math.clamp(tonumber(ARGS.timeout_seconds) or 20, 1, 60)

if ACTION == "jump" then
	local states = {}
	local conn = hum.StateChanged:Connect(function(_, new)
		table.insert(states, new.Name)
	end)
	hum.Jump = true
	task.wait(1.2)
	conn:Disconnect()
	return emit({ action = "jump", before = before, after = state(hum, root), states = states })
elseif ACTION == "stand" then
	if not hum.SeatPart and not hum.Sit then
		return emit({ action = "stand", before = before, after = before, note = "The character was not sitting." })
	end
	hum.Jump = true
	local deadline = os.clock() + 4
	while (hum.SeatPart or hum.Sit) and os.clock() < deadline do
		task.wait(0.1)
	end
	if hum.SeatPart or hum.Sit then
		hum.Sit = false
		task.wait(1)
	end
	return emit({ action = "stand", before = before, after = state(hum, root), stood = not hum.SeatPart })
elseif ACTION == "walk_to" then
	local goal, part
	if ARGS.path then
		part = resolve(ARGS.path)
		if not part or not part:IsA("BasePart") then
			return fail("There is no part at " .. tostring(ARGS.path) .. ".")
		end
		goal = part.Position
	elseif type(ARGS.position) == "table" and #ARGS.position == 3 then
		goal = Vector3.new(ARGS.position[1], ARGS.position[2], ARGS.position[3])
	else
		return fail("walk_to needs a position {x, y, z} or a part path.")
	end
	if hum.SeatPart then
		hum.Jump = true
		task.wait(0.5)
	end
	local how = walk(hum, root, goal, timeout, nil, part)
	local left = Vector3.new(goal.X - root.Position.X, 0, goal.Z - root.Position.Z).Magnitude
	return emit({ action = "walk_to", how = how, goal = vec(goal), before = before, after = state(hum, root), distance_left = math.floor(left * 10) / 10, arrived = left < 3 })
elseif ACTION == "touch" then
	local part = resolve(ARGS.path)
	if not part or not part:IsA("BasePart") then
		return fail("There is no part at " .. tostring(ARGS.path) .. ".")
	end
	if not part.CanTouch then
		return fail(part:GetFullName() .. " has CanTouch off, so touching it does nothing.")
	end
	local touched = false
	local conns = {}
	for _, p in char:GetDescendants() do
		if p:IsA("BasePart") then
			table.insert(conns, p.Touched:Connect(function(other)
				if other == part then
					touched = true
				end
			end))
		end
	end
	local how = walk(hum, root, part.Position, timeout, function()
		return touched
	end, part)
	local deadline = os.clock() + 1.5
	while not touched and os.clock() < deadline do
		task.wait(0.1)
	end
	for _, c in conns do
		c:Disconnect()
	end
	local inside = false
	local ok, hits = pcall(function()
		return workspace:GetPartsInPart(part)
	end)
	if ok then
		for _, h in hits do
			if h:IsDescendantOf(char) then
				inside = true
			end
		end
	end
	return emit({ action = "touch", part = part:GetFullName(), how = how, touched = touched or inside, before = before, after = state(hum, root) })
elseif ACTION == "sit" then
	local seat
	if ARGS.path then
		seat = resolve(ARGS.path)
		if not seat or not (seat:IsA("Seat") or seat:IsA("VehicleSeat")) then
			return fail("There is no Seat or VehicleSeat at " .. tostring(ARGS.path) .. ".")
		end
	else
		seat = nearestSeat(root)
		if not seat then
			return fail("There is no free seat within " .. tostring(ARGS.max_distance or 400) .. " studs. find_instances with class_name Seat or VehicleSeat lists them.")
		end
	end
	if seat.Disabled then
		return fail(seat:GetFullName() .. " is disabled; no one can sit in it.")
	end
	if seat.Occupant and seat.Occupant ~= hum then
		return fail(seat:GetFullName() .. " is taken by " .. seat.Occupant.Parent.Name .. ".")
	end
	if hum.SeatPart == seat then
		return emit({ action = "sit", seat = seat:GetFullName(), seated = true, before = before, after = before, note = "Already sitting there." })
	end
	if hum.SeatPart then
		hum.Jump = true
		task.wait(0.6)
	end
	local function seated()
		return hum.SeatPart == seat
	end
	local how = walk(hum, root, seat.Position, timeout, seated, seat)
	-- Walking into a seat's side doesn't always land on it: hop onto it,
	-- as a player would.
	local deadline = os.clock() + 2
	while not seated() and os.clock() < deadline do
		if (seat.Position - root.Position).Magnitude < 8 then
			hum.Jump = true
			hum:MoveTo(seat.Position, seat)
		end
		task.wait(0.3)
	end
	if not seated() and ARGS.place == true then
		root.CFrame = seat.CFrame * CFrame.new(0, 2.5, 0)
		local wait = os.clock() + 3
		while not seated() and os.clock() < wait do
			task.wait(0.1)
		end
		how = how .. "+placed"
	end
	return emit({
		action = "sit",
		seat = seat:GetFullName(),
		seat_class = seat.ClassName,
		how = how,
		seated = seated(),
		occupant = seat.Occupant and seat.Occupant.Parent and seat.Occupant.Parent.Name or nil,
		before = before,
		after = state(hum, root),
	})
end
fail("Unknown action " .. tostring(ACTION) .. ".")
