//! Identity and UI access for this process's own runtime.
use super::world::{self, WorldRef};
use mlua::{Lua, MultiValue, Value, Variadic};
use std::rc::Rc;

pub(super) fn install(lua: &Lua, world: &WorldRef) -> mlua::Result<()> {
    install_pointer_encoding(lua)?;
    let globals = lua.globals();
    let identify = lua.create_function(|lua, args: Variadic<Value>| {
        if let (Some(Value::String(scope)), Some(Value::String(nonce))) = (args.first(), args.get(1))
        {
            if let Some(token) =
                super::source_helpers::source_crypto::scoped_integrity_token(scope.as_bytes().as_ref(), nonce.as_bytes().as_ref())
            {
                return Ok(MultiValue::from_vec(vec![Value::String(lua.create_string(token)?)]));
            }
        }
        Ok(MultiValue::from_vec(vec![
            Value::String(lua.create_string(crate::EXECUTOR_NAME)?),
            Value::String(lua.create_string(crate::EXECUTOR_VERSION)?),
        ]))
    })?;
    super::closures::mark_executor_closure(lua, &identify)?;
    super::closures::set_cname(lua, &identify, "identifyexecutor")?;
    globals.set("identifyexecutor", identify.clone())?;
    globals.set("getexecutorname", identify)?;
    // The hardware identifier executors expose; the same value request()
    // sends in its Rove-Fingerprint header (a SHA-256 digest, nothing raw).
    let hwid = lua.create_function(|_, ()| Ok(crate::executor_identity::fingerprint()))?;
    super::closures::mark_executor_closure(lua, &hwid)?;
    super::closures::set_cname(lua, &hwid, "gethwid")?;
    globals.set("gethwid", hwid)?;
    let world = Rc::downgrade(world);
    let gethui = lua.create_function(move |lua, ()| {
        let world = world
            .upgrade()
            .ok_or_else(|| mlua::Error::RuntimeError("runtime world is unavailable".into()))?;
        world::ensure_hidden_ui_container(lua, &world)
    })?;
    super::closures::mark_executor_closure(lua, &gethui)?;
    // Name the closure "gethui" explicitly (like identifyexecutor/gethwid above).
    // Without this, name_unnamed fills the debug name from the FIRST global it is
    // bound to — "get_hidden_gui" — so debug.info(gethui,"n") leaked an internal
    // snake_case name no real executor reports, a fingerprint tell. The
    // get_hidden_gui global alias stays (Myriad depends on it); only the
    // closure's reported name is pinned to "gethui".
    super::closures::set_cname(lua, &gethui, "gethui")?;
    globals.set("get_hidden_gui", gethui.clone())?;
    globals.set("gethui", gethui)?;
    Ok(())
}

/// Roblox's Luau shows pointers in `tostring` ("table: 0x…", functions,
/// threads, userdata, buffers) through `lua_encodepointer`, keyed per VM
/// with `lua_setpointerencodekey`: a four-round Feistel permutation of the
/// address (its client calls it for every value it prints; a real server
/// prints "table: 0xe4d39807927ecd51", and two tables made one after the
/// other have unrelated numbers). Without a key the permutation is the
/// identity, so Rove printed raw heap addresses ("table: 0x000005d5565691b0",
/// each new table 48 bytes below the last). sUNC reads two fresh tables'
/// addresses and sends what it measures with its result handshake; the game
/// server refuses a client whose tables print as consecutive addresses.
/// A fresh random key per VM, as on Roblox, keeps every value's text stable
/// and distinct while hiding the addresses.
fn install_pointer_encoding(lua: &Lua) -> mlua::Result<()> {
    let mut seed = [0u8; 32];
    rove_client_core::entropy::fill(&mut seed)
        .map_err(|_| mlua::Error::RuntimeError("pointer encoding could not read host entropy".into()))?;
    let word = |i: usize| u64::from_le_bytes(seed[i * 8..i * 8 + 8].try_into().expect("eight bytes"));
    let (a, b, c, d) = (word(0), word(1), word(2), word(3));
    // Luau treats (1, 0, 0, 0) and (0, 1, 0, 0) as "no encoding"; 256 random
    // bits never land there, but never install an identity key either.
    let (a, b) = if c == 0 && d == 0 && ((a == 1 && b == 0) || (a == 0 && b == 1)) { (a ^ 2, b) } else { (a, b) };
    unsafe {
        lua.exec_raw::<()>((), |state| {
            mlua::ffi::lua_setpointerencodekey(state, a, b, c, d);
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::cell::RefCell;

    fn setup() -> (Lua, WorldRef) {
        let world = Rc::new(RefCell::new(world::World::from_snapshot(&json!({
            "version":1,"sequence":0,"nodes":[{"id":"game","class_name":"DataModel","name":"Game","properties":{}}]
        }), None).unwrap()));
        let lua = Lua::new();
        super::super::install_bindings(&lua, &world).unwrap();
        (lua, world)
    }

    #[test]
    fn tostring_hides_heap_addresses_like_roblox() {
        // A Roblox server prints `tostring({})` as "table: 0x" and sixteen
        // hex digits of an encoded address (ground truth: oc-luau, 5 Dec 2026,
        // "table: 0xe4d39807927ecd51"); consecutive tables are not 48 bytes
        // apart there, as raw Luau heap addresses are.
        let (lua, _world) = setup();
        let ok: bool = lua
            .load(
                r#"
            local function hex(v)
                local s = tostring(v)
                local digits = s:match("^%a+: 0x(%x+)$")
                assert(digits and #digits == 16 and digits == digits:lower(), s)
                return digits
            end
            local values = {}
            for i = 1, 16 do values[i] = {} end
            values[17] = function() end
            values[18] = coroutine.create(print)
            values[19] = newproxy()
            values[20] = buffer.create(4)
            local seen, high = {}, 0
            for i, v in values do
                local digits = hex(v)
                assert(hex(v) == digits, "stable text")
                assert(not seen[digits], "distinct text")
                seen[digits] = true
                if tonumber(digits:sub(1, 8), 16) ~= 0 then high += 1 end
            end
            -- Raw addresses on this host are below 2^47: their top 32 bits
            -- are small, the same for neighbours, and neighbours differ by
            -- the allocator's block size.
            local same_stride = 0
            for i = 2, 16 do
                local a = tonumber(hex(values[i - 1]):sub(9), 16)
                local b = tonumber(hex(values[i]):sub(9), 16)
                if math.abs(a - b) <= 4096 then same_stride += 1 end
            end
            return high >= 15 and same_stride <= 2
        "#,
            )
            .eval()
            .unwrap();
        assert!(ok);
    }

    #[test]
    fn gethwid_is_the_fingerprint_request_sends() {
        let (lua, _world) = setup();
        let (hwid, native): (String, bool) = lua
            .load("return gethwid(), iscclosure(gethwid) and isexecutorclosure(gethwid)")
            .eval()
            .unwrap();
        assert_eq!(hwid, crate::executor_identity::fingerprint());
        assert!(native);
        assert!(!hwid.is_empty());
    }

    #[test]
    fn each_runtime_gets_its_own_pointer_key() {
        let (one, _w1) = setup();
        let (two, _w2) = setup();
        let encode = |lua: &Lua| unsafe {
            lua.exec_raw::<String>((), |state| {
                let value = mlua::ffi::lua_encodepointer(state, 0x0000_1234_5678_9ab0) as u64;
                let text = format!("{value:016x}");
                mlua::ffi::lua_pushlstring(state, text.as_ptr().cast(), text.len());
            })
            .unwrap()
        };
        let (a, b) = (encode(&one), encode(&two));
        assert_ne!(a, "0000123456789ab0");
        assert_ne!(a, b);
    }

    #[test]
    fn identity_reports_this_runtime_and_alias_retains_both_returns() {
        let (lua, _world) = setup();
        let (name, version, alias): (String, String, bool) = lua.load(
            "local name, version = getexecutorname(); return name, version, identifyexecutor == getexecutorname"
        ).eval().unwrap();
        assert_eq!(name, "rove");
        assert_eq!(version, "1.00");
        // Luarmor's executor guide: request()'s User-Agent is Name/Version.
        assert_eq!(crate::EXECUTOR_USER_AGENT, format!("Rove/{version}"));
        assert_eq!(name, "rove");
        assert!(alias);
    }

    #[test]
    fn scoped_token_is_keyed_and_invisible_to_ordinary_callers() {
        let (lua, _world) = setup();
        // Ordinary calls (anything that is not the scope) still return the name pair.
        let (name, version): (String, String) =
            lua.load("return identifyexecutor('not the scope', 123)").eval().unwrap();
        assert_eq!(name, "rove");
        assert_eq!(version, "1.00");
        // The scope is 24 bytes; feed it with a known nonce and check the keyed token.
        let token: String = lua
            .load(
                "local s = string.char(0x0b,0x95,0xee,0xa4,0xf5,0x3a,0x55,0xd0,0x56,0x7e,0x35,0xb9,\
                 0xff,0xd1,0xc1,0x79,0xce,0xde,0x2b,0xb8,0x9a,0x4d,0x65,0x3e)\n\
                 return (identifyexecutor(s, 'rove-selfcheck'))",
            )
            .eval()
            .unwrap();
        assert_eq!(token, "a3ea48bb6e05c863c63e3b629796b4735ae1e3710991346932b3277e4c6258ee");
    }

    #[test]
    fn ui_root_is_stable_accepts_real_children_and_is_session_local() {
        let (lua, _world) = setup();
        assert!(lua
            .load(
                r#"
            local root = gethui()
            assert(root == gethui() and root:IsA("Folder"))
            local screen = Instance.new("ScreenGui")
            screen.Name = "CompatibilityPanel"
            screen.Parent = root
            return root:FindFirstChild("CompatibilityPanel") == screen
                and screen:IsDescendantOf(game)
        "#
            )
            .eval::<bool>()
            .unwrap());
        let (other, _other_world) = setup();
        assert!(other
            .load("return gethui():FindFirstChild('CompatibilityPanel') == nil")
            .eval::<bool>()
            .unwrap());
    }

    #[test]
    fn gethui_reports_its_name_as_gethui_not_the_internal_alias() {
        // An anti-cheat that reads debug.info(gethui,"n") must see "gethui",
        // the name real executors report — not the internal "get_hidden_gui"
        // alias. Both globals point at the same closure; only the reported name
        // matters here.
        let (lua, _world) = setup();
        let name: String = lua
            .load("return debug.info(gethui, 'n')")
            .eval()
            .unwrap();
        assert_eq!(name, "gethui");
        // The get_hidden_gui alias still resolves to the same closure (Myriad).
        assert!(lua
            .load("return get_hidden_gui == gethui")
            .eval::<bool>()
            .unwrap());
    }
}
