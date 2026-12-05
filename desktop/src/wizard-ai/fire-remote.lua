-- Rove AI's fire_remote: fires one of the game's own RemoteEvents (or
-- invokes a RemoteFunction) with the arguments the user approved, through the
-- normal FireServer/InvokeServer path, exactly as a script in the client
-- would. The app prepends NONCE, ARGS_JSON and the explorer's path resolver
-- (resolve, emit, encode, fail, pathOf). It never builds packets itself.

local function vector(list, n, what)
	if type(list) ~= "table" or #list < n then
		fail(what .. " needs " .. n .. " numbers")
	end
	for k = 1, n do
		if type(list[k]) ~= "number" then
			fail(what .. " needs " .. n .. " numbers")
		end
	end
	return list
end

-- The app sends {"$vector3":…} as {"__rove_tag:vector3":…}; tag(v, "vector3") reads either.
local PREFIX = "__rove_tag:"
local function tag(v, name)
	local x = v[PREFIX .. name]
	if x == nil then
		x = v["$" .. name]
	end
	return x
end

local decode
decode = function(v, depth)
	if type(v) ~= "table" then
		return v
	end
	if depth > 20 then
		fail("arguments are nested too deeply")
	end
	if tag(v, "nil") == true then
		return nil
	end
	if tag(v, "vector3") ~= nil then
		local a = vector(tag(v, "vector3"), 3, "$vector3")
		return Vector3.new(a[1], a[2], a[3])
	end
	if tag(v, "vector2") ~= nil then
		local a = vector(tag(v, "vector2"), 2, "$vector2")
		return Vector2.new(a[1], a[2])
	end
	if tag(v, "cframe") ~= nil then
		local a = tag(v, "cframe")
		if type(a) == "table" and #a >= 12 then
			vector(a, 12, "$cframe")
			return CFrame.new(a[1], a[2], a[3], a[4], a[5], a[6], a[7], a[8], a[9], a[10], a[11], a[12])
		end
		a = vector(a, 3, "$cframe")
		return CFrame.new(a[1], a[2], a[3])
	end
	if tag(v, "color3") ~= nil then
		local a = vector(tag(v, "color3"), 3, "$color3")
		return Color3.new(a[1], a[2], a[3])
	end
	if tag(v, "udim2") ~= nil then
		local a = vector(tag(v, "udim2"), 4, "$udim2")
		return UDim2.new(a[1], a[2], a[3], a[4])
	end
	if tag(v, "instance") ~= nil then
		return resolve(tostring(tag(v, "instance")))
	end
	if tag(v, "enum") ~= nil then
		local enumType, item = string.match(tostring(tag(v, "enum")), "^Enum%.([%w_]+)%.([%w_]+)$")
		if not enumType then
			fail("$enum looks like Enum.KeyCode.E")
		end
		local ok, value = pcall(function()
			return Enum[enumType][item]
		end)
		if not ok then
			fail("no enum item " .. tostring(tag(v, "enum")))
		end
		return value
	end
	local out = {}
	for k, x in v do
		if type(k) == "string" and string.sub(k, 1, #PREFIX) == PREFIX then
			k = "$" .. string.sub(k, #PREFIX + 1)
		end
		out[k] = decode(x, depth + 1)
	end
	return out
end

local function show(v, depth)
	local t = typeof(v)
	if t == "string" then
		return string.format("%q", #v > 200 and (string.sub(v, 1, 200) .. "...") or v)
	elseif t == "Instance" then
		return pathOf(v)
	elseif t == "table" then
		if depth > 3 then
			return "{...}"
		end
		local parts, n = {}, 0
		for k, x in v do
			n += 1
			if n > 20 then
				parts[#parts + 1] = "..."
				break
			end
			local key = type(k) == "number" and "" or (tostring(k) .. " = ")
			parts[#parts + 1] = key .. show(x, depth + 1)
		end
		return "{" .. table.concat(parts, ", ") .. "}"
	elseif t == "nil" then
		return "nil"
	end
	local text = tostring(v)
	if t ~= "number" and t ~= "boolean" then
		text = t .. "(" .. text .. ")"
	end
	return text
end

local ok, result = xpcall(function()
	local a = HttpService:JSONDecode(ARGS_JSON)
	local remote = resolve(a.path)
	local class = remote.ClassName
	local list = type(a.args) == "table" and a.args or {}
	local n = tonumber(a.count) or #list
	local args = {}
	for k = 1, n do
		args[k] = decode(list[k], 0)
	end
	local method = a.method
	if class == "RemoteEvent" or class == "UnreliableRemoteEvent" then
		if method ~= nil and method ~= "FireServer" then
			fail(pathOf(remote) .. " is a " .. class .. ": it is fired with FireServer")
		end
		remote:FireServer(table.unpack(args, 1, n))
		return { path = pathOf(remote), class = class, method = "FireServer", fired = true, args = n }
	elseif class == "RemoteFunction" then
		if method ~= nil and method ~= "InvokeServer" then
			fail(pathOf(remote) .. " is a RemoteFunction: it is called with InvokeServer")
		end
		local timeout = math.clamp(tonumber(a.timeout) or 10, 1, 30)
		local done, packed = false, nil
		local started = os.clock()
		task.spawn(function()
			packed = table.pack(pcall(remote.InvokeServer, remote, table.unpack(args, 1, n)))
			done = true
		end)
		while not done and os.clock() - started < timeout do
			task.wait(0.1)
		end
		local base = { path = pathOf(remote), class = class, method = "InvokeServer", args = n, seconds = math.floor((os.clock() - started) * 100) / 100 }
		if not done then
			base.timed_out = true
			return base
		end
		if not packed[1] then
			base.error = tostring(packed[2])
			return base
		end
		local values = {}
		for k = 2, packed.n do
			values[#values + 1] = show(packed[k], 0)
		end
		base.returned = values
		return base
	end
	fail(pathOf(remote) .. " is a " .. class .. ", not a RemoteEvent, UnreliableRemoteEvent or RemoteFunction")
end, function(e)
	return tostring(e)
end)
if ok then
	emit(encode(result))
else
	emit(encode({ error = tostring(result) }))
end
