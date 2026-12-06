//! Expected values come from the same calls on a Roblox server (Open Cloud Luau
//! execution, 6 Dec 2026).
use super::super::{gui, scheduler, source_helpers, world};
use mlua::Lua;
use serde_json::{json, Value as Json};
use std::{cell::RefCell, rc::Rc};

fn runtime() -> (Lua, world::WorldRef, scheduler::SchedulerRef) {
    let snapshot = json!({"version":1,"sequence":1,"local_player":"player",
        "display":{"size":[800,600],"device_insets":[0,0,0,0],"core_insets":[0,0,0,0]},
        "services":{"Workspace":"ws","Players":"players","ReplicatedStorage":"rs"},
        "nodes":[
            {"id":"game","class_name":"DataModel","name":"game","parent":null,"properties":{}},
            {"id":"ws","class_name":"Workspace","name":"Workspace","parent":"game","properties":{}},
            {"id":"rs","class_name":"ReplicatedStorage","name":"ReplicatedStorage","parent":"game","properties":{}},
            {"id":"players","class_name":"Players","name":"Players","parent":"game","properties":{}},
            {"id":"player","class_name":"Player","name":"tester","parent":"players","properties":{}},
            {"id":"pg","class_name":"PlayerGui","name":"PlayerGui","parent":"player","properties":{}}
        ]});
    let ctx = Rc::new(RefCell::new(world::World::from_snapshot(&snapshot, None).unwrap()));
    let lua = Lua::new();
    let scheduler = Rc::new(RefCell::new(scheduler::Scheduler::new()));
    lua.set_app_data(scheduler.clone());
    scheduler::install(&lua, &scheduler).unwrap();
    super::super::install_bindings(&lua, &ctx).unwrap();
    (lua, ctx, scheduler)
}

fn eval(lua: &Lua, source: &str) -> String {
    lua.load(source).eval::<String>().unwrap_or_else(|e| panic!("{e}\n{source}"))
}

const SHOW: &str = r###"
local function show(v)
  if type(v) == "table" then
    local keys = {}
    for k, x in pairs(v) do table.insert(keys, typeof(k) .. ":" .. tostring(k) .. "=" .. typeof(x) .. ":" .. tostring(x)) end
    table.sort(keys)
    return "{" .. table.concat(keys, ", ") .. "}"
  end
  return typeof(v) .. ":" .. tostring(v)
end
local function try(f, ...)
  local ok, a = pcall(f, ...)
  if ok then return "OK " .. show(a) end
  return "ERR " .. tostring(a)
end
"###;

#[test]
fn style_rule_stores_properties_like_roblox() {
    let (lua, ctx, _) = runtime();
    source_helpers::install(&lua, &ctx).unwrap();
    let out = eval(&lua, &format!("{SHOW}{}", r###"
local r = Instance.new("StyleRule")
local o = {}
local function add(s) o[#o + 1] = s end
r:SetProperty("BackgroundColor3", Color3.new(1, 0, 0))
add(try(function() return r:GetProperty("BackgroundColor3") end))
add(try(function() return r:GetProperty("Size") end))
add(try(function() return r:GetProperties() end))
r:SetProperties({Size = UDim2.new(1, 0, 0, 50), TextSize = 20})
add(try(function() return r:GetProperties() end))
r:SetProperty("BackgroundColor3", "$Primary")
r:SetProperty("Bogus", 5)
r:SetProperty("TextSize", nil)
r:SetProperty(5, 1)
add(try(function() return r:GetProperties() end))
add(try(function() return r:SetProperty() end))
add(try(function() return r:GetProperty() end))
add(try(function() return r:SetProperties(5) end))
add(try(function() return r:SetProperties() end))
add(try(function() return r:SetProperties({1, 2}) end))
add(try(function() return r:SetProperties({Visible = false, [1] = 3}) end))
r:SetProperties({})
r:SetProperty("Parent", workspace)
r:SetProperty("Font", Enum.Font.Arial)
add(try(function() return r:GetProperties() end))
r:SetProperties({A = 1, B = workspace, C = {1}, D = function() end})
add(try(function() return r:GetProperties() end))
local copy = r:Clone()
add(try(function() return copy:GetProperty("A") end))
return table.concat(o, "\n")
"###));
    assert_eq!(
        out,
        [
            "OK Color3:1, 0, 0",
            "OK nil:nil",
            "OK {string:BackgroundColor3=Color3:1, 0, 0}",
            "OK {string:Size=UDim2:{1, 0}, {0, 50}, string:TextSize=number:20}",
            "OK {string:5=number:1, string:BackgroundColor3=string:$Primary, string:Bogus=number:5, string:Size=UDim2:{1, 0}, {0, 50}}",
            "ERR Argument 1 missing or nil",
            "ERR Argument 1 missing or nil",
            "ERR Unable to cast double to Dictionary",
            "ERR Argument 1 missing or nil",
            "ERR Unable to cast Array to Dictionary",
            "ERR Unable to cast Array to Dictionary",
            "OK {string:Font=EnumItem:Enum.Font.Arial}",
            "OK {string:A=number:1}",
            "OK number:1",
        ]
        .join("\n")
    );
    let warnings: Vec<String> = source_helpers::drain_console(&lua).into_iter().map(|(_, text)| text).collect();
    for kind in ["Instance", "Array", "Function"] {
        let text = format!("Type `{kind}` is not supported as a StyleRule property value");
        assert!(warnings.iter().any(|w| w.contains(&text)), "{warnings:?}");
    }
}

#[test]
fn style_sheet_lists_rules_by_index_like_roblox() {
    let (lua, ctx, sched) = runtime();
    source_helpers::install(&lua, &ctx).unwrap();
    let out = eval(&lua, r###"
local function names(sheet) local n = {} for i, v in ipairs(sheet:GetStyleRules()) do n[i] = v.Name end return table.concat(n, ",") end
local function rule(name) local r = Instance.new("StyleRule") r.Name = name return r end
local o = {}
changes = 0
local ss = Instance.new("StyleSheet")
ss.StyleRulesChanged:Connect(function() changes += 1 end)
local a, b = rule("A"), rule("B")
ss:SetStyleRules({a, b})
o[#o + 1] = names(ss) .. " " .. tostring(a.Parent == ss)
ss:InsertStyleRule(rule("C"))
o[#o + 1] = names(ss)
ss:InsertStyleRule(rule("D"), 2)
ss:InsertStyleRule(rule("E"), 99)
ss:InsertStyleRule(rule("F"), 0)
o[#o + 1] = names(ss)
rule("G").Parent = ss
o[#o + 1] = names(ss)
-- Rules already parented do not rejoin the list; dropped ones are unparented.
local s2 = Instance.new("StyleSheet")
local r1, r2, r3 = rule("R1"), rule("R2"), rule("R3")
r1.Parent = s2; r2.Parent = s2
s2:SetStyleRules({r3, r2})
o[#o + 1] = names(s2) .. " " .. tostring(r1.Parent) .. " " .. tostring(r2.Parent == s2)
o[#o + 1] = select(2, pcall(function() s2:SetStyleRules({workspace}) end))
o[#o + 1] = select(2, pcall(function() s2:SetStyleRules(5) end))
o[#o + 1] = select(2, pcall(function() s2:InsertStyleRule(workspace) end))
o[#o + 1] = select(2, pcall(function() s2:InsertStyleRule() end))
-- Nested rules: a StyleRule keeps its own list.
local nested = rule("N"); nested.Parent = a
o[#o + 1] = #a:GetStyleRules() .. " " .. a:GetStyleRules()[1].Name
-- Derives
local base = Instance.new("StyleSheet"); base.Name = "Base"
ss:SetDerives({base})
local d = ss:FindFirstChildOfClass("StyleDerive")
o[#o + 1] = d.Name .. " " .. tostring(d.StyleSheet == base) .. " " .. #ss:GetDerives() .. " " .. tostring(ss:GetDerives()[1] == base)
return table.concat(o, "\n")
"###);
    assert_eq!(
        out,
        [
            "A,B true",
            "A,C,B",
            "A,C,F,B,D,E",
            "A,C,F,G,B,D,E",
            "R3 nil true",
            "Expected StyleRule at index 0, got Workspace",
            "Expected table argument, got number",
            "InsertStyleRule(): Expected StyleRule, got nil",
            "Argument 1 missing or nil",
            "1 N",
            "Derive from Base true 1 true",
        ]
        .join("\n")
    );
    let warnings = source_helpers::drain_console(&lua);
    assert!(warnings.iter().any(|(_, w)| w.contains("Unparenting existing styles in SetStyles().")));
    scheduler::step(&lua, &sched, std::time::Instant::now(), std::time::Duration::from_millis(50));
    assert!(lua.globals().get::<i64>("changes").unwrap() >= 5);
}

#[test]
fn selector_errors_match_roblox() {
    let (lua, _ctx, _) = runtime();
    let out = eval(&lua, r###"
local loose = Instance.new("StyleRule")
loose.Selector = "*"
local o = {"loose=" .. loose.SelectorError}
local sheet = Instance.new("StyleSheet"); sheet.Parent = game:GetService("ReplicatedStorage")
local r = Instance.new("StyleRule"); r.Parent = sheet
for _, s in ipairs({"Frame", ".Tag", "#Name", "Frame > TextLabel", ">> Frame", "TextLabel, Frame", ".Primary .Big",
    "ScreenGui TextButton", "*", "textbutton", "TextButton:NonDefault", "TextButton:Hover", "Frame::UICorner", ""}) do
  r.Selector = s
  o[#o + 1] = s .. "=" .. r.SelectorError
end
return table.concat(o, "\n")
"###);
    assert_eq!(
        out,
        [
            "loose=",
            "Frame=",
            ".Tag=",
            "#Name=",
            "Frame > TextLabel=",
            ">> Frame=",
            "TextLabel, Frame=",
            ".Primary .Big=",
            "ScreenGui TextButton=Matching more than one class on the same element is impossible",
            "*=Expected a selector part, but found nothing.",
            "textbutton=No class named `textbutton` exists",
            "TextButton:NonDefault=Unknown state `NonDefault`",
            "TextButton:Hover=",
            "Frame::UICorner=",
            "=Selector was invalid, but no error message was generated.",
        ]
        .join("\n")
    );
}

const TREE: &str = r###"
local sheet = Instance.new("StyleSheet")
sheet.Parent = game:GetService("ReplicatedStorage")
local function rule(sel, props, parent, pri)
  local r = Instance.new("StyleRule"); r.Selector = sel; if pri then r.Priority = pri end
  r:SetProperties(props); r.Parent = parent or sheet; return r
end
local sg = Instance.new("ScreenGui"); sg.Name = "SG"; sg.Parent = game:GetService("Players").tester.PlayerGui
local link = Instance.new("StyleLink"); link.StyleSheet = sheet; link.Parent = sg
local holder = Instance.new("Frame"); holder.Name = "Holder"; holder.Parent = sg
local a = Instance.new("Frame"); a.Name = "A"; a.Parent = holder
local d = Instance.new("TextButton"); d.Name = "D"; d.Parent = a; d:AddTag("Primary"); d:AddTag("Big")
"###;

#[test]
fn get_styled_follows_roblox_selectors_and_precedence() {
    let (lua, _ctx, _) = runtime();
    // Each selector alone gives Rotation = its index; which of D, A, Holder it reaches is
    // what Roblox's GetStyled said for the same tree.
    let out = eval(&lua, &format!("{TREE}{}", r###"
local sels = {"#Holder TextButton", "#Holder >> TextButton", "#Holder > Frame > TextButton", "Frame > TextButton",
  "ScreenGui >> TextButton", ".Primary.Big", ".Primary .Big", "TextButton#D", "#D.Primary", "GuiObject", "GuiButton",
  "TextButton:Hover", "TextButton:NonDefault", "Frame >> .Primary", "#SG >> #D", "#D, #A", "#d", ".primary",
  ">> TextButton", "> TextButton", "> Frame", "Instance", "TextButton::UICorner"}
local rules = {}
for i, s in ipairs(sels) do rules[i] = rule(s, {}) end
local o = {}
for i, s in ipairs(sels) do
  for _, r in ipairs(rules) do r:SetProperties({}) end
  rules[i]:SetProperties({Rotation = i})
  o[#o + 1] = s .. " " .. d:GetStyled("Rotation") .. " " .. a:GetStyled("Rotation") .. " " .. holder:GetStyled("Rotation")
end
return table.concat(o, "\n")
"###));
    assert_eq!(
        out,
        [
            "#Holder TextButton 0 0 0",
            "#Holder >> TextButton 2 0 0",
            "#Holder > Frame > TextButton 3 0 0",
            "Frame > TextButton 4 0 0",
            "ScreenGui >> TextButton 5 0 0",
            ".Primary.Big 6 0 0",
            ".Primary .Big 7 0 0",
            "TextButton#D 8 0 0",
            "#D.Primary 9 0 0",
            "GuiObject 10 10 10",
            "GuiButton 11 0 0",
            "TextButton:Hover 0 0 0",
            "TextButton:NonDefault 13 0 0",
            "Frame >> .Primary 14 0 0",
            "#SG >> #D 15 0 0",
            "#D, #A 16 16 0",
            "#d 0 0 0",
            ".primary 0 0 0",
            ">> TextButton 19 0 0",
            "> TextButton 0 0 0",
            "> Frame 0 0 21",
            "Instance 22 22 22",
            "TextButton::UICorner 0 0 0",
        ]
        .join("\n")
    );
}

#[test]
fn style_cascade_priority_tokens_derives_and_set_values() {
    let (lua, _ctx, _) = runtime();
    let out = eval(&lua, &format!("{TREE}{}", r###"
local o = {}
local function add(...) local t = table.pack(...) for i = 1, t.n do t[i] = tostring(t[i]) end o[#o + 1] = table.concat(t, " ") end
-- Later rules win at equal priority; a higher priority wins over order.
local z = Instance.new("TextLabel"); z.Name = "Z"; z.Parent = sg; z:AddTag("T")
rule("#Z", {TextSize = 11}); rule(".T", {TextSize = 22}); local last = rule("TextLabel", {TextSize = 33})
add("order", z:GetStyled("TextSize"))
last.Priority = -1
add("priority", z:GetStyled("TextSize"))
-- Tokens come from the sheet's attributes or a derived sheet's.
-- A sheet outside the DataModel does nothing (checked: its rules, tokens and derives).
local loose = Instance.new("StyleSheet"); loose:SetAttribute("Loose", 6); rule("TextLabel", {LayoutOrder = 9}, loose)
local looseDerive = Instance.new("StyleDerive"); looseDerive.StyleSheet = loose; looseDerive.Parent = sheet
rule("TextLabel", {Rotation = "$Loose"})
add("loose", z:GetStyled("LayoutOrder"), z:GetStyled("Rotation"))
local tokens = Instance.new("StyleSheet"); tokens:SetAttribute("Chip", Color3.new(0, 0, 0.5))
tokens.Parent = game:GetService("ReplicatedStorage")
local derive = Instance.new("StyleDerive"); derive.StyleSheet = tokens; derive.Parent = sheet
sheet:SetAttribute("Trans", 0.4)
rule("TextLabel", {TextColor3 = "$Chip", BackgroundTransparency = "$Trans", TextStrokeColor3 = "$Missing"})
add("tokens", z:GetStyled("TextColor3"), string.format("%.3f", z:GetStyled("BackgroundTransparency")), z:GetStyled("TextStrokeColor3"))
-- Derived sheets' rules come first, so the sheet's own rule wins.
rule("Frame", {BorderSizePixel = 77, LayoutOrder = 4}, tokens)
rule("Frame", {LayoutOrder = 5})
add("derive", a:GetStyled("BorderSizePixel"), a:GetStyled("LayoutOrder"))
-- Nested rules: no combinator merges with what the parent matched (a child class replaces
-- the parent's), so only Holder's own TextSize rule would apply here.
local outer = rule("#Holder", {})
rule("TextButton", {TextSize = 44}, outer)
rule("> Frame", {ZIndex = 6}, outer)
add("nested", d:GetStyled("TextSize"), a:GetStyled("ZIndex"), holder:GetStyled("ZIndex"))
-- A value that differs from the default is not styled; back at the default it is again.
rule("Frame", {BackgroundColor3 = Color3.new(1, 0, 0)})
local e = Instance.new("Frame"); e.BackgroundColor3 = Color3.new(0, 0, 1); e.Parent = holder
add("set", e:GetStyled("BackgroundColor3"), e.BackgroundColor3)
e.BackgroundColor3 = Color3.fromRGB(163, 162, 165)
add("default again", e:GetStyled("BackgroundColor3"), e.BackgroundColor3)
-- Name is not styled, unknown properties are errors, Transparency is BackgroundTransparency.
rule("Frame", {Name = "Renamed", Visible = false, Transparency = 0.5})
add("misc", a.Name, a:GetStyled("Name"), a:GetStyled("Visible"), a.Visible, a:GetStyled("BackgroundTransparency"))
add(pcall(function() return a:GetStyled("Bogus") end))
add(pcall(function() return a:GetStyled() end))
-- A link styles its parent and the parent's descendants only.
local inner = Instance.new("Frame"); inner.Parent = a
local s2 = Instance.new("StyleSheet"); s2.Parent = game:GetService("ReplicatedStorage"); rule("Frame", {BorderSizePixel = 33}, s2)
local l2 = Instance.new("StyleLink"); l2.StyleSheet = s2; l2.Parent = a
add("scope", holder:GetStyled("BorderSizePixel"), a:GetStyled("BorderSizePixel"), inner:GetStyled("BorderSizePixel"))
return table.concat(o, "\n")
"###));
    assert_eq!(
        out,
        [
            "order 33",
            "priority 22",
            "loose 0 0",
            "tokens 0, 0, 0.5 0.400 0, 0, 0",
            "derive 77 5",
            "nested 8 6 1",
            "set 0, 0, 1 0, 0, 1",
            "default again 1, 0, 0 0.639216, 0.635294, 0.647059",
            "misc A A false true 0.5",
            "false GetStyled(): No such property named `Bogus`",
            "false Argument 1 missing or nil",
            "scope 77 33 33",
        ]
        .join("\n")
    );
}

fn gui_entry(frame: &Json, name: &str) -> Json {
    frame["gui"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["name"] == name)
        .cloned()
        .unwrap_or_else(|| panic!("no {name} in {frame}"))
}

#[test]
fn renderer_draws_styled_values_and_styled_corners() {
    let (lua, ctx, _) = runtime();
    lua.load(r###"
local sheet = Instance.new("StyleSheet"); sheet.Parent = game:GetService("ReplicatedStorage")
local tokens = Instance.new("StyleSheet"); tokens:SetAttribute("Chip", Color3.new(0, 0, 0)); tokens.Parent = sheet
local derive = Instance.new("StyleDerive"); derive.StyleSheet = tokens; derive.Parent = sheet
local function rule(sel, props) local r = Instance.new("StyleRule"); r.Selector = sel; r:SetProperties(props); r.Parent = sheet end
rule(".InfoChip", {BackgroundColor3 = "$Chip", BackgroundTransparency = 0.5, Size = UDim2.fromOffset(120, 40)})
rule(".RoundedPill::UICorner", {CornerRadius = UDim.new(0.5, 0)})
local sg = Instance.new("ScreenGui"); sg.Parent = game:GetService("Players").tester.PlayerGui
local link = Instance.new("StyleLink"); link.StyleSheet = sheet; link.Parent = sg
local chip = Instance.new("Frame"); chip.Name = "Chip"; chip:AddTag("InfoChip"); chip:AddTag("RoundedPill"); chip.Parent = sg
local plain = Instance.new("Frame"); plain.Name = "Plain"; plain.Size = UDim2.fromOffset(10, 10); plain.Parent = sg
"###)
    .exec()
    .unwrap();
    let frame = gui::render_view(&ctx, false).unwrap();
    let chip = gui_entry(&frame, "Chip");
    assert_eq!(chip["background"], json!({"$color3":[0.0,0.0,0.0]}), "{chip}");
    assert_eq!(chip["backgroundTransparency"], json!(0.5));
    assert_eq!(chip["box"][2], json!(120.0));
    assert_eq!(chip["box"][3], json!(40.0));
    assert_eq!(chip["cornerRadius"], json!(20.0));
    let plain = gui_entry(&frame, "Plain");
    assert_ne!(plain["background"], json!({"$color3":[0.0,0.0,0.0]}));
    assert!(plain.get("cornerRadius").is_none());
    // Lua reads stay unstyled, as on Roblox.
    let read: String = lua
        .load("local c = game:GetService('Players').tester.PlayerGui.ScreenGui.Chip return tostring(c.BackgroundTransparency) .. ' ' .. tostring(c.Size)")
        .eval()
        .unwrap();
    assert_eq!(read, "0 {0, 0}, {0, 0}");
    // A value set by a script beats the style in the drawing too.
    lua.load("game:GetService('Players').tester.PlayerGui.ScreenGui.Chip.BackgroundTransparency = 0.2").exec().unwrap();
    let frame = gui::render_view(&ctx, false).unwrap();
    let chip = gui_entry(&frame, "Chip");
    let transparency = chip["backgroundTransparency"].as_f64().unwrap();
    assert!((transparency - 0.2).abs() < 1e-6, "{chip}");
}
