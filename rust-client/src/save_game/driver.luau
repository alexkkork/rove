-- Rove "Save game" session script. Runs once the game has loaded: waits until
-- nothing new arrives, streams in the whole map when the place streams, saves
-- every script's bytecode and decompiled source, collects attributes and tags,
-- then writes the place file. The worker packages the rest and leaves.
local progress = __rove_savegame_progress
local stats = __rove_savegame_stats
local write = __rove_savegame_write
local result = { notes = {}, missing = {} }

local function main()

local function now()
	return stats().elapsed_ms / 1000
end

local function note(text)
	table.insert(result.notes, text)
end

-- Wait until the server has sent no new instance for `quiet` seconds (at
-- least `min` seconds, at most `cap`); `hold` runs on every check.
local function settle(quiet, cap, stage, message, extra, min, hold)
	local started = now()
	min = min or 0
	while true do
		if hold then pcall(hold) end
		local s = stats()
		local info = extra and table.clone(extra) or {}
		info.instances = s.creates
		progress(stage, message, info)
		local waited = now() - started
		if (waited >= min and s.elapsed_ms / 1000 - s.last_create_ms / 1000 >= quiet) or waited >= cap then
			return s
		end
		task.wait(0.5)
	end
end

local ok_loaded = pcall(function()
	if not game:IsLoaded() then
		local done = false
		task.delay(60, function() done = true end)
		game.Loaded:Connect(function() done = true end)
		while not done and not game:IsLoaded() do task.wait(0.25) end
	end
end)
settle(5, 60, "loading", "Loading the game")

local Players = game:GetService("Players")
local LocalPlayer = Players.LocalPlayer

-- What the game is.
local info = {}
pcall(function() info.place_id = game.PlaceId end)
pcall(function() info.place_version = game.PlaceVersion end)
pcall(function() info.universe_id = game.GameId end)
pcall(function() info.job_id = game.JobId end)
pcall(function() info.creator_id = game.CreatorId end)
pcall(function() info.creator_type = tostring(game.CreatorType) end)
pcall(function() info.name = game.Name end)
pcall(function() info.players = #Players:GetPlayers() end)
pcall(function() info.streaming_enabled = workspace.StreamingEnabled end)
result.game = info

-- Attributes in Roblox's binary format (AttributesSerialize).
local function str(s)
	return string.pack("<I4", #s) .. s
end
local function vec3(v)
	return string.pack("<fff", v.X, v.Y, v.Z)
end
local function encode_value(v)
	local t = typeof(v)
	if t == "string" then
		return "\2" .. str(v)
	elseif t == "boolean" then
		return "\3" .. (v and "\1" or "\0")
	elseif t == "number" then
		return "\6" .. string.pack("<d", v)
	elseif t == "UDim" then
		return "\9" .. string.pack("<fi4", v.Scale, v.Offset)
	elseif t == "UDim2" then
		return "\10" .. string.pack("<fi4fi4", v.X.Scale, v.X.Offset, v.Y.Scale, v.Y.Offset)
	elseif t == "BrickColor" then
		return "\14" .. string.pack("<I4", v.Number)
	elseif t == "Color3" then
		return "\15" .. string.pack("<fff", v.R, v.G, v.B)
	elseif t == "Vector2" then
		return "\16" .. string.pack("<ff", v.X, v.Y)
	elseif t == "Vector3" then
		return "\17" .. vec3(v)
	elseif t == "CFrame" then
		return "\20" .. vec3(v.Position) .. "\0" .. vec3(v.XVector) .. vec3(v.YVector) .. vec3(v.ZVector)
	elseif t == "EnumItem" then
		return "\21" .. str(tostring(v.EnumType)) .. string.pack("<I4", v.Value)
	elseif t == "NumberSequence" then
		local parts = { "\23", string.pack("<I4", #v.Keypoints) }
		for _, k in v.Keypoints do
			table.insert(parts, string.pack("<fff", k.Envelope, k.Time, k.Value))
		end
		return table.concat(parts)
	elseif t == "ColorSequence" then
		local parts = { "\25", string.pack("<I4", #v.Keypoints) }
		for _, k in v.Keypoints do
			table.insert(parts, string.pack("<ffff", 0, k.Time, k.Value.R, k.Value.G) .. string.pack("<f", k.Value.B))
		end
		return table.concat(parts)
	elseif t == "NumberRange" then
		return "\27" .. string.pack("<ff", v.Min, v.Max)
	elseif t == "Rect" then
		return "\28" .. string.pack("<ffff", v.Min.X, v.Min.Y, v.Max.X, v.Max.Y)
	elseif t == "Font" then
		return "\33" .. string.pack("<I2B", v.Weight.Value, v.Style.Value) .. str(v.Family) .. str("")
	end
	return nil
end
local function encode_attributes(map)
	local parts, count = {}, 0
	for name, value in map do
		local encoded = type(name) == "string" and encode_value(value)
		if encoded then
			count += 1
			table.insert(parts, str(name) .. encoded)
		end
	end
	if count == 0 then return nil end
	return string.pack("<I4", count) .. table.concat(parts)
end

-- Map cells (spacing x spacing studs, by x and z) that hold parts, with the
-- parts' mean height.
local function occupied_cells(spacing)
	local cells = {}
	for _, d in workspace:GetDescendants() do
		if d:IsA("BasePart") and not d:IsA("Terrain") then
			local ok, p = pcall(function() return d.Position end)
			local oks, size = pcall(function() return d.Size end)
			-- Huge baseplates and kill floors would stretch the map for nothing.
			if ok and oks and size.Magnitude < 4096 and p.Magnitude < 1e6 then
				local key = math.floor(p.X / spacing) .. "," .. math.floor(p.Z / spacing)
				local cell = cells[key]
				if not cell then
					cell = { x = math.floor(p.X / spacing), z = math.floor(p.Z / spacing), y = 0, n = 0 }
					cells[key] = cell
				end
				cell.y += p.Y
				cell.n += 1
			end
		end
	end
	return cells
end

local function character_root()
	local char = LocalPlayer and LocalPlayer.Character
	return char and (char:FindFirstChild("HumanoidRootPart") or char.PrimaryPart)
end

-- Streaming places: walk the character (the server streams around it) across
-- the map until nothing new arrives.
local SWEEP_LIMIT = 10 * 60
local function sweep()
	local radius = 1024
	pcall(function() radius = math.max(workspace.StreamingTargetRadius, 256) end)
	local spacing = math.clamp(radius, 256, 1024)
	local started = now()
	local visited = {}
	local points_done = 0
	local root = character_root()
	local home = root and root.CFrame
	for round = 1, 8 do
		-- Every cell with parts, and the cells around them, not visited yet:
		-- new parts streamed in open new cells for the next round.
		local cells = occupied_cells(spacing)
		local points = {}
		for _, cell in cells do
			local y = cell.y / cell.n + 10
			for dx = -1, 1 do
				for dz = -1, 1 do
					local key = (cell.x + dx) .. "," .. (cell.z + dz)
					if not visited[key] then
						visited[key] = true
						local own = cells[key]
						local height = own and (own.y / own.n + 10) or y
						table.insert(points, Vector3.new((cell.x + dx + 0.5) * spacing, height, (cell.z + dz + 0.5) * spacing))
					end
				end
			end
		end
		if #points == 0 then break end
		-- Nearest first, so the character moves as little as it can.
		local here = (character_root() or { Position = Vector3.zero }).Position
		local ordered = {}
		while #points > 0 do
			local best, best_d = 1, math.huge
			for j, q in points do
				local d = (q - here).Magnitude
				if d < best_d then best, best_d = j, d end
			end
			here = table.remove(points, best)
			table.insert(ordered, here)
		end
		points = ordered
		for i, p in points do
			if now() - started > SWEEP_LIMIT or points_done >= 600 then break end
			points_done += 1
			root = character_root()
			if not root then
				-- Respawning: wait for the new character.
				local waited = 0
				while not character_root() and waited < 15 do task.wait(0.5); waited += 0.5 end
			end
			-- Keep the character at the point (unanchored, so its position
			-- replicates) until the server stops sending new instances.
			local function hold()
				local r = character_root()
				if r then
					r.CFrame = CFrame.new(p)
					r.AssemblyLinearVelocity = Vector3.zero
				end
			end
			settle(2, 10, "streaming", "Streaming in the map", { fraction = i / #points, round = round, points = points_done }, 2.5, hold)
		end
		if now() - started > SWEEP_LIMIT then
			note("streaming sweep stopped at its time limit")
			break
		end
	end
	result.streaming_points = points_done
	pcall(function()
		local r = character_root()
		if r and home then r.CFrame = home end
	end)
	settle(4, 30, "streaming", "Waiting for the last streamed parts")
end

-- Scripts: bytecode and decompiled source for every script the client has.
local queued_scripts = {}
local index = {}
local used = {}
local without_bytecode = 0
local function save_scripts()
	local scripts = __rove_savegame_marked("scripts")
	local jobs = {}
	for _, s in scripts do
		if not queued_scripts[s] then
			queued_scripts[s] = true
			local okname, full = pcall(function() return s:GetFullName() end)
			full = okname and full or s.Name
			local base = string.sub(string.gsub(full, "[^%w _%-%.]", "_"), 1, 150)
			local name = base
			local n = 1
			while used[string.lower(name)] do
				n += 1
				name = base .. "_" .. n
			end
			used[string.lower(name)] = true
			table.insert(index, { path = full, class = s.ClassName, file = name })
			table.insert(jobs, { s, name })
		end
	end
	-- Bytecode is read in batches here; decompiling runs on background threads.
	for start = 1, #jobs, 250 do
		without_bytecode += __rove_savegame_scripts(table.move(jobs, start, math.min(start + 249, #jobs), 1, {}))
		progress("scripts", "Saving scripts", { scripts_done = 0, scripts_total = #index })
		task.wait()
	end
	local started = now()
	local done, total, decompiled_count, reasons
	while true do
		done, total, decompiled_count, reasons = __rove_savegame_scripts_status()
		progress("scripts", "Decompiling scripts", { scripts_done = done, scripts_total = total, fraction = total > 0 and done / total or 1 })
		if done >= total then break end
		if now() - started > 20 * 60 then
			note(("decompiling stopped at its time limit (%d of %d)"):format(done, total))
			break
		end
		task.wait(0.5)
	end
	pcall(function()
		write("scripts/index.json", game:GetService("HttpService"):JSONEncode(index))
	end)
	result.scripts = { total = #index, bytecode = total, decompiled = decompiled_count, without_bytecode = without_bytecode, decompile_failures = reasons }
end

-- Attributes and tags, then the place file.
local function save_place(message)
	progress("saving", "Reading attributes and tags", {})
	local attributes, tags = {}, {}
	local attr_count, tag_count = 0, 0
	local marked = __rove_savegame_marked()
	for i, inst in marked do
		local oka, map = pcall(inst.GetAttributes, inst)
		if oka and type(map) == "table" and next(map) then
			local blob = encode_attributes(map)
			if blob then
				attributes[inst] = blob
				attr_count += 1
			end
		end
		local okt, list = pcall(inst.GetTags, inst)
		if okt and type(list) == "table" and #list > 0 then
			tags[inst] = table.concat(list, "\0")
			tag_count += 1
		end
		if i % 5000 == 0 then
			progress("saving", "Reading attributes and tags", { fraction = i / #marked })
			task.wait()
		end
	end
	result.attributes = attr_count
	result.tagged = tag_count
	local _, terrain = __rove_savegame_begin({ attributes = attributes, tags = tags })
	result.terrain = terrain
	while true do
		local done, written, all_count = __rove_savegame_step(150)
		progress("saving", message, { fraction = all_count > 0 and written / all_count or 1, instances = written })
		if done then break end
		task.wait()
	end
	result.place = __rove_savegame_end()
end

local streaming = false
pcall(function() streaming = workspace.StreamingEnabled end)
result.streaming_enabled = streaming
if streaming then
	-- A first complete place file, kept if the server ends the session while
	-- the character walks the map.
	save_place("Writing a first place file")
	sweep()
end
save_scripts()
save_place("Writing the place file")

result.loaded = ok_loaded
__rove_savegame_done(result)
end

local ok, failure = xpcall(main, debug.traceback)
if not ok then
	-- Package whatever was recorded rather than waiting out the time limit.
	result.error = tostring(failure)
	pcall(progress, "saving", "The save script failed; packaging what was recorded", {})
	__rove_savegame_done(result)
end
