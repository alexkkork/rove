-- Calls between Luau functions (CALLFB with feedback slots when the compiler
-- collects call statistics), protected calls (FASTPCALL) and inlinable
-- functions (a cost per prototype). Returns a function producing plain values.
local function add(a, b)
	return a + b
end

local function twice(f, x)
	local y = f(x, x)
	return y
end

local function fib(n)
	if n < 2 then
		return n
	end
	local a = fib(n - 1)
	local b = fib(n - 2)
	return a + b
end

local object = { base = 40 }
function object:get(x)
	local sum = add(self.base, x)
	return sum
end

local function guarded(n)
	local ok, value = pcall(function()
		if n > 3 then
			error("too big: " .. n)
		end
		return n * 2
	end)
	local ok2, value2 = pcall(error, "plain")
	local ok3, value3 = xpcall(function()
		local t = nil
		return t.field
	end, function(message)
		return "handled " .. tostring(message)
	end)
	local ok4, a, b, c = pcall(add, n, 1)
	return ok, value, ok2, value2, ok3, value3, ok4, a, b, c
end

local function text(s)
	local upper = string.upper(s)
	local parts = string.split(s, "/")
	local joined = table.concat(parts, "+")
	return upper, #upper, parts[1], #parts, joined
end

local function nested(depth)
	local ok, result = pcall(function()
		if depth == 0 then
			return "bottom"
		end
		local inner = nested(depth - 1)
		return inner .. depth
	end)
	return result
end

return function()
	local results = {}
	local function keep(...)
		for index = 1, select("#", ...) do
			table.insert(results, (select(index, ...)))
		end
	end
	keep(add(1, 2), twice(add, 21), fib(15), object:get(2))
	keep(guarded(2))
	keep(guarded(7))
	keep(text("a/bc/def"))
	keep(nested(5))
	keep(add, twice, fib, guarded, text, nested)
	return results
end
