-- Rove AI's test run. The app prepends two locals (NONCE, SOURCE) and runs
-- this in one client. The script under test is compiled with loadstring, so
-- a syntax error comes back as a compile error with its line, and it runs
-- inside xpcall, so a runtime error comes back with its line and the stack.
-- Its own prints go to the console as usual; the app collects them between
-- the start and end lines tagged with NONCE.
local HttpService = game:GetService("HttpService")
local TAG = "[rove-ai-test " .. NONCE .. "]"

local function report(result)
	local ok, text = pcall(HttpService.JSONEncode, HttpService, result)
	if not ok then
		text = '{"status":"error","error":"the test result could not be encoded"}'
	end
	print(TAG .. " " .. text .. "|")
end

local function cap(s, max)
	s = tostring(s)
	if #s > max then
		return string.sub(s, 1, max) .. "…"
	end
	return s
end

local fn, compileError = loadstring(SOURCE, "=script")
if not fn then
	report({ status = "compile_error", error = cap(compileError, 600), line = tonumber(string.match(tostring(compileError), "^script:(%d+):")) })
	return
end

print(TAG .. " start")
local t0 = os.clock()
local stack = nil
local packed = table.pack(xpcall(fn, function(e)
	local ok, tb = pcall(debug.traceback, "", 2)
	if ok and type(tb) == "string" then
		local keep = {}
		for line in string.gmatch(tb, "[^\n]+") do
			-- only the frames in the script under test
			if string.find(line, "script:", 1, true) and #keep < 8 then
				keep[#keep + 1] = cap(string.gsub(line, "^%s+", ""), 200)
			end
		end
		stack = #keep > 0 and keep or nil
	end
	return e
end))
local seconds = math.floor((os.clock() - t0) * 1000 + 0.5) / 1000

if packed[1] then
	local returned = {}
	for i = 2, math.min(packed.n, 9) do
		returned[#returned + 1] = cap(packed[i], 300)
	end
	report({ status = "ok", seconds = seconds, returned = #returned > 0 and returned or nil })
else
	local message = cap(packed[2], 800)
	report({
		status = "error",
		seconds = seconds,
		error = message,
		line = tonumber(string.match(message, "^script:(%d+):")),
		stack = stack,
	})
end
