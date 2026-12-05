-- Rove AI's chat skills. The app prepends three locals (NONCE, ACTION,
-- ARGS_JSON) and runs this in one client through the normal execute path.
-- read: the chat this client saw, from Rove's chat history (getchatlog) or,
-- on a Rove without it, by listening for a few seconds. Changes nothing.
-- send: one message through the game's own chat, exactly as the chat bar
-- would: TextChannel:SendAsync on TextChatService (RBXGeneral by default),
-- or the legacy chat's SayMessageRequest remote in games still on it.
-- Roblox filters every message; the answer says what the server delivered.
-- The answer is one JSON value, printed in chunks tagged with NONCE.
local HttpService = game:GetService("HttpService")
local Players = game:GetService("Players")
local ReplicatedStorage = game:GetService("ReplicatedStorage")
local TextChatService = game:GetService("TextChatService")
local ARGS = HttpService:JSONDecode(ARGS_JSON)
local me = Players.LocalPlayer

local function emit(text)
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

local function plain(s)
	-- rich text tags out (names in PrefixText come wrapped in <font>)
	s = string.gsub(tostring(s or ""), "<[^<>]->", "")
	s = string.gsub(s, "&lt;", "<")
	s = string.gsub(s, "&gt;", ">")
	s = string.gsub(s, "&quot;", '"')
	s = string.gsub(s, "&apos;", "'")
	s = string.gsub(s, "&amp;", "&")
	return s
end

local function channels()
	local folder = TextChatService:FindFirstChild("TextChannels")
	local list = {}
	if folder then
		for _, c in folder:GetChildren() do
			if c:IsA("TextChannel") then
				table.insert(list, c)
			end
		end
	end
	return folder, list
end

-- TextSource.UserId (older Rove builds only have the replicated hidden one)
local function sourceUser(s)
	local ok, id = pcall(function()
		return s.UserId
	end)
	if ok and type(id) == "number" and id ~= 0 then
		return id
	end
	if typeof(gethiddenproperty) == "function" then
		local ok2, v = pcall(gethiddenproperty, s, "UserIdReplicated")
		if ok2 and type(v) == "number" then
			return v
		end
	end
	return nil
end

local function mySource(channel)
	for _, s in channel:GetChildren() do
		if s:IsA("TextSource") and me then
			local user = sourceUser(s)
			if user == me.UserId or (user == nil and s.Name == me.Name) then
				return s
			end
		end
	end
	return nil
end

local function legacyEvents()
	local events = ReplicatedStorage:FindFirstChild("DefaultChatSystemChatEvents")
	if events and events:FindFirstChild("SayMessageRequest") then
		return events
	end
	return nil
end

local function chatSystem()
	local folder = channels()
	if folder then
		return "TextChatService"
	elseif legacyEvents() then
		return "LegacyChat"
	end
	return "none"
end

local function entryOf(m)
	local source = m.TextSource
	local from, user
	if source then
		from, user = source.Name, sourceUser(source)
	end
	local player = user and Players:GetPlayerByUserId(user)
	return {
		kind = "received",
		time = m.Timestamp and m.Timestamp.UnixTimestampMillis / 1000 or os.time(),
		channel = m.TextChannel and m.TextChannel.Name or "",
		from = from,
		display_name = player and player.DisplayName or nil,
		user_id = user,
		text = m.Text,
		prefix = m.PrefixText,
		status = m.Status.Name,
		message_id = m.MessageId,
	}
end

local function read()
	local limit = math.clamp(tonumber(ARGS.limit) or 30, 1, 300)
	local result = { chat_system = chatSystem(), me = me and me.Name or nil }
	local entries
	local since = tonumber(ARGS.since_minutes) and os.time() - tonumber(ARGS.since_minutes) * 60 or nil
	if typeof(getchatlog) == "function" then
		-- Rove keeps every account's chat per place on disk (the last 2,000
		-- messages); older builds keep this session only and ignore options.
		entries = getchatlog(2000, { since = since, place_id = tonumber(ARGS.place_id), all_places = ARGS.all_places == true })
		result.source = "kept history"
	else
		local wait = math.clamp(tonumber(ARGS.listen_seconds) or 6, 1, 15)
		entries = {}
		local conns = {}
		table.insert(conns, TextChatService.MessageReceived:Connect(function(m)
			table.insert(entries, entryOf(m))
		end))
		local events = legacyEvents()
		local done = events and events:FindFirstChild("OnMessageDoneFiltering")
		if done then
			table.insert(conns, done.OnClientEvent:Connect(function(data, channel)
				if type(data) == "table" then
					table.insert(entries, { kind = "legacy", time = os.time(), channel = data.OriginalChannel or channel, from = data.FromSpeaker, user_id = data.SpeakerUserId, text = data.Message, status = "Success" })
				end
			end))
		end
		task.wait(wait)
		for _, c in conns do
			c:Disconnect()
		end
		result.source = string.format("listened for %d s (this Rove keeps no chat history yet)", wait)
	end
	local needle = ARGS.contains and string.lower(ARGS.contains) or nil
	local who = ARGS.from and string.lower(ARGS.from) or nil
	local now = os.time()
	local out = {}
	-- our own message shows once: the server's copy replaces the one we sent
	local delivered = {}
	for _, e in entries do
		if e.kind == "received" and e.message_id then
			delivered[e.message_id] = true
		end
	end
	for _, e in entries do
		local text = plain(e.text)
		local ok = not (e.kind == "sent" and delivered[e.message_id])
			and (not since or (tonumber(e.time) or 0) >= since)
			and (not needle or string.find(string.lower(text), needle, 1, true) ~= nil)
			and (not who or string.lower(tostring(e.from or "")) == who or string.lower(tostring(e.display_name or "")) == who)
			and (ARGS.include_own ~= false or e.from ~= (me and me.Name))
		if ok then
			table.insert(out, {
				ago_s = math.max(0, math.floor(now - (tonumber(e.time) or now))),
				channel = e.channel,
				from = e.from or (e.kind == "system" and "(system)") or nil,
				display_name = e.display_name,
				text = text,
				status = e.status ~= "Success" and e.status or nil,
				kind = e.kind ~= "received" and e.kind or nil,
				mine = me and e.from == me.Name or nil,
				place_id = (ARGS.all_places == true or ARGS.place_id) and e.place_id or nil,
				earlier_server = (e.job_id and e.job_id ~= game.JobId) or nil,
			})
		end
	end
	while #out > limit do
		table.remove(out, 1)
	end
	result.messages = out
	result.count = #out
	local folder, list = channels()
	if folder then
		local names = {}
		for _, c in list do
			local s = mySource(c)
			table.insert(names, c.Name .. (s and (s.CanSend and "" or " (read-only)") or " (not a member)"))
		end
		result.channels = names
	end
	return result
end

local function send()
	local text = tostring(ARGS.text or "")
	local system = chatSystem()
	if system == "TextChatService" then
		local folder = channels()
		local name = tostring(ARGS.channel or "RBXGeneral")
		local channel = folder:FindFirstChild(name)
		if not channel or not channel:IsA("TextChannel") then
			local names = {}
			for _, c in select(2, channels()) do
				table.insert(names, c.Name)
			end
			error(string.format("No chat channel named %s here. Channels: %s", name, table.concat(names, ", ")), 0)
		end
		local source = mySource(channel)
		if not source then
			error(string.format("This account isn't in %s, so it can't chat there.", name), 0)
		end
		if not source.CanSend then
			error(string.format("Roblox doesn't let this account chat in %s (CanSend is off: chat may be off for this account or this game).", name), 0)
		end
		local seen = {}
		local conn = channel.MessageReceived:Connect(function(m)
			table.insert(seen, m)
		end)
		local message = channel:SendAsync(text)
		local id, answer = message.MessageId, nil
		local deadline = os.clock() + 6
		while os.clock() < deadline and message.Status == Enum.TextChatMessageStatus.Sending do
			for _, m in seen do
				if m.MessageId == id then
					answer = m
				end
			end
			if answer then
				break
			end
			task.wait(0.1)
		end
		conn:Disconnect()
		return {
			chat_system = system,
			channel = name,
			sent = message.Status == Enum.TextChatMessageStatus.Sending,
			status = answer and answer.Status.Name or message.Status.Name,
			delivered_text = answer and plain(answer.Text) or nil,
			filtered = answer and answer.Text ~= text or nil,
			note = (message.Status == Enum.TextChatMessageStatus.Sending and not answer)
				and "Sent, but the server hadn't echoed it back within 6 s; read_chat shows it if it arrives."
				or nil,
		}
	elseif system == "LegacyChat" then
		local events = legacyEvents()
		local done = events:FindFirstChild("OnMessageDoneFiltering")
		local answer
		local conn = done and done.OnClientEvent:Connect(function(data)
			if type(data) == "table" and data.FromSpeaker == me.Name then
				answer = data
			end
		end)
		events.SayMessageRequest:FireServer(text, tostring(ARGS.channel or "All"))
		local deadline = os.clock() + 6
		while os.clock() < deadline and not answer do
			task.wait(0.1)
		end
		if conn then
			conn:Disconnect()
		end
		return {
			chat_system = system,
			channel = tostring(ARGS.channel or "All"),
			sent = true,
			status = answer and "Success" or "Sent",
			delivered_text = answer and answer.Message or nil,
			filtered = answer and answer.Message ~= text or nil,
		}
	end
	error("This game has no chat Rove can find (no TextChatService channels and no legacy chat remotes).", 0)
end

local ok, result = pcall(function()
	if ACTION == "send" then
		return send()
	end
	return read()
end)
if ok then
	local okEncode, text = pcall(HttpService.JSONEncode, HttpService, result)
	emit(okEncode and text or HttpService:JSONEncode({ error = "couldn't encode the answer: " .. tostring(text) }))
else
	emit(HttpService:JSONEncode({ error = tostring(result) }))
end
