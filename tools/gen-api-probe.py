#!/usr/bin/env python3
"""Generate a Luau probe that finds Roblox members Rove is missing.

    python3 tools/gen-api-probe.py Full-API-Dump.json probe.luau
    ROVE_WORKSPACE_DIR=/tmp/ws rove join --place-id <id> --script probe.luau ...

In a live game it takes one instance of every class present (plus every
creatable class), touches every script-readable member from Roblox's API dump
(properties, methods, events; security None, not NotScriptable) and writes
`missing.txt` to the workspace: one line per member Rove errors on. Rank the
list by how often game scripts use each name (debug.getconstants over every
script closure) to pick what to implement first.
"""
import json, sys

dump, out = sys.argv[1], sys.argv[2]
d = json.load(open(dump))

def sec(m):
    s = m.get("Security")
    return s.get("Read", "None") if isinstance(s, dict) else (s or "None")

lines = []
for c in d["Classes"]:
    props, funcs, evs = [], [], []
    for m in c["Members"]:
        if "NotScriptable" in (m.get("Tags") or []) or sec(m) != "None":
            continue
        kind = m["MemberType"]
        if kind == "Property":
            props.append(m["Name"])
        elif kind in ("Function", "YieldFunction"):
            funcs.append(m["Name"])
        elif kind == "Event":
            evs.append(m["Name"])
    tags = c.get("Tags") or []
    creatable = "NotCreatable" not in tags and "Service" not in tags
    q = lambda xs: "{" + ",".join(json.dumps(x) for x in xs) + "}"
    lines.append(f'[{json.dumps(c["Name"])}]={{s={json.dumps(c.get("Superclass") or "")},'
                 f'c={"true" if creatable else "false"},p={q(props)},f={q(funcs)},e={q(evs)}}},')

PROBE = r'''
task.wait(8)
local missing, keys, checked = {}, {}, {}
local function note(kind, class, name, why)
  local key = kind .. " " .. class .. "." .. name
  if not missing[key] then missing[key] = why; keys[#keys + 1] = key end
end
local function probe(inst, class)
  local c = class
  while c and c ~= "" and API[c] do
    local info = API[c]
    if not checked[c] then
      checked[c] = true
      for _, p in info.p do
        local ok, err = pcall(function() return inst[p] end)
        local e = tostring(err)
        if not ok and (e:find("not a valid member") or e:find("unavailable") or e:find("not supported") or e:find("not implemented")) then
          note("prop", c, p, e:sub(1, 90))
        end
      end
      for _, f in info.f do
        local ok, v = pcall(function() return inst[f] end)
        if not ok or type(v) ~= "function" then note("func", c, f, ok and ("got " .. typeof(v)) or tostring(v):sub(1, 90)) end
      end
      for _, e in info.e do
        local ok, v = pcall(function() return inst[e] end)
        if not ok or typeof(v) ~= "RBXScriptSignal" then note("event", c, e, ok and ("got " .. typeof(v)) or tostring(v):sub(1, 90)) end
      end
    end
    c = info.s
  end
end
local seen = {}
local function visit(inst)
  local ok, cls = pcall(function() return inst.ClassName end)
  if ok and not seen[cls] then seen[cls] = inst end
end
visit(game)
for _, d in game:GetDescendants() do visit(d) end
for cls, info in API do
  if info.c and not seen[cls] then
    local ok, inst = pcall(Instance.new, cls)
    if ok and inst then seen[cls] = inst else note("class", cls, "Instance.new", tostring(inst):sub(1, 90)) end
  end
end
local n = 0
for cls, inst in seen do n += 1; probe(inst, cls) if n % 40 == 0 then task.wait() end end
table.sort(keys)
local lines = {}
for _, k in keys do lines[#lines + 1] = k .. " | " .. missing[k]:gsub("\n", " ") end
writefile("missing.txt", table.concat(lines, "\n"))
print("PROBE classes=" .. n .. " missing=" .. #keys)
'''
open(out, "w").write("local API={\n" + "\n".join(lines) + "\n}\n" + PROBE)
print(f"{len(lines)} classes -> {out}")
