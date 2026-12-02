#!/usr/bin/env python3
"""Measure what a fresh `Instance.new(ClassName)` reads like on Roblox, and turn the
measurement into Rove's default table.

    # 1. Luau probes, one per chunk of classes (each fits oc-luau's 5-minute limit)
    python3 tools/gen-instance-defaults.py probe vendor/roblox-player-scripts-745/API-Dump.json OUTDIR [classes-per-chunk]
    # 2. run OUTDIR/chunkNN.lua on a real server (~/bin/oc-luau) and save each result
    #    (the returned string) as OUTDIR/chunkNN.rb.txt
    # 3. regenerate the table, and bring the constructor catalog's values and names in line
    python3 tools/gen-instance-defaults.py table OUTDIR/*.rb.txt > rust-client/src/rust_host/instance_new_defaults.rs
    python3 tools/gen-instance-defaults.py catalog runtime/class-constructors-745.json OUTDIR/*.rb.txt

Each probe creates every class of its chunk with Instance.new, reads every property the
API dump lists for it (inherited ones included) inside a pcall and returns one line per
read: `Class<TAB>Property<TAB>ok|err<TAB>typeof<TAB>encoded value or error<TAB>tostring`.
The encoding is exact (numbers as %.17g, datatypes by component), so the same lines
compare a Rove run with a Roblox run and also rebuild Rove's tagged JSON values.

A Rove run of the probe should start with `setthreadidentity(2)`: oc-luau runs as a
server Script (identity 2), `rove run --script` as the executor (identity 8).
"""
import json, math, re, sys

PROBE = r'''
local CLASSES = %s
local out = {}
local function esc(s)
  return (string.gsub(s, "[%%c\"\\\128-\255]", function(c) return string.format("\\x%%02x", string.byte(c)) end))
end
local function n(x) return string.format("%%.17g", x) end
local enc
local function v3(v) return n(v.X) .. "," .. n(v.Y) .. "," .. n(v.Z) end
local function ud(v) return n(v.Scale) .. "," .. n(v.Offset) end
enc = function(v)
  local t = typeof(v)
  if v == nil then return "nil"
  elseif t == "boolean" then return tostring(v)
  elseif t == "number" then return n(v)
  elseif t == "string" then return '"' .. esc(v) .. '"'
  elseif t == "EnumItem" then return tostring(v) .. "=" .. v.Value
  elseif t == "Color3" then return n(v.R) .. "," .. n(v.G) .. "," .. n(v.B)
  elseif t == "Vector3" then return v3(v)
  elseif t == "Vector2" then return n(v.X) .. "," .. n(v.Y)
  elseif t == "Vector3int16" or t == "Vector2int16" then return tostring(v)
  elseif t == "UDim" then return ud(v)
  elseif t == "UDim2" then return ud(v.X) .. "," .. ud(v.Y)
  elseif t == "CFrame" then
    local c = {v:GetComponents()}
    for i = 1, #c do c[i] = n(c[i]) end
    return table.concat(c, ",")
  elseif t == "BrickColor" then return tostring(v.Number)
  elseif t == "Font" then return '"' .. esc(v.Family) .. '",' .. tostring(v.Weight) .. "," .. tostring(v.Style)
  elseif t == "Rect" then return n(v.Min.X) .. "," .. n(v.Min.Y) .. "," .. n(v.Max.X) .. "," .. n(v.Max.Y)
  elseif t == "NumberRange" then return n(v.Min) .. "," .. n(v.Max)
  elseif t == "NumberSequence" then
    local k = {}
    for _, p in v.Keypoints do k[#k + 1] = n(p.Time) .. ":" .. n(p.Value) .. ":" .. n(p.Envelope) end
    return table.concat(k, ";")
  elseif t == "ColorSequence" then
    local k = {}
    for _, p in v.Keypoints do k[#k + 1] = n(p.Time) .. ":" .. n(p.Value.R) .. ":" .. n(p.Value.G) .. ":" .. n(p.Value.B) end
    return table.concat(k, ";")
  elseif t == "PhysicalProperties" then
    return n(v.Density) .. "," .. n(v.Friction) .. "," .. n(v.Elasticity) .. "," .. n(v.FrictionWeight) .. "," .. n(v.ElasticityWeight)
  elseif t == "Ray" then return v3(v.Origin) .. "," .. v3(v.Direction)
  elseif t == "Instance" then return v.ClassName .. ':"' .. esc(v.Name) .. '"'
  else return '"' .. esc(tostring(v)) .. '"' end
end
for _, entry in CLASSES do
  local class, props = entry[1], entry[2]
  local made, inst = pcall(Instance.new, class)
  if not made then
    out[#out + 1] = class .. "\t\terr\t\t" .. esc(tostring(inst)) .. "\t"
  else
    for _, prop in props do
      local ok, v = pcall(function() return inst[prop] end)
      if ok then
        local ek, e = pcall(enc, v)
        local sk, s = pcall(tostring, v)
        out[#out + 1] = class .. "\t" .. prop .. "\tok\t" .. typeof(v) .. "\t" .. (ek and e or "?" .. esc(tostring(e))) .. "\t" .. (sk and esc(s) or "?")
      else
        out[#out + 1] = class .. "\t" .. prop .. "\terr\t\t" .. esc(tostring(v)) .. "\t"
      end
    end
    pcall(function() inst:Destroy() end)
  end
end
return table.concat(out, "\n")
'''


def load_dump(path):
    d = json.load(open(path))
    return {c["Name"]: c for c in d["Classes"]}


def class_props(classes, name):
    seen, out = set(), []
    while name and name in classes:
        for m in classes[name]["Members"]:
            if m["MemberType"] == "Property" and m["Name"] not in seen:
                seen.add(m["Name"])
                out.append(m["Name"])
        name = classes[name].get("Superclass")
    return sorted(out)


def creatable(c):
    tags = c.get("Tags") or []
    return "NotCreatable" not in tags and "Service" not in tags


def probe(dump, outdir, per_chunk=40):
    import os
    classes = load_dump(dump)
    names = sorted(n for n, c in classes.items() if creatable(c))
    os.makedirs(outdir, exist_ok=True)
    for i in range(0, len(names), per_chunk):
        chunk = names[i:i + per_chunk]
        table = "{" + ",".join(
            "{%s,{%s}}" % (json.dumps(n), ",".join(json.dumps(p) for p in class_props(classes, n)))
            for n in chunk) + "}"
        with open(f"{outdir}/chunk{i // per_chunk:02d}.lua", "w") as f:
            f.write(PROBE % table)


# ---- measurement -> Rove tagged JSON -------------------------------------------------

def unesc(s):
    return re.sub(r"\\x([0-9a-f]{2})", lambda m: chr(int(m.group(1), 16)), s).encode("latin-1").decode("utf-8", "replace")


def num(s):
    if s in ("inf", "-inf"):
        return {"$number": s}
    if s in ("nan", "-nan"):
        return {"$number": "nan"}
    f = float(s)
    if f == 0 and s.startswith("-"):
        return -0.0
    if f.is_integer() and abs(f) < 2 ** 53 and "e" not in s and "." not in s:
        return int(f)
    return f


def nums(s):
    return [num(x) for x in s.split(",")]


def strlit(s):
    assert s.startswith('"') and s.endswith('"'), s
    return unesc(s[1:-1])


FONT_WEIGHT = {"Thin": 100, "ExtraLight": 200, "Light": 300, "Regular": 400, "Medium": 500,
               "SemiBold": 600, "Bold": 700, "ExtraBold": 800, "Heavy": 900}
FONT_STYLE = {"Normal": 0, "Italic": 1}
FACES = ["Right", "Top", "Back", "Left", "Bottom", "Front"]
AXES = ["X", "Y", "Z"]


def flags(names, order):
    names = [n.strip() for n in strlit(names).split(",") if n.strip()]
    return sum(1 << order.index(n) for n in names)


def tagged(t, enc):
    """The Rove tagged JSON for one measured value, or None if Rove has no form for it."""
    if t == "nil":
        return None, True
    if t == "boolean":
        return enc == "true", True
    if t == "number":
        return num(enc), True
    if t == "string":
        return strlit(enc), True
    if t == "EnumItem":
        m = re.fullmatch(r"Enum\.(\w+)\.(\w+)=(-?\d+)", enc)
        # By value only: an item name can collide with a member of the Enum
        # (Enum.SortOrder.Name).
        return {"$enum": {"type": m.group(1), "value": int(m.group(3))}}, True
    if t == "Color3":
        return {"$color3": nums(enc)}, True
    if t == "Vector3":
        return {"$vector3": nums(enc)}, True
    if t == "Vector2":
        return {"$vector2": nums(enc)}, True
    if t == "UDim":
        return {"$udim": nums(enc)}, True
    if t == "UDim2":
        a = nums(enc)
        return {"$udim2": [{"$udim": a[0:2]}, {"$udim": a[2:4]}]}, True
    if t == "CFrame":
        a = nums(enc)
        return {"$cframe": {"position": a[0:3], "rotation": a[3:12]}}, True
    if t == "BrickColor":
        return {"$brickcolor": int(enc)}, True
    if t == "Rect":
        a = nums(enc)
        return {"$rect": [{"$vector2": a[0:2]}, {"$vector2": a[2:4]}]}, True
    if t == "NumberRange":
        return {"$number_range": nums(enc)}, True
    if t == "NumberSequence":
        return {"$number_sequence": [{"$number_keypoint": [num(a), num(b), num(c)]}
                                     for a, b, c in (k.split(":") for k in enc.split(";"))]}, True
    if t == "ColorSequence":
        return {"$color_sequence": [{"$color_keypoint": [num(a), {"$color3": [num(r), num(g), num(b)]}]}
                                    for a, r, g, b in (k.split(":") for k in enc.split(";"))]}, True
    if t == "Font":
        m = re.fullmatch(r'"(.*)",Enum\.FontWeight\.(\w+),Enum\.FontStyle\.(\w+)', enc)
        return {"$font": {"family": unesc(m.group(1)), "weight": FONT_WEIGHT[m.group(2)],
                          "style": FONT_STYLE[m.group(3)]}}, True
    if t == "Ray":
        a = nums(enc)
        return {"$ray": [a[0:3], a[3:6]]}, True
    if t == "Faces":
        return {"$faces": flags(enc, FACES)}, True
    if t == "Axes":
        return {"$axes": flags(enc, AXES)}, True
    if t == "Content":
        body = strlit(enc)
        if body == "Content{SourceType=None}":
            return {"$content": {"source_type": 0}}, True
        m = re.fullmatch(r"Content\{SourceType=Uri, Uri=(.*)\}", body)
        if m:
            return {"$content": {"source_type": 1, "uri_hex": m.group(1).encode().hex()}}, True
    if t == "TweenInfo" and ENUMS:
        f = dict(part.split(":", 1) for part in strlit(enc).split(" "))
        return {"$tween_info": [num(f["Time"]), ENUMS["EasingStyle"][f["EasingStyle"]],
                                ENUMS["EasingDirection"][f["EasingDirection"]], int(f["RepeatCount"]),
                                f["Reverses"] == "True", num(f["DelayTime"])]}, True
    # PhysicalProperties, SecurityCapabilities: Rove derives these itself.
    return None, False


# Read as Roblox gives them but not constructor defaults: identity and ancestry are
# handled on their own, and these depend on the server they were measured on
# (its 800x600 viewport) or on per-instance identifiers.
SKIP = {"Name", "ClassName", "Parent", "UniqueId", "HistoryId", "SourceAssetId",
        "AbsoluteSize", "AbsolutePosition", "AbsoluteWindowSize", "ViewportSize",
        "DiagonalFieldOfView", "MaxAxisFieldOfView"}


def measured(paths):
    """(class, property) -> tagged JSON for every read Roblox answered."""
    out = {}
    for (cls, prop), row in sorted(read_rows(paths).items()):
        if not prop or row[2] != "ok" or prop in SKIP:
            continue
        value, known = tagged(row[3], row[4])
        if known:
            out[(cls, prop)] = value
    return out


def rust_str(s):
    return json.dumps(s, ensure_ascii=False)


def table(paths):
    rows = measured(paths)
    print("// Generated by tools/gen-instance-defaults.py from what a fresh Instance.new object")
    print("// reads on a Roblox server (see docs/property-defaults.md); do not edit.")
    print("// (class, property, default as Rove tagged JSON), sorted for binary search.")
    print("static INSTANCE_NEW_DEFAULTS: &[(&str, &str, &str)] = &[")
    for (cls, prop), value in sorted(rows.items()):
        text = json.dumps(value, separators=(",", ":"), ensure_ascii=False)
        print(f"    ({rust_str(cls)}, {rust_str(prop)}, {rust_str(text)}),")
    print("];")


def same(a, b):
    if isinstance(a, bool) or isinstance(b, bool):
        return a is b
    if isinstance(a, (int, float)) and isinstance(b, (int, float)):
        return a == b and math.copysign(1, a) == math.copysign(1, b)
    if isinstance(a, dict) and isinstance(b, dict):
        return a.keys() == b.keys() and all(same(a[k], b[k]) for k in a)
    if isinstance(a, list) and isinstance(b, list):
        return len(a) == len(b) and all(same(x, y) for x, y in zip(a, b))
    return a == b


def catalog(path, paths):
    """Bring the constructor catalog in line with the measurement: property values that
    read differently, the default Name, and the classes Roblox can create that the
    catalog lacks or that Roblox refuses to create."""
    text = open(path).read()
    data = json.loads(text)
    classes = data["classes"]
    rows = read_rows(paths)
    values = measured(paths)
    changed = 0
    for (cls, prop), row in rows.items():
        if prop:
            continue
        if row[2] != "err":
            continue
        message = unesc(row[4])
        entry = classes.get(cls)
        if "Unable to create" in message:
            if entry and entry.get("creatable"):
                entry["creatable"] = False
                changed += 1
            continue
        # Created only by threads with a capability, or only by Roblox's own scripts.
        if entry is None:
            entry = classes[cls] = {"parent": SUPERCLASS.get(cls, "Instance"), "creatable": False,
                                    "properties": {}}
        m = re.search(r"lacking capability (\w+)\)$", message)
        key, value = ("create_capability", m.group(1)) if m else ("create_error", message)
        if entry.get(key) != value:
            entry[key] = value
            changed += 1
    for (cls, prop), row in rows.items():
        if prop != "Name" or row[2] != "ok":
            continue
        entry = classes.get(cls)
        name = strlit(row[4])
        if entry is None:
            entry = classes[cls] = {"parent": SUPERCLASS.get(cls, "Instance"), "creatable": True,
                                    "name": name, "properties": {}}
            changed += 1
        elif entry.get("name", cls) != name:
            entry["name"] = name
            changed += 1
    for (cls, prop), value in values.items():
        entry = classes.get(cls)
        held = entry and entry.get("properties", {}).get(prop)
        # The catalog holds an asset address as its text; Rove reads it as Content.
        if held and "value" in held and held.get("type") != "Content" and not same(held["value"], value):
            held["value"] = value
            changed += 1
    out = json.dumps(data, separators=(",", ":"), ensure_ascii=False)
    open(path, "w").write(out + ("\n" if text.endswith("\n") else ""))
    print(changed, "catalog changes", file=sys.stderr)


SUPERCLASS = {}
ENUMS = {}


def load_enums():
    path = __import__("pathlib").Path(__file__).resolve().parent.parent / "vendor/roblox-player-scripts-745/API-Dump.json"
    for e in json.load(open(path))["Enums"]:
        ENUMS[e["Name"]] = {i["Name"]: i["Value"] for i in e["Items"]}


def read_rows(paths):
    rows = {}
    for path in paths:
        for line in open(path, encoding="utf-8", errors="replace"):
            parts = line.rstrip("\n").split("\t")
            if len(parts) != 6:
                continue
            rows[(parts[0], parts[1])] = parts
    return rows


if __name__ == "__main__":
    mode = sys.argv[1]
    if mode == "probe":
        probe(sys.argv[2], sys.argv[3], int(sys.argv[4]) if len(sys.argv) > 4 else 40)
    elif mode == "table":
        load_enums()
        table(sys.argv[2:])
    elif mode == "catalog":
        dump = load_dump(str(__import__("pathlib").Path(__file__).resolve().parent.parent
                             / "vendor/roblox-player-scripts-745/API-Dump.json"))
        SUPERCLASS.update({n: c.get("Superclass") for n, c in dump.items()})
        load_enums()
        catalog(sys.argv[2], sys.argv[3:])
    else:
        sys.exit("usage: probe DUMP OUTDIR [N] | table RB...")
