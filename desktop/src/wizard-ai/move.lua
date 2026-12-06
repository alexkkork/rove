-- Rove AI's character skills. The app prepends three locals (NONCE, ACTION,
-- ARGS_JSON) and the explorer's helpers (paths, resolve, emit), and runs this
-- in one client through the normal execute path.
-- The character moves the way a player's does: the Humanoid walks
-- (MoveTo, along a PathfindingService path when there is one), jumps and
-- sits, and Rove's physics sends the motion and the touches to the server,
-- which decides what happens (a Seat seats the character when it is
-- touched). Prompts and click detectors are used the way a player uses them:
-- walk into range, then press (the same request a player's key or click
-- sends). Nothing is teleported unless the action says so.
--   sit       seat path, or the nearest free Seat/VehicleSeat: walk to it and
--             sit when the server seats the character
--   stand     leave the seat (Humanoid.Jump), or stand up from Sit
--   jump      one jump
--   walk_to   a position {x,y,z} or a part/model path
--   touch     walk into a part so the character touches it
--   observe   what is around the character: prompts, clickables, seats,
--             touch zones, NPCs, players, text in the world and on screen
--   interact  use a ProximityPrompt or ClickDetector as a player does
-- The answer is one JSON value, printed in chunks tagged with NONCE.
local PathfindingService = game:GetService("PathfindingService")
local ARGS = HttpService:JSONDecode(ARGS_JSON)
local me = Players.LocalPlayer

local function answer(value)
	emit(encode(value))
end

local function refuse(message)
	answer({ error = message })
end

-- resolve() raises with a helpful message (similar names, #n for repeats).
local function find(path)
	local ok, node = pcall(resolve, path)
	if ok then
		return node
	end
	return nil, tostring(node)
end

local function showValue(v)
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

local function round(n)
	return math.floor(n * 10 + 0.5) / 10
end

local function vec(v)
	return { round(v.X), round(v.Y), round(v.Z) }
end

local function character()
	local char = me and me.Character
	local hum = char and char:FindFirstChildOfClass("Humanoid")
	local root = hum and (char:FindFirstChild("HumanoidRootPart") or hum.RootPart)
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
		seat = hum.SeatPart and pathOf(hum.SeatPart) or nil,
		sit = hum.Sit or nil,
		health = hum.Health < hum.MaxHealth and round(hum.Health) or nil,
	}
end

-- A part to stand next to for anything: a part, a model (its pivot), an
-- attachment, or something inside one (a prompt, a detector, a GUI).
local function placeOf(inst)
	local node = inst
	for _ = 1, 6 do
		if not node or node == workspace or node == game then
			return nil
		end
		if node:IsA("BasePart") then
			return node.Position, node
		elseif node:IsA("Model") then
			local ok, pivot = pcall(node.GetPivot, node)
			if ok then
				return pivot.Position, node.PrimaryPart or node:FindFirstChildWhichIsA("BasePart", true)
			end
		elseif node:IsA("Attachment") then
			return node.WorldPosition, node.Parent
		elseif node:IsA("BillboardGui") or node:IsA("SurfaceGui") then
			local adornee = node.Adornee
			if adornee then
				node = adornee
				continue
			end
		end
		node = node.Parent
	end
	return nil
end

local function flat(a, b)
	return Vector3.new(a.X - b.X, 0, a.Z - b.Z).Magnitude
end

-- What is right in front of the character (for "stuck" answers).
local function blocker(char, root, goal)
	local dir = Vector3.new(goal.X - root.Position.X, 0, goal.Z - root.Position.Z)
	if dir.Magnitude < 0.1 then
		return nil
	end
	local params = RaycastParams.new()
	params.FilterType = Enum.RaycastFilterType.Exclude
	params.FilterDescendantsInstances = { char }
	pcall(function()
		params.RespectCanCollide = true
	end)
	local ok, hit = pcall(function()
		return workspace:Raycast(root.Position, dir.Unit * 4, params)
	end)
	if ok and hit and hit.Instance then
		return pathOf(hit.Instance)
	end
	return nil
end

-- A path from the character to goal. Some engines refuse a start inside the
-- character's own body or a goal inside the target part (FailStartNotEmpty /
-- FailFinishNotEmpty), so this also tries starts just beside the body and a
-- goal just in front of the part, and takes the first path found.
local lastPathStatus = nil
local function computePath(root, goal, part)
	local toward = Vector3.new(goal.X - root.Position.X, 0, goal.Z - root.Position.Z)
	local dir = toward.Magnitude > 0.1 and toward.Unit or Vector3.new(0, 0, 1)
	local side = Vector3.new(-dir.Z, 0, dir.X)
	local up = Vector3.new(0, 4, 0)
	local starts = { root.Position, root.Position + up, root.Position + dir * 2.5, root.Position + side * 2.5 + up, root.Position - side * 2.5 + up, root.Position - dir * 2.5 + up }
	local goals = { goal }
	if part then
		local reach = math.min(math.max(part.Size.X, part.Size.Z) / 2 + 2, 12)
		goals[2] = Vector3.new(goal.X, root.Position.Y, goal.Z) - dir * reach
	end
	for _, g in goals do
		for _, from in starts do
			local ok, path = pcall(function()
				local p = PathfindingService:CreatePath({ AgentCanJump = true, AgentRadius = 2, AgentHeight = 5 })
				p:ComputeAsync(from, g)
				return p
			end)
			if ok and path then
				local status = path.Status
				lastPathStatus = status.Name
				if status == Enum.PathStatus.Success then
					local points = path:GetWaypoints()
					if #points > 1 then
						return points
					end
				elseif status ~= Enum.PathStatus.FailStartNotEmpty and status ~= Enum.PathStatus.FailFinishNotEmpty then
					return nil
				end
			end
		end
	end
	return nil
end

-- Walk to `goal` (a Vector3) along a computed path when there is one,
-- jumping where the path says to. A player who walks into something jumps,
-- and tries another way: so does this (a jump when the character stops
-- moving, then a fresh path from where it is). Stops early when `done()`.
-- Returns how it went: "path" or "straight", and whether it got stuck.
local function walk(char, hum, root, goal, timeout, done, part, near)
	local deadline = os.clock() + timeout
	near = near or 1.5
	local how, stuckAt = nil, nil
	for attempt = 1, 3 do
		local waypoints = computePath(root, goal, part)
		local thisHow = waypoints and #waypoints > 1 and "path" or "straight"
		how = how and (how .. "+" .. thisHow) or thisHow
		if not waypoints or #waypoints < 2 then
			waypoints = { { Position = goal, Action = Enum.PathWaypointAction.Walk } }
		end
		stuckAt = nil
		for index, point in waypoints do
			if index == 1 and #waypoints > 1 then
				continue
			end
			if done and done() then
				return how, nil
			end
			if point.Action == Enum.PathWaypointAction.Jump then
				hum.Jump = true
			end
			local last = index == #waypoints
			local target = last and goal or point.Position
			local issued = 0
			local lastPos, lastMove, jumps = root.Position, os.clock(), 0
			while os.clock() < deadline do
				if done and done() then
					return how, nil
				end
				if flat(target, root.Position) < (last and near or 2) then
					break
				end
				-- MoveTo gives up after 8 s in Roblox: renew it. The target is a
				-- world position (renewed, so a moving part is followed too);
				-- MoveTo(point, part) reads the point in the part's space.
				if os.clock() - issued > 6 then
					if part and last and part.Parent then
						target = part.Position
						goal = target
					end
					hum:MoveTo(target)
					issued = os.clock()
				end
				task.wait(0.1)
				if (root.Position - lastPos).Magnitude > 0.4 then
					lastPos, lastMove = root.Position, os.clock()
				elseif os.clock() - lastMove > 0.8 then
					if jumps < 2 then
						hum.Jump = true
						jumps += 1
						lastMove = os.clock()
					else
						stuckAt = root.Position
						break
					end
				end
			end
			if stuckAt or os.clock() >= deadline then
				break
			end
		end
		if not stuckAt or os.clock() >= deadline then
			break
		end
		-- stuck: try a fresh path from here
	end
	if stuckAt then
		return how, blocker(char, root, goal) or "something in the way"
	end
	return how, nil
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

-- ---------- what is on screen and in the world ----------

-- A GuiObject is seen when it and every GuiObject above it are Visible and
-- its ScreenGui (or BillboardGui/SurfaceGui) is Enabled.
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

local function textOf(gui)
	local ok, text = pcall(function()
		return gui.Text
	end)
	if not ok or type(text) ~= "string" then
		return nil
	end
	text = string.gsub(string.gsub(text, "<[^>]+>", ""), "%s+", " ")
	text = string.gsub(string.gsub(text, "^ ", ""), " $", "")
	if text == "" then
		return nil
	end
	return #text > 100 and (string.sub(text, 1, 97) .. "…") or text
end

-- Text the player can read on screen, in order, without repeats.
local function screenText(limit)
	local out, seen = {}, {}
	local pg = me and me:FindFirstChildOfClass("PlayerGui")
	if not pg then
		return out
	end
	for _, g in pg:GetDescendants() do
		if (g:IsA("TextLabel") or g:IsA("TextButton") or g:IsA("TextBox")) and shown(g) then
			local ok, transparent = pcall(function()
				return g.TextTransparency >= 0.99
			end)
			local text = not (ok and transparent) and textOf(g) or nil
			if text and not seen[text] then
				seen[text] = true
				out[#out + 1] = g:IsA("TextButton") and ("[button] " .. text) or text
				if #out >= limit then
					break
				end
			end
		end
	end
	return out
end

local function isCharacter(model)
	return Players:GetPlayerFromCharacter(model) ~= nil
end

local function insideCharacter(inst)
	local model = inst:FindFirstAncestorOfClass("Model")
	while model do
		if isCharacter(model) then
			return true
		end
		model = model:FindFirstAncestorOfClass("Model")
	end
	return false
end

-- Text on BillboardGuis and SurfaceGuis near the character, one row per
-- sign (its first few lines), nearest first.
local function worldText(root, radius, limit)
	local rows, byHolder = {}, {}
	for _, g in workspace:GetDescendants() do
		if g:IsA("TextLabel") or g:IsA("TextButton") then
			local holder = g:FindFirstAncestorWhichIsA("BillboardGui") or g:FindFirstAncestorWhichIsA("SurfaceGui")
			if holder and shown(g) then
				local text = textOf(g)
				local row = text and byHolder[holder]
				if text and not row and not insideCharacter(holder) then
					local at = placeOf(holder)
					local d = at and (at - root.Position).Magnitude
					if d and d <= radius then
						row = { distance = round(d), on = pathOf(holder.Adornee or holder.Parent), lines = {}, more = 0 }
						byHolder[holder] = row
						rows[#rows + 1] = row
					end
				end
				if row then
					if #row.lines < 4 then
						table.insert(row.lines, text)
					else
						row.more += 1
					end
				end
			end
		end
	end
	table.sort(rows, function(a, b)
		return a.distance < b.distance
	end)
	while #rows > limit do
		table.remove(rows)
	end
	for _, row in rows do
		row.text = table.concat(row.lines, " | ") .. (row.more > 0 and (" | … " .. row.more .. " more lines") or "")
		row.lines, row.more = nil, nil
	end
	return rows
end

local function promptPart(prompt)
	local _, part = placeOf(prompt.Parent)
	return part
end

local function toolNames(char)
	local names = {}
	local function add(container, equipped)
		if not container then
			return
		end
		for _, t in container:GetChildren() do
			if t:IsA("Tool") or t:IsA("HopperBin") then
				names[#names + 1] = equipped and (t.Name .. " (equipped)") or t.Name
			end
		end
	end
	add(char, true)
	add(me:FindFirstChildOfClass("Backpack"), false)
	return names
end

local function observe(char, hum, root)
	local radius = math.clamp(tonumber(ARGS.radius) or 80, 10, 1000)
	local pos = root.Position
	local prompts, clicks, seats, zones, npcs, players, tools = {}, {}, {}, {}, {}, {}, {}
	local freeSeats = 0
	local function dist(p)
		return round((p - pos).Magnitude)
	end
	for _, d in workspace:GetDescendants() do
		if d:IsA("ProximityPrompt") then
			local at = placeOf(d.Parent)
			if at and (at - pos).Magnitude <= radius and not insideCharacter(d) then
				local hold = d.HoldDuration > 0 and round(d.HoldDuration) or nil
				prompts[#prompts + 1] = {
					path = pathOf(d), action = d.ActionText ~= "" and d.ActionText or nil, object = d.ObjectText ~= "" and d.ObjectText or nil,
					enabled = d.Enabled or nil, disabled = not d.Enabled or nil, hold_seconds = hold, distance = dist(at),
					in_reach = (at - pos).Magnitude <= d.MaxActivationDistance or nil,
				}
			end
		elseif d:IsA("ClickDetector") then
			local at = placeOf(d.Parent)
			if at and (at - pos).Magnitude <= radius then
				clicks[#clicks + 1] = { path = pathOf(d.Parent), distance = dist(at), in_reach = (at - pos).Magnitude <= d.MaxActivationDistance or nil }
			end
		elseif d:IsA("Seat") or d:IsA("VehicleSeat") then
			if not d.Disabled and not d.Occupant and (d.Position - pos).Magnitude <= radius then
				freeSeats += 1
				seats[#seats + 1] = { path = pathOf(d), distance = dist(d.Position) }
			end
		elseif d:IsA("TouchTransmitter") then
			local part = d.Parent
			if part and part:IsA("BasePart") and not insideCharacter(part) and not part:IsA("Seat") and not part:IsA("VehicleSeat") then
				local gap = (part.Position - pos).Magnitude - part.Size.Magnitude / 2
				if gap <= radius then
					zones[#zones + 1] = {
						path = pathOf(part), distance = dist(part.Position), size = vec(part.Size),
						invisible = part.Transparency >= 0.95 or nil,
					}
				end
			end
		elseif d:IsA("Humanoid") then
			local model = d.Parent
			if model and model ~= char and model:IsA("Model") and not isCharacter(model) then
				local ok, pivot = pcall(model.GetPivot, model)
				if ok and (pivot.Position - pos).Magnitude <= radius * 2 then
					npcs[#npcs + 1] = { path = pathOf(model), distance = dist(pivot.Position), health = d.Health < d.MaxHealth and round(d.Health) or nil, moving = d.MoveDirection.Magnitude > 0.1 or nil }
				end
			end
		elseif d:IsA("Tool") and not insideCharacter(d) then
			local at = placeOf(d)
			if at and (at - pos).Magnitude <= radius then
				tools[#tools + 1] = { path = pathOf(d), distance = dist(at) }
			end
		end
		if os.clock() - T0 > 3 then
			break
		end
	end
	for _, p in Players:GetPlayers() do
		if p ~= me then
			local c = p.Character
			local r = c and c:FindFirstChild("HumanoidRootPart")
			players[#players + 1] = { name = p.Name, distance = r and dist(r.Position) or nil }
		end
	end
	local function nearest(list, n)
		table.sort(list, function(a, b)
			return (a.distance or 1e9) < (b.distance or 1e9)
		end)
		local out = {}
		for i = 1, math.min(n, #list) do
			out[i] = list[i]
		end
		return #out > 0 and out or nil
	end
	local camera = workspace.CurrentCamera
	return {
		action = "observe",
		place_id = game.PlaceId,
		me = state(hum, root),
		walk_speed = hum.WalkSpeed,
		tools = toolNames(char),
		camera = camera and camera.CameraType ~= Enum.CameraType.Custom and tostring(camera.CameraType.Name) or nil,
		screen_text = screenText(30),
		prompts = nearest(prompts, 15),
		click_detectors = nearest(clicks, 10),
		free_seats = freeSeats > 0 and { count = freeSeats, nearest = nearest(seats, 4) } or nil,
		touch_parts = nearest(zones, 12),
		npcs = nearest(npcs, 8),
		players = nearest(players, 12),
		tools_lying_around = nearest(tools, 8),
		world_text = (function()
			local rows = worldText(root, radius, 15)
			return #rows > 0 and rows or nil
		end)(),
		radius = radius,
	}
end

-- What changed after an action, as a player would notice it.
local function snapshot(char, root)
	return { tools = toolNames(char), text = screenText(60), position = root.Position }
end

local function changes(before, after)
	local out = {}
	local had, has = {}, {}
	for _, t in before.tools do
		had[t] = true
	end
	for _, t in after.tools do
		has[t] = true
		if not had[t] then
			out.got_tools = out.got_tools or {}
			table.insert(out.got_tools, t)
		end
	end
	for _, t in before.tools do
		if not has[t] then
			out.lost_tools = out.lost_tools or {}
			table.insert(out.lost_tools, t)
		end
	end
	local old = {}
	for _, t in before.text do
		old[t] = true
	end
	for _, t in after.text do
		if not old[t] then
			out.new_text = out.new_text or {}
			if #out.new_text < 10 then
				table.insert(out.new_text, t)
			end
		end
	end
	local moved = (after.position - before.position).Magnitude
	if moved > 6 then
		out.moved_studs = round(moved)
	end
	return out
end

-- ---------- the actions ----------

local function needCharacter()
	local char, hum, root = character()
	if char then
		return char, hum, root
	end
	local why = not (me and me.Character) and "This client has no character right now (still loading, in a menu, between rounds, or dead and respawning)."
		or "This client's character has no Humanoid and root part, or it is dead."
	return nil, why .. " wait_for with a character condition waits for one."
end

local timeout = math.clamp(tonumber(ARGS.timeout_seconds) or 20, 1, 60)

local char, hum, root = needCharacter()
if not char then
	return refuse(hum)
end
local before = state(hum, root)

if ACTION == "observe" then
	return answer(observe(char, hum, root))
elseif ACTION == "jump" then
	local states = {}
	local conn = hum.StateChanged:Connect(function(_, new)
		table.insert(states, new.Name)
	end)
	hum.Jump = true
	task.wait(1.2)
	conn:Disconnect()
	return answer({ action = "jump", before = before, after = state(hum, root), states = states })
elseif ACTION == "stand" then
	if not hum.SeatPart and not hum.Sit then
		return answer({ action = "stand", before = before, after = before, note = "The character was not sitting." })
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
	return answer({ action = "stand", before = before, after = state(hum, root), stood = not hum.SeatPart })
elseif ACTION == "walk_to" then
	local goal, part
	if ARGS.path then
		local node, err = find(ARGS.path)
		if not node then
			return refuse(err)
		end
		goal, part = placeOf(node)
		if not goal then
			return refuse(pathOf(node) .. " (" .. node.ClassName .. ") has no place in the world to walk to.")
		end
	elseif type(ARGS.position) == "table" and #ARGS.position == 3 then
		goal = Vector3.new(ARGS.position[1], ARGS.position[2], ARGS.position[3])
	else
		return refuse("walk_to needs a position [x, y, z] or a path.")
	end
	if hum.SeatPart then
		hum.Jump = true
		task.wait(0.5)
	end
	local near = math.clamp(tonumber(ARGS.stop_within) or 2.5, 1, 50)
	local how, stuck = walk(char, hum, root, goal, timeout, nil, part, near)
	local left = flat(goal, root.Position)
	return answer({
		action = "walk_to", how = how, path_status = lastPathStatus, goal = vec(goal), before = before, after = state(hum, root),
		distance_left = round(left), arrived = left <= near + 0.5, stuck_on = (left > near + 0.5) and stuck or nil,
		height_difference = math.abs(goal.Y - root.Position.Y) > 8 and round(goal.Y - root.Position.Y) or nil,
	})
elseif ACTION == "touch" then
	local part, err = find(ARGS.path)
	if not part then
		return refuse(err)
	end
	if part:IsA("Model") then
		local model = part
		part = model.PrimaryPart or model:FindFirstChildWhichIsA("BasePart", true)
		if not part then
			return refuse(pathOf(model) .. " has no parts to touch.")
		end
	end
	if not part:IsA("BasePart") then
		return refuse(pathOf(part) .. " is a " .. part.ClassName .. ", not a part; touch needs a part (or a model with parts).")
	end
	if not part.CanTouch then
		return refuse(pathOf(part) .. " has CanTouch off, so touching it does nothing.")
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
	local function inside()
		local ok, hits = pcall(function()
			return workspace:GetPartsInPart(part)
		end)
		if ok then
			for _, h in hits do
				if h:IsDescendantOf(char) then
					return true
				end
			end
		end
		return false
	end
	-- A player steps into a trigger, not up to it: aim through the part's
	-- middle to the far side along the way the character comes in, and stop
	-- as soon as the touch happens (or the character is inside it).
	local seen = snapshot(char, root)
	local through = Vector3.new(part.Position.X - root.Position.X, 0, part.Position.Z - root.Position.Z)
	local goal = part.Position
	if through.Magnitude > 0.1 then
		local half = math.min(part.Size.Magnitude / 2, 20)
		goal = part.Position + through.Unit * math.min(half + 2, 6)
	end
	goal = Vector3.new(goal.X, root.Position.Y, goal.Z)
	local wasInside = false
	local how, stuck = walk(char, hum, root, goal, timeout, function()
		wasInside = wasInside or inside()
		return touched or wasInside
	end, nil, 1)
	hum:MoveTo(root.Position)
	local deadline = os.clock() + 1.5
	while not touched and os.clock() < deadline do
		task.wait(0.1)
	end
	for _, c in conns do
		c:Disconnect()
	end
	local isInside = wasInside or inside()
	local hasListener = part:FindFirstChildOfClass("TouchTransmitter") ~= nil
	-- stopped against the part itself: the character is touching it
	local against = stuck == pathOf(part)
	task.wait(math.clamp(tonumber(ARGS.watch_seconds) or 1.5, 0, 10))
	return answer({
		action = "touch", part = pathOf(part), how = how, touched = touched or isInside or against, before = before, after = state(hum, root),
		changed = changes(seen, snapshot(char, root)),
		stuck_on = not (touched or isInside) and stuck or nil, distance_left = round(flat(part.Position, root.Position)),
		listened = hasListener, note = not hasListener and "No script listens for touches on this part (no TouchInterest), so touching it may do nothing." or nil,
	})
elseif ACTION == "interact" then
	local node, err = find(ARGS.path)
	if not node then
		return refuse(err)
	end
	-- the prompt or detector itself, else the first enabled one inside it
	local prompt, detector
	if node:IsA("ProximityPrompt") then
		prompt = node
	elseif node:IsA("ClickDetector") then
		detector = node
	else
		for _, d in node:GetDescendants() do
			if d:IsA("ProximityPrompt") and d.Enabled then
				prompt = d
				break
			end
		end
		if not prompt then
			detector = node:FindFirstChildWhichIsA("ClickDetector", true)
		end
	end
	if not prompt and not detector then
		return refuse(pathOf(node) .. " has no ProximityPrompt or ClickDetector to use. touch steps on parts; observe lists the prompts nearby.")
	end
	local thing = prompt or detector
	if prompt and not prompt.Enabled then
		return refuse(pathOf(prompt) .. " is disabled right now: the game turns it on when it can be used.")
	end
	local at, atPart = placeOf(thing.Parent)
	if not at then
		return refuse(pathOf(thing) .. " is not in the world.")
	end
	local reach = thing.MaxActivationDistance
	local how, stuck = "already in reach", nil
	if (at - root.Position).Magnitude > reach - 1 then
		how, stuck = walk(char, hum, root, at, timeout, function()
			return (at - root.Position).Magnitude <= reach - 1.5
		end, atPart, math.max(1, reach - 2))
		hum:MoveTo(root.Position)
	end
	local distance = (at - root.Position).Magnitude
	if distance > reach then
		return answer({ action = "interact", target = pathOf(thing), used = false, how = how, path_status = lastPathStatus, stuck_on = stuck, distance = round(distance), reach = reach, after = state(hum, root) })
	end
	local seen = snapshot(char, root)
	local ok, problem
	if prompt then
		local hold = prompt.HoldDuration
		-- a player holds the key for HoldDuration
		ok, problem = pcall(fireproximityprompt, prompt, hold > 0 and hold or nil)
	else
		ok, problem = pcall(fireclickdetector, detector, distance)
	end
	if not ok then
		return refuse("Using " .. pathOf(thing) .. " failed: " .. tostring(problem))
	end
	task.wait(math.clamp(tonumber(ARGS.watch_seconds) or 1.5, 0, 10))
	local now = snapshot(char, root)
	return answer({
		action = "interact", target = pathOf(thing), kind = prompt and "ProximityPrompt" or "ClickDetector",
		prompt = prompt and { action = prompt.ActionText, object = prompt.ObjectText, hold_seconds = prompt.HoldDuration } or nil,
		used = true, how = how, still_there = thing.Parent ~= nil and thing:IsDescendantOf(game),
		still_enabled = prompt and prompt.Parent and prompt.Enabled or nil, changed = changes(seen, now), after = state(hum, root),
	})
elseif ACTION == "sit" then
	local seat
	if ARGS.path then
		local node, err = find(ARGS.path)
		if not node then
			return refuse(err)
		end
		seat = node
		if not (seat:IsA("Seat") or seat:IsA("VehicleSeat")) then
			return refuse(pathOf(seat) .. " is a " .. seat.ClassName .. ", not a Seat or VehicleSeat.")
		end
	else
		seat = nearestSeat(root)
		if not seat then
			return refuse("There is no free seat within " .. tostring(ARGS.max_distance or 400) .. " studs. find_instances with class_name Seat lists them.")
		end
	end
	if seat.Disabled then
		return refuse(pathOf(seat) .. " is disabled; no one can sit in it.")
	end
	if seat.Occupant and seat.Occupant ~= hum then
		return refuse(pathOf(seat) .. " is taken by " .. seat.Occupant.Parent.Name .. ".")
	end
	if hum.SeatPart == seat then
		return answer({ action = "sit", seat = pathOf(seat), seated = true, before = before, after = before, note = "Already sitting there." })
	end
	if hum.SeatPart then
		hum.Jump = true
		task.wait(0.6)
	end
	local function seated()
		return hum.SeatPart == seat
	end
	local how = walk(char, hum, root, seat.Position, timeout, seated, seat)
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
	return answer({
		action = "sit",
		seat = pathOf(seat),
		seat_class = seat.ClassName,
		how = how,
		seated = seated(),
		occupant = seat.Occupant and seat.Occupant.Parent and seat.Occupant.Parent.Name or nil,
		before = before,
		after = state(hum, root),
	})
end
refuse("Unknown action " .. tostring(ACTION) .. ".")
