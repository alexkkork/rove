-- A script run through Rove's API (/api/v1/execute). rove-web prepends two
-- locals, JOB and SOURCE, and sends this to each client the run targets.
--
-- The script is compiled with loadstring (chunk name "script"), so a syntax
-- error comes back as a compile error with its line, and it runs inside
-- xpcall, so a runtime error comes back as a value. Then one line tagged with
-- JOB says how it ended; Rove takes that line out of the console and hands
-- it to the API. Everything else behaves as if the script ran on its own:
-- its prints reach the console, its error is raised again, and what it
-- returns is returned (the console shows it as the result).
local print, tostring, select, error = print, tostring, select, error
local typeof = typeof or type
local gsub, sub, format, byte = string.gsub, string.sub, string.format, string.byte
local concat, pack, unpack = table.concat, table.pack, table.unpack
local compile = loadstring or load
local MARK = "@@rove-api@@ " .. JOB .. " "

-- One value as `type:text`, percent-encoded so it stays on one line.
local function encode(v, max)
	local s = tostring(v)
	if #s > max then
		s = sub(s, 1, max)
	end
	return (gsub(s, "[%%%c ]", function(c)
		return format("%%%02X", byte(c))
	end))
end

local fn, compileError = compile(SOURCE, "=script")
if not fn then
	print(MARK .. "compile_error " .. encode(compileError, 2000))
	error(compileError, 0)
end

local result = pack(xpcall(fn, function(e)
	return e
end))
if result[1] then
	local values = {}
	for i = 2, math.min(result.n, 21) do
		values[#values + 1] = encode(typeof(result[i]), 40) .. ":" .. encode(result[i], 4000)
	end
	print(MARK .. "ok " .. concat(values, " "))
	return unpack(result, 2, result.n)
end
print(MARK .. "error " .. encode(result[2], 4000))
error(result[2], 0)
