-- Constants and control flow: table templates, vectors, numeric loops,
-- generic loops, closures over locals, varargs and string interpolation.
local origin = vector.create(1.5, -2, 0.25)
local template = { name = "part", size = 4, anchored = true, tags = nil }

local function make(index)
	local copy = { name = "part", size = 4, anchored = true }
	copy.index = index
	copy.offset = origin * index
	return copy
end

local function counter()
	local count = 0
	return function(step)
		count += step or 1
		return count
	end
end

local function sum(...)
	local total = 0
	for _, value in { ... } do
		total += value
	end
	return total, select("#", ...)
end

local function classify(value)
	if value == nil then
		return "nil"
	elseif value == true then
		return "true"
	elseif value == 10 then
		return "ten"
	elseif value == "ten" then
		return "word"
	end
	return `other {type(value)}`
end

return function()
	local results = {}
	local next = counter()
	for index = 1, 4 do
		local made = make(index)
		table.insert(results, made.name .. made.index .. tostring(made.offset))
		table.insert(results, next(index))
	end
	local keys = {}
	for key in template do
		table.insert(keys, key)
	end
	table.sort(keys)
	table.insert(results, table.concat(keys, ","))
	local total, count = sum(1, 2, 3, 4.5)
	table.insert(results, total)
	table.insert(results, count)
	for _, value in { 10, "ten", true, 3 } do
		table.insert(results, classify(value))
	end
	table.insert(results, classify(nil))
	table.insert(results, 7 // 2 + 2 ^ 10 % 7 - math.floor(-2.5) + bit32.band(0xff, 0x0f))
	table.insert(results, make)
	table.insert(results, classify)
	return results
end
