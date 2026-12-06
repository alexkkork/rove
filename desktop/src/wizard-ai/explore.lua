-- Rove AI's game explorer. The app prepends three locals (NONCE, TOOL,
-- ARGS_JSON) and runs this in one client through the normal execute path.
-- It only reads the game: nothing is created, changed, fired or invoked.
-- The answer is one JSON value, printed in chunks tagged with NONCE so the
-- app can pick its own lines out of the console and put them back together.
local HttpService = game:GetService("HttpService")
local Players = game:GetService("Players")
local T0 = os.clock()
local TIME_LIMIT = 4 -- seconds of scanning before a search stops early
local MAX_SCAN = 250000 -- instances visited before a search stops early
local BUDGET = 9000 -- characters of JSON in one answer

local function fail(message)
	error(message, 0)
end

local function emit(text)
	local size, n, pos = 3000, #text, 1
	local chunks = {}
	repeat
		local stop = math.min(n, pos + size - 1)
		-- never split a UTF-8 character between two lines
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
		-- the trailing bar keeps trailing spaces safe from any trimming
		print(string.format("[rove-ai %s %d/%d] %s|", NONCE, k, #chunks, c))
	end
end

local function encode(value)
	local ok, text = pcall(HttpService.JSONEncode, HttpService, value)
	if not ok then
		fail("couldn't encode the answer as JSON: " .. tostring(text))
	end
	return text
end

-- ---------- paths ----------
-- Paths look like Workspace.Map["Spawn Point"].Coin: plain names after dots,
-- anything else in brackets and quotes. The same form comes back in answers.

local function isIdent(s)
	return string.match(s, "^[%a_][%w_]*$") ~= nil
end

local function quote(s)
	return '["' .. (string.gsub((string.gsub(s, "\\", "\\\\")), '"', '\\"')) .. '"]'
end

local function nameOf(inst)
	local ok, name = pcall(function()
		return inst.Name
	end)
	return ok and tostring(name) or "?"
end

local function classOf(inst)
	local ok, cls = pcall(function()
		return inst.ClassName
	end)
	return ok and tostring(cls) or "?"
end

local function parentOf(inst)
	local ok, parent = pcall(function()
		return inst.Parent
	end)
	return ok and parent or nil
end

-- Siblings that share a name are told apart with #n (the nth child with
-- that name, in GetChildren order): Workspace.Gates.Gate#2. Only names that
-- repeat get a number. The counts are cached per parent for one run.
local siblingIndex = setmetatable({}, { __mode = "k" })
local function duplicateIndex(inst, parent, name)
	if not parent then
		return nil
	end
	local byName = siblingIndex[parent]
	if not byName then
		byName = {}
		local ok, list = pcall(parent.GetChildren, parent)
		if ok then
			local seen = {}
			for _, c in list do
				local n = nameOf(c)
				seen[n] = (seen[n] or 0) + 1
				byName[c] = seen[n]
			end
			for c, k in byName do
				if seen[nameOf(c)] == 1 then
					byName[c] = nil
				end
			end
		end
		siblingIndex[parent] = byName
	end
	return byName[inst]
end

local function pathOf(inst)
	if inst == game then
		return "game"
	end
	local names = {}
	local node, guard = inst, 0
	while node and node ~= game and guard < 256 do
		local parent = parentOf(node)
		local name = nameOf(node)
		local k = duplicateIndex(node, parent, name)
		table.insert(names, 1, { name, k })
		node = parent
		guard += 1
	end
	local out = node == game and "" or "nil"
	for _, entry in names do
		local name, k = entry[1], entry[2]
		if isIdent(name) then
			out = out == "" and name or (out .. "." .. name)
		else
			out = (out == "" and "game" or out) .. quote(name)
		end
		if k then
			out ..= "#" .. k
		end
	end
	return out
end

-- Splits a path into segments: { name = string, quoted = boolean }.
-- Accepts dots, ["quoted names"], ['single quotes'] and method calls such as
-- :GetService("Players") or :WaitForChild("Map").
local function parsePath(text)
	local s = string.gsub(text, "^%s+", "")
	s = string.gsub(s, "%s+$", "")
	local segs, i, n = {}, 1, #s
	while i <= n do
		local c = string.sub(s, i, i)
		if c == "." or c == " " then
			i += 1
		elseif c == "[" then
			local q = string.sub(s, i + 1, i + 1)
			if q ~= '"' and q ~= "'" then
				fail("bad path " .. text .. ": after [ comes a quoted name, like Workspace[\"My Part\"]")
			end
			local j, buf = i + 2, {}
			while j <= n and string.sub(s, j, j) ~= q do
				local ch = string.sub(s, j, j)
				if ch == "\\" and j < n then
					j += 1
					ch = string.sub(s, j, j)
				end
				buf[#buf + 1] = ch
				j += 1
			end
			if j > n or string.sub(s, j + 1, j + 1) ~= "]" then
				fail("bad path " .. text .. ": a quoted name isn't closed with " .. q .. "]")
			end
			segs[#segs + 1] = { name = table.concat(buf), quoted = true }
			i = j + 2
			local index, after = string.match(s, "^#(%d+)()", i)
			if index then
				segs[#segs].index = tonumber(index)
				i = after
			end
		elseif c == ":" then
			local method, _quote, arg, rest = string.match(s, "^:(%a+)%(%s*([\"'])(.-)%2%s*%)()", i)
			if not method then
				fail("bad path " .. text .. ": only :GetService(\"Name\"), :FindFirstChild(\"Name\") and :WaitForChild(\"Name\") are understood")
			end
			segs[#segs + 1] = { name = arg, quoted = true, service = method == "GetService" }
			i = rest
		else
			local j = i
			while j <= n do
				local ch = string.sub(s, j, j)
				if ch == "." or ch == "[" or ch == ":" then
					break
				end
				j += 1
			end
			local name = string.gsub(string.gsub(string.sub(s, i, j - 1), "^%s+", ""), "%s+$", "")
			if name ~= "" then
				local base, index = string.match(name, "^(.-)#(%d+)$")
				segs[#segs + 1] = { name = name, quoted = false, base = base ~= "" and base or nil, index = base ~= "" and tonumber(index) or nil }
			end
			i = j
		end
	end
	return segs
end

local function children(inst)
	local ok, list = pcall(inst.GetChildren, inst)
	return ok and list or {}
end

local function isA(inst, cls)
	local ok, yes = pcall(inst.IsA, inst, cls)
	return ok and yes == true
end

local function findChild(node, name)
	local ok, child = pcall(node.FindFirstChild, node, name)
	if ok and child then
		return child
	end
	-- then the one child whose name matches ignoring case
	local lower, hit = string.lower(name), nil
	for _, c in children(node) do
		if string.lower(nameOf(c)) == lower then
			if hit then
				return nil
			end
			hit = c
		end
	end
	return hit
end

local function service(name)
	local ok, svc = pcall(game.GetService, game, name)
	if ok and typeof(svc) == "Instance" then
		return svc
	end
	return nil
end

local function nearby(node, name)
	local lower, list = string.lower(name), {}
	for _, c in children(node) do
		local cn = nameOf(c)
		if string.find(string.lower(cn), lower, 1, true) or string.find(lower, string.lower(cn), 1, true) then
			list[#list + 1] = cn
			if #list >= 6 then
				break
			end
		end
	end
	return list
end

local function missing(path, node, name)
	local close = nearby(node, name)
	local hint
	if #close > 0 then
		hint = "; similar names there: " .. table.concat(close, ", ")
	else
		local count = #children(node)
		hint = count == 0 and "; it has no children" or ("; it has " .. count .. " children, get_tree lists them")
	end
	fail(string.format("no instance at %s (%s has no child named %q%s)", path, pathOf(node), name, hint))
end

local function nilInstance(name)
	local ok, list = pcall(getnilinstances)
	if not ok or type(list) ~= "table" then
		fail("this client can't list nil-parented instances (getnilinstances is missing)")
	end
	local lower, loose = string.lower(name), nil
	for _, inst in list do
		if inst ~= game then
			local n = nameOf(inst)
			if n == name then
				return inst
			end
			if not loose and string.lower(n) == lower then
				loose = inst
			end
		end
	end
	return loose
end

local function resolve(text)
	text = tostring(text or "")
	if string.match(text, "^%s*$") then
		return game
	end
	local segs = parsePath(text)
	local node, k = game, 1
	local first = segs[1]
	if first and not first.quoted then
		local low = string.lower(first.name)
		if low == "game" or low == "datamodel" then
			k = 2
		elseif low == "workspace" then
			node, k = workspace, 2
		elseif low == "localplayer" then
			node, k = Players.LocalPlayer, 2
		elseif low == "nil" then
			local second = segs[2]
			if not second then
				fail("a nil path needs a name after it, like nil.Folder")
			end
			node = nilInstance(second.name)
			if not node then
				fail("no nil-parented instance named " .. string.format("%q", second.name) .. " (find_instances with include_nil searches them)")
			end
			k = 3
		end
	end
	if not node then
		fail("no instance at " .. text .. " (there is no LocalPlayer here)")
	end
	while k <= #segs do
		local seg = segs[k]
		local name = seg.name
		local child = nil
		if seg.service and node == game then
			child = service(name)
		end
		if seg.index and not (seg.base and findChild(node, name)) then
			-- Gate#3: the third child named Gate
			name = seg.base or name
			local count = 0
			for _, c in children(node) do
				if nameOf(c) == name then
					count += 1
					if count == seg.index then
						child = c
						break
					end
				end
			end
			if not child then
				fail(string.format("no instance at %s (%s has %d children named %q, not %d)", text, pathOf(node), count, name, seg.index))
			end
		end
		child = child or findChild(node, name)
		local used = 1
		if not child and node == game then
			child = service(name) or (string.lower(name) == "workspace" and workspace or nil)
		end
		if not child and string.lower(name) == "localplayer" and node == Players then
			child = Players.LocalPlayer
		end
		if not child and string.lower(name) == "character" and isA(node, "Player") then
			child = node.Character
		end
		if not child and not seg.quoted then
			-- a name with dots in it, written without brackets
			local joined = name
			for extra = 1, 6 do
				local nxt = segs[k + extra]
				if not nxt or nxt.quoted then
					break
				end
				joined = joined .. "." .. nxt.name
				child = findChild(node, joined)
				if child then
					used = extra + 1
					break
				end
			end
		end
		if not child then
			missing(text, node, name)
		end
		node = child
		k += used
	end
	return node
end

-- ---------- values ----------

local function num(n)
	if n ~= n then
		return "nan"
	end
	if n == math.huge then
		return "inf"
	end
	if n == -math.huge then
		return "-inf"
	end
	if math.abs(n) >= 1e15 then
		return tostring(n)
	end
	if n == math.floor(n) then
		return string.format("%d", n)
	end
	local s = string.gsub(string.format("%.3f", n), "0+$", "")
	s = string.gsub(s, "%.$", "")
	return s == "-0" and "0" or s
end

local function cap(s, max)
	max = max or 300
	if #s <= max then
		return s
	end
	local cut = max
	while cut > 1 do
		local b = string.byte(s, cut + 1)
		if b and b >= 0x80 and b < 0xC0 then
			cut -= 1
		else
			break
		end
	end
	return string.sub(s, 1, cut) .. "… (" .. #s .. " chars)"
end

local function show(v)
	local t = typeof(v)
	if t == "string" then
		return cap(v)
	elseif t == "number" then
		return num(v)
	elseif t == "boolean" then
		return v
	elseif t == "nil" then
		return "nil"
	elseif t == "Instance" then
		return pathOf(v)
	elseif t == "EnumItem" then
		return tostring(v)
	elseif t == "Vector3" then
		return num(v.X) .. ", " .. num(v.Y) .. ", " .. num(v.Z)
	elseif t == "Vector2" then
		return num(v.X) .. ", " .. num(v.Y)
	elseif t == "CFrame" then
		local p = v.Position
		local ok, rx, ry, rz = pcall(function()
			return v:ToOrientation()
		end)
		local text = "at " .. num(p.X) .. ", " .. num(p.Y) .. ", " .. num(p.Z)
		if ok then
			text ..= " turned " .. num(math.deg(rx)) .. "°, " .. num(math.deg(ry)) .. "°, " .. num(math.deg(rz)) .. "°"
		end
		return text
	elseif t == "Color3" then
		return string.format("#%02X%02X%02X", math.floor(v.R * 255 + 0.5), math.floor(v.G * 255 + 0.5), math.floor(v.B * 255 + 0.5))
	elseif t == "BrickColor" then
		return v.Name
	elseif t == "UDim2" then
		return string.format("{%s, %s}, {%s, %s}", num(v.X.Scale), num(v.X.Offset), num(v.Y.Scale), num(v.Y.Offset))
	elseif t == "UDim" then
		return string.format("{%s, %s}", num(v.Scale), num(v.Offset))
	elseif t == "RBXScriptSignal" or t == "function" then
		return nil
	end
	return cap(tostring(v))
end

-- ---------- walking ----------

local scanned, stopped = 0, nil
local SKIP = { CoreGui = true, CorePackages = true }

-- Depth-first from root; visit(node, depth) returns false to stop everything.
-- Roblox's own UI (CoreGui, CorePackages) is skipped unless root is inside it.
local function walk(root, visit, maxDepth)
	local stack = { { root, 0 } }
	while #stack > 0 do
		local top = table.remove(stack)
		local node, depth = top[1], top[2]
		if visit(node, depth) == false then
			return
		end
		scanned += 1
		if scanned >= MAX_SCAN then
			stopped = "stopped after " .. scanned .. " instances; search a smaller root"
			return
		end
		if scanned % 1000 == 0 and os.clock() - T0 > TIME_LIMIT then
			stopped = "stopped after " .. TIME_LIMIT .. " s (" .. scanned .. " instances); search a smaller root"
			return
		end
		if not maxDepth or depth < maxDepth then
			local kids = children(node)
			for i = #kids, 1, -1 do
				local kid = kids[i]
				if not (node == game and SKIP[classOf(kid)]) then
					stack[#stack + 1] = { kid, depth + 1 }
				end
			end
		end
	end
end

local function nilList()
	local ok, list = pcall(getnilinstances)
	if not ok or type(list) ~= "table" then
		return {}
	end
	local out = {}
	for _, inst in list do
		if inst ~= game and typeof(inst) == "Instance" then
			out[#out + 1] = inst
		end
	end
	return out
end

-- Keeps list items until the JSON budget runs out.
local function fit(list, budget)
	local kept, used = {}, 0
	for i, item in list do
		local size = #encode(item) + 1
		if used + size > budget then
			return kept, #list - i + 1
		end
		used += size
		kept[#kept + 1] = item
	end
	return kept, 0
end

local function lowerOrNil(s)
	if type(s) == "string" and s ~= "" then
		return string.lower(s)
	end
	return nil
end

local function limitOf(value, default, max)
	local n = tonumber(value) or default
	return math.clamp(math.floor(n), 1, max)
end

local function classSummary(list, top)
	local counts, order = {}, {}
	for _, inst in list do
		local c = classOf(inst)
		if not counts[c] then
			counts[c] = 0
			order[#order + 1] = c
		end
		counts[c] += 1
	end
	table.sort(order, function(a, b)
		return counts[a] > counts[b]
	end)
	local parts = {}
	for i, c in order do
		if i > (top or 6) then
			parts[#parts + 1] = "…"
			break
		end
		parts[#parts + 1] = c .. " ×" .. counts[c]
	end
	return table.concat(parts, ", ")
end

-- Where an instance is in the world, if it has a place: parts, models,
-- attachments, and GUI or prompts held by one.
local function worldPosition(inst)
	local node = inst
	for _ = 1, 6 do
		if not node or node == workspace or node == game then
			return nil
		end
		if isA(node, "BillboardGui") or isA(node, "SurfaceGui") then
			local ok, adornee = pcall(function()
				return node.Adornee
			end)
			if ok and adornee then
				node = adornee
			end
		end
		if isA(node, "BasePart") then
			return node.Position
		elseif isA(node, "Model") then
			local ok, pivot = pcall(node.GetPivot, node)
			return ok and pivot.Position or nil
		elseif isA(node, "Attachment") then
			return node.WorldPosition
		end
		node = parentOf(node)
	end
	return nil
end

local function myRoot()
	local me = Players.LocalPlayer
	local char = me and me.Character
	return char and (char:FindFirstChild("HumanoidRootPart") or char.PrimaryPart)
end

local function distanceTo(inst)
	local root = myRoot()
	local at = inst:IsDescendantOf(workspace) and worldPosition(inst) or nil
	if not (root and at) then
		return nil
	end
	return math.floor((at - root.Position).Magnitude * 10 + 0.5) / 10
end

-- One match: its path and class, and what the agent usually wants next
-- (the text it shows, its value, how far it is from the character).
local function describe(inst)
	local out = { path = pathOf(inst), class = classOf(inst) }
	if isA(inst, "TextLabel") or isA(inst, "TextButton") or isA(inst, "TextBox") then
		local ok, text = pcall(function()
			return inst.Text
		end)
		if ok and type(text) == "string" and text ~= "" then
			out.text = cap(text, 80)
		end
	elseif isA(inst, "ValueBase") then
		local ok, value = pcall(function()
			return inst.Value
		end)
		if ok then
			out.value = show(value)
		end
	end
	out.distance = distanceTo(inst)
	if out.distance and (isA(inst, "BasePart") or isA(inst, "Model")) then
		local at = worldPosition(inst)
		out.position = num(at.X) .. ", " .. num(at.Y) .. ", " .. num(at.Z)
	end
	return out
end

-- ---------- the tools ----------

local tools = {}

function tools.find_instances(a)
	local root = resolve(a.root)
	local name = lowerOrNil(a.name)
	local cls = type(a.class_name) == "string" and a.class_name ~= "" and a.class_name or nil
	local limit = limitOf(a.limit, 50, 200)
	local near = a.sort == "distance"
	local found, matches, ranked = 0, {}, {}
	local function check(inst)
		if inst == root then
			return
		end
		if name and not string.find(string.lower(nameOf(inst)), name, 1, true) then
			return
		end
		if cls and not isA(inst, cls) then
			return
		end
		found += 1
		if near then
			local d = distanceTo(inst)
			if d then
				ranked[#ranked + 1] = { inst, d }
			end
		elseif #matches < limit then
			matches[#matches + 1] = describe(inst)
		end
	end
	walk(root, function(inst)
		check(inst)
	end)
	if near then
		-- nearest first; things with no position are left out
		table.sort(ranked, function(x, y)
			return x[2] < y[2]
		end)
		for i = 1, math.min(limit, #ranked) do
			matches[i] = describe(ranked[i][1])
		end
		if #ranked < found then
			found = #ranked
		end
	end
	local searchedNil = false
	if a.include_nil == true or (root == game and a.include_nil ~= false and (name or cls)) then
		searchedNil = true
		for _, inst in nilList() do
			walk(inst, function(x)
				check(x)
			end)
		end
	end
	local kept, dropped = fit(matches, BUDGET - 400)
	local notes = {}
	if found > #kept then
		notes[#notes + 1] = "showing " .. #kept .. " of " .. found .. "; narrow it with name, class_name or root" .. (dropped > 0 and " (answer size limit)" or "")
	end
	if stopped then
		notes[#notes + 1] = stopped
	end
	if found == 0 then
		notes[#notes + 1] = "nothing matched under " .. pathOf(root) .. (root == game and " (CoreGui and CorePackages are skipped)" or "")
	end
	return {
		root = pathOf(root),
		found = found,
		matches = kept,
		scanned = scanned,
		searched_nil = searchedNil or nil,
		note = #notes > 0 and table.concat(notes, "; ") or nil,
	}
end

function tools.get_tree(a)
	local root = resolve(a.path)
	local depth = limitOf(a.depth, 2, 5)
	local maxNodes = limitOf(a.max_nodes, 250, 600)
	local perNode = 40
	local lines, used, shown, cut = {}, 0, 0, false
	local function label(inst)
		local n = nameOf(inst)
		local k = duplicateIndex(inst, parentOf(inst), n)
		return (isIdent(n) and n or quote(n)) .. (k and ("#" .. k) or "") .. " · " .. classOf(inst)
	end
	local function add(text)
		if cut then
			return false
		end
		if shown >= maxNodes or used + #text > BUDGET - 500 then
			cut = true
			return false
		end
		lines[#lines + 1] = text
		used += #text + 4
		shown += 1
		return true
	end
	local function visit(inst, d)
		local kids = children(inst)
		if inst == game then
			local keep = {}
			for _, k in kids do
				if not SKIP[classOf(k)] then
					keep[#keep + 1] = k
				end
			end
			kids = keep
		end
		local pad = string.rep("  ", d)
		local text = pad .. label(inst)
		if d >= depth and #kids > 0 then
			text ..= "  (+" .. #kids .. " children: " .. classSummary(kids, 3) .. ")"
		end
		if not add(text) then
			return false
		end
		if d < depth then
			-- Three or more siblings with the same name and class that would
			-- each be one line (no children, or at the depth limit) are one
			-- line: "Part · Part ×27".
			local groups, order = {}, {}
			for _, k in kids do
				local key = nameOf(k) .. "\0" .. classOf(k)
				local g = groups[key]
				if not g then
					g = { list = {} }
					groups[key] = g
					order[#order + 1] = g
				end
				g.list[#g.list + 1] = k
			end
			local folded = {}
			for _, g in order do
				if #g.list >= 3 then
					local leaves, grand = true, {}
					for _, k in g.list do
						local sub = children(k)
						if #sub > 0 and d + 1 < depth then
							leaves = false
							break
						end
						for _, x in sub do
							grand[#grand + 1] = x
						end
					end
					if leaves then
						local first = g.list[1]
						local n = nameOf(first)
						local text = pad .. "  " .. (isIdent(n) and n or quote(n)) .. " · " .. classOf(first) .. " ×" .. #g.list
						if #grand > 0 then
							text ..= "  (+" .. #grand .. " children in all: " .. classSummary(grand, 3) .. ")"
						end
						for _, k in g.list do
							folded[k] = text
						end
					end
				end
			end
			local printed = {}
			local visible = {}
			for _, k in kids do
				local text = folded[k]
				if not text then
					visible[#visible + 1] = k
				elseif not printed[text] then
					printed[text] = true
					visible[#visible + 1] = text
				end
			end
			kids = visible
			for i, k in kids do
				if type(k) == "string" then
					if not add(k) then
						return false
					end
					continue
				end
				if i > perNode then
					local rest = {}
					for j = i, #kids do
						if type(kids[j]) ~= "string" then
							rest[#rest + 1] = kids[j]
						end
					end
					if not add(pad .. "  … " .. #rest .. " more: " .. classSummary(rest, 4)) then
						return false
					end
					break
				end
				if visit(k, d + 1) == false then
					return false
				end
				if os.clock() - T0 > TIME_LIMIT then
					stopped = "stopped after " .. TIME_LIMIT .. " s"
					return false
				end
			end
		end
		return true
	end
	visit(root, 0)
	local notes = {}
	if cut then
		notes[#notes + 1] = "cut at " .. shown .. " lines; ask for a deeper path or a smaller depth"
	end
	if stopped then
		notes[#notes + 1] = stopped
	end
	if root == game then
		notes[#notes + 1] = "CoreGui and CorePackages are left out"
	end
	return {
		path = pathOf(root),
		class = classOf(root),
		depth = depth,
		lines = lines,
		note = #notes > 0 and table.concat(notes, "; ") or nil,
	}
end

local COMMON = {
	{ "Instance", { "Archivable" } },
	{ "BasePart", { "Position", "Orientation", "Size", "Anchored", "CanCollide", "CanTouch", "Transparency", "Color", "Material", "Massless" } },
	{ "MeshPart", { "MeshId", "TextureID" } },
	{ "Model", { "PrimaryPart", "WorldPivot" } },
	{ "Humanoid", { "Health", "MaxHealth", "WalkSpeed", "JumpPower", "JumpHeight", "UseJumpPower", "HipHeight", "RigType", "DisplayName", "Sit", "PlatformStand" } },
	{ "Player", { "DisplayName", "UserId", "Team", "Character", "AccountAge", "MembershipType" } },
	{ "Team", { "TeamColor", "AutoAssignable" } },
	{ "ValueBase", { "Value" } },
	{ "LuaSourceContainer", { "RunContext" } },
	{ "BaseScript", { "Enabled", "Disabled" } },
	{ "GuiBase2d", { "AbsolutePosition", "AbsoluteSize" } },
	{ "GuiObject", { "Visible", "Position", "Size", "AnchorPoint", "ZIndex", "BackgroundColor3", "BackgroundTransparency", "Active" } },
	{ "TextLabel", { "Text", "TextColor3", "TextSize", "Font" } },
	{ "TextButton", { "Text", "TextColor3", "TextSize", "Font", "AutoButtonColor" } },
	{ "TextBox", { "Text", "PlaceholderText", "ClearTextOnFocus", "TextEditable" } },
	{ "ImageLabel", { "Image", "ImageColor3", "ImageTransparency" } },
	{ "ImageButton", { "Image", "ImageColor3", "ImageTransparency" } },
	{ "LayerCollector", { "Enabled", "ResetOnSpawn" } },
	{ "ScreenGui", { "DisplayOrder", "IgnoreGuiInset" } },
	{ "ProximityPrompt", { "ActionText", "ObjectText", "HoldDuration", "MaxActivationDistance", "KeyboardKeyCode", "Enabled", "RequiresLineOfSight" } },
	{ "ClickDetector", { "MaxActivationDistance" } },
	{ "Tool", { "Enabled", "RequiresHandle", "CanBeDropped", "ToolTip" } },
	{ "Sound", { "SoundId", "Volume", "Playing", "Looped", "TimeLength" } },
	{ "Decal", { "Texture", "Transparency", "Face" } },
	{ "Light", { "Enabled", "Brightness", "Color" } },
	{ "SpawnLocation", { "Enabled", "Neutral", "TeamColor", "Duration" } },
	{ "Seat", { "Disabled", "Occupant" } },
	{ "VehicleSeat", { "Disabled", "Occupant", "MaxSpeed" } },
	{ "Camera", { "CFrame", "FieldOfView", "CameraType", "CameraSubject" } },
	{ "Lighting", { "ClockTime", "Brightness", "Ambient", "FogEnd", "GlobalShadows" } },
	{ "Workspace", { "Gravity", "CurrentCamera", "StreamingEnabled", "FallenPartsDestroyHeight" } },
	{ "Players", { "MaxPlayers", "LocalPlayer" } },
	{ "Attachment", { "Position", "WorldPosition" } },
	{ "Constraint", { "Enabled", "Attachment0", "Attachment1" } },
	{ "JointInstance", { "Part0", "Part1", "Enabled" } },
	{ "WeldConstraint", { "Part0", "Part1", "Enabled" } },
	{ "Animation", { "AnimationId" } },
	{ "Accessory", { "AccessoryType" } },
}

local function readProp(inst, prop)
	local ok, value = pcall(function()
		return inst[prop]
	end)
	if not ok then
		return false
	end
	-- inst.X finds a child called X when there is no property X
	if typeof(value) == "Instance" and parentOf(value) == inst and nameOf(value) == prop then
		return false
	end
	local shown = show(value)
	if shown == nil then
		return false
	end
	return true, shown
end

function tools.get_properties(a)
	local inst = resolve(a.path)
	local props, count = {}, 0
	local function try(prop)
		if props[prop] ~= nil or count >= 80 then
			return
		end
		local ok, value = readProp(inst, prop)
		if ok then
			props[prop] = value
			count += 1
		end
	end
	for _, group in COMMON do
		if isA(inst, group[1]) then
			for _, prop in group[2] do
				try(prop)
			end
		end
	end
	local asked = {}
	if type(a.properties) == "table" then
		for i, prop in a.properties do
			if i > 30 then
				break
			end
			if type(prop) == "string" and prop ~= "" then
				local ok, value = readProp(inst, prop)
				if ok then
					props[prop] = value
				else
					asked[#asked + 1] = prop
				end
			end
		end
	end
	local attributes, attrNote = nil, nil
	local okA, attrs = pcall(inst.GetAttributes, inst)
	if okA and type(attrs) == "table" then
		attributes = {}
		local n = 0
		for k, v in attrs do
			n += 1
			if n <= 60 then
				attributes[tostring(k)] = show(v)
			end
		end
		if n == 0 then
			attributes = nil
		elseif n > 60 then
			attrNote = "showing 60 of " .. n .. " attributes"
		end
	else
		attrNote = "attributes couldn't be read here"
	end
	local tags = nil
	local okT, list = pcall(function()
		return game:GetService("CollectionService"):GetTags(inst)
	end)
	if okT and type(list) == "table" and #list > 0 then
		tags = {}
		for i, tag in list do
			if i <= 40 then
				tags[#tags + 1] = cap(tostring(tag), 80)
			end
		end
	end
	local kids = children(inst)
	local result = {
		path = pathOf(inst),
		class = classOf(inst),
		name = nameOf(inst),
		parent = parentOf(inst) and pathOf(parentOf(inst)) or "nil",
		properties = next(props) ~= nil and props or nil,
		attributes = attributes,
		tags = tags,
		children = #kids,
		child_classes = #kids > 0 and classSummary(kids, 6) or nil,
		unreadable = #asked > 0 and asked or nil,
		note = attrNote,
	}
	if #encode(result) > BUDGET then
		for k, v in props do
			if type(v) == "string" and #v > 80 then
				props[k] = cap(v, 80)
			end
		end
	end
	return result
end

local REMOTES = { "RemoteEvent", "RemoteFunction", "UnreliableRemoteEvent", "BindableEvent", "BindableFunction" }
local REMOTE_SET = {}
for _, c in REMOTES do
	REMOTE_SET[c] = true
end

function tools.list_remotes(a)
	local root = resolve(a.root)
	local name = lowerOrNil(a.name)
	local limit = limitOf(a.limit, 150, 400)
	local found, list, counts = 0, {}, {}
	local function check(inst)
		local c = classOf(inst)
		if not REMOTE_SET[c] then
			return
		end
		if name and not string.find(string.lower(nameOf(inst)), name, 1, true) then
			return
		end
		found += 1
		counts[c] = (counts[c] or 0) + 1
		if #list < limit then
			list[#list + 1] = { path = pathOf(inst), class = c }
		end
	end
	walk(root, check)
	local withNil = a.include_nil ~= false and root == game
	if withNil then
		for _, inst in nilList() do
			walk(inst, check)
		end
	end
	local kept = fit(list, BUDGET - 500)
	local notes = {}
	if found > #kept then
		notes[#notes + 1] = "showing " .. #kept .. " of " .. found .. "; narrow it with name or root"
	end
	if stopped then
		notes[#notes + 1] = stopped
	end
	return {
		root = pathOf(root),
		found = found,
		counts = counts,
		remotes = kept,
		searched_nil = withNil or nil,
		note = #notes > 0 and table.concat(notes, "; ") or nil,
	}
end

local function setOf(fn)
	local set = {}
	local ok, list = pcall(fn)
	if ok and type(list) == "table" then
		for _, x in list do
			set[x] = true
		end
		return set, true
	end
	return set, false
end

local function runContext(inst)
	local ok, rc = pcall(function()
		return inst.RunContext
	end)
	return ok and typeof(rc) == "EnumItem" and rc.Name or nil
end

function tools.list_scripts_in_game(a)
	local root = resolve(a.root)
	local name = lowerOrNil(a.name)
	local limit = limitOf(a.limit, 150, 400)
	local kinds = { LocalScript = true, ModuleScript = true }
	if type(a.kinds) == "table" and #a.kinds > 0 then
		kinds = {}
		for _, k in a.kinds do
			if k == "local" then
				kinds.LocalScript = true
			elseif k == "module" then
				kinds.ModuleScript = true
			elseif k == "server" then
				kinds.Script = true
			end
		end
	end
	local running, haveRunning = setOf(getrunningscripts)
	local loaded, haveLoaded = setOf(getloadedmodules)
	local pool = {}
	local okS, all = pcall(getscripts)
	if okS and type(all) == "table" then
		for _, s in all do
			if typeof(s) == "Instance" and (root == game or s:IsDescendantOf(root)) then
				pool[#pool + 1] = s
			end
		end
	else
		walk(root, function(inst)
			if isA(inst, "LuaSourceContainer") then
				pool[#pool + 1] = inst
			end
		end)
	end
	local found, list = 0, {}
	for _, s in pool do
		local c = classOf(s)
		if kinds[c] and (not name or string.find(string.lower(nameOf(s)), name, 1, true)) then
			found += 1
			if #list < limit then
				local row = { path = pathOf(s), class = c }
				if c ~= "ModuleScript" then
					local okE, disabled = pcall(function()
						return s.Disabled
					end)
					if okE and type(disabled) == "boolean" then
						row.enabled = not disabled
					end
					local rc = runContext(s)
					if c == "Script" then
						row.run_context = rc or "Legacy"
						row.client_code = rc == "Client"
					end
				end
				if haveRunning then
					row.running = running[s] == true
				end
				if c == "ModuleScript" and haveLoaded then
					row.required = loaded[s] == true
				end
				list[#list + 1] = row
			end
		end
	end
	table.sort(list, function(x, y)
		return x.path < y.path
	end)
	local kept = fit(list, BUDGET - 500)
	local notes = {}
	if found > #kept then
		notes[#notes + 1] = "showing " .. #kept .. " of " .. found .. "; narrow it with name, kinds or root"
	end
	if kinds.Script then
		notes[#notes + 1] = "server Scripts' code stays on Roblox's servers; only client_code ones can be decompiled"
	end
	if stopped then
		notes[#notes + 1] = stopped
	end
	return {
		root = pathOf(root),
		found = found,
		scripts = kept,
		note = #notes > 0 and table.concat(notes, "; ") or nil,
	}
end

function tools.decompile(a)
	local inst = resolve(a.path)
	local c = classOf(inst)
	if not isA(inst, "LuaSourceContainer") then
		fail(pathOf(inst) .. " is a " .. c .. ", not a LocalScript or ModuleScript")
	end
	if c == "Script" and runContext(inst) ~= "Client" then
		fail(pathOf(inst) .. " is a server Script: its code stays on Roblox's servers and never reaches the client, so it can't be decompiled")
	end
	if type(decompile) ~= "function" then
		fail("this client has no decompile()")
	end
	local ok, source = pcall(decompile, inst)
	if not ok then
		fail("decompile failed for " .. pathOf(inst) .. ": " .. tostring(source))
	end
	if type(source) ~= "string" then
		fail("decompile returned nothing for " .. pathOf(inst))
	end
	local lines = {}
	for line in string.gmatch(source .. "\n", "([^\n]*)\n") do
		lines[#lines + 1] = line
	end
	if lines[#lines] == "" then
		lines[#lines] = nil
	end
	local from = math.max(1, math.floor(tonumber(a.start_line) or 1))
	local max = math.clamp(math.floor(tonumber(a.max_chars) or 8000), 500, 8000)
	if from > #lines and #lines > 0 then
		fail(pathOf(inst) .. " has only " .. #lines .. " lines")
	end
	local out, used, to = {}, 0, from - 1
	for i = from, #lines do
		local line = lines[i]
		if used + #line + 1 > max and i > from then
			break
		end
		if #line > max then
			line = cap(line, max)
		end
		out[#out + 1] = line
		used += #line + 1
		to = i
	end
	return {
		path = pathOf(inst),
		class = c,
		total_lines = #lines,
		total_chars = #source,
		from_line = from,
		to_line = to,
		next_start_line = to < #lines and (to + 1) or nil,
		source = table.concat(out, "\n"),
	}
end

-- ---------- run ----------

local ok, result = xpcall(function()
	local args = HttpService:JSONDecode(ARGS_JSON)
	local tool = tools[TOOL]
	if not tool then
		fail("unknown explorer tool " .. tostring(TOOL))
	end
	return tool(type(args) == "table" and args or {})
end, function(e)
	return tostring(e)
end)
if ok then
	emit(encode(result))
else
	emit(encode({ error = tostring(result) }))
end
