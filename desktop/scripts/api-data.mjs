// Builds src/lib/api-data.json for the editor's completions from:
//  - vendor/roblox-player-scripts-745/API-Dump.json (classes, members, enums)
//  - scripts/env-globals.txt (every global Rove's sandbox actually exposes;
//    regenerate it by listing getfenv(0)/getgenv() inside a Rove client)
import { readFileSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const here = dirname(fileURLToPath(import.meta.url));
const dump = JSON.parse(readFileSync(join(here, "../../vendor/roblox-player-scripts-745/API-Dump.json"), "utf8"));
const env = readFileSync(join(here, "env-globals.txt"), "utf8").trim().split("\n").map((l) => l.split("|"));

const tags = (x) => new Set((x.Tags || []).filter((t) => typeof t === "string"));
// Types as Luau writes them, for hover and parameter hints.
const PRIMITIVE = { bool: "boolean", double: "number", float: "number", int: "number", int64: "number", null: "()", void: "()", string: "string" };
const GROUP = { Objects: "{Instance}", Instances: "{Instance}", Array: "{any}", Dictionary: "{[string]: any}", Map: "{[string]: any}", Tuple: "...any", Variant: "any", Function: "(...any) -> ...any" };
const typeName = (t) => {
  if (!t) return "any";
  if (t.Category === "Enum") return `Enum.${t.Name}`;
  if (t.Category === "Primitive") return PRIMITIVE[t.Name] ?? t.Name;
  if (t.Category === "Group") return GROUP[t.Name] ?? t.Name;
  return t.Name;
};
const params = (m) => (m.Parameters || []).map((p) => `${p.Name}: ${typeName(p.Type)}${p.Default !== undefined && !typeName(p.Type).endsWith("?") ? "?" : ""}`).join(", ");
const security = (m) => (typeof m.Security === "string" ? m.Security : m.Security?.Read) || "None";
const classes = {};
const services = [];
for (const c of dump.Classes) {
  const t = tags(c);
  if (t.has("Service")) services.push(c.Name);
  // n: 1 when Instance.new can't make one (abstract classes and services).
  const members = t.has("NotCreatable") || t.has("Service") ? { s: c.Superclass, n: 1, p: [], f: [], e: [] } : { s: c.Superclass, p: [], f: [], e: [] };
  for (const m of c.Members) {
    const mt = tags(m);
    if (security(m) !== "None" || mt.has("Deprecated") || mt.has("Hidden") || mt.has("NotScriptable")) continue;
    // p: [name, class or type name, read-only?]; f: [name, return type, "a: T, b: U?", yields?]; e: [name, parameters]
    if (m.MemberType === "Property") members.p.push(mt.has("ReadOnly") ? [m.Name, m.ValueType?.Category === "Class" ? m.ValueType.Name : typeName(m.ValueType), 1] : [m.Name, m.ValueType?.Category === "Class" ? m.ValueType.Name : typeName(m.ValueType)]);
    else if (m.MemberType === "Function") members.f.push(mt.has("Yields") || mt.has("CanYield") ? [m.Name, m.ReturnType?.Category === "Class" ? m.ReturnType.Name : typeName(m.ReturnType), params(m), 1] : [m.Name, m.ReturnType?.Category === "Class" ? m.ReturnType.Name : typeName(m.ReturnType), params(m)]);
    else if (m.MemberType === "Event") members.e.push([m.Name, params(m)]);
  }
  classes[c.Name] = members;
}
const enums = {};
for (const e of dump.Enums || []) {
  const t = tags(e);
  if (t.has("Deprecated")) continue;
  enums[e.Name] = e.Items.filter((i) => !tags(i).has("Deprecated")).map((i) => i.Name);
}
const globals = {};
for (const [name, type] of env) {
  if (!name || name.startsWith("_") && name !== "_G") continue;
  globals[name] = type;
}
const out = { services: services.sort(), classes, enums, globals };
writeFileSync(join(here, "../src/lib/api-data.json"), JSON.stringify(out));
console.log(`classes ${Object.keys(classes).length}, services ${services.length}, enums ${Object.keys(enums).length}, globals ${Object.keys(globals).length}`);
