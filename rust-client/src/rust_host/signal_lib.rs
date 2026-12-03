//! The executor `Signal` library: `Signal.new()` makes a script-side event
//! with Connect, Once, Wait, Fire and DisconnectAll (Myriad's "Native signal
//! library" test). Handlers run on their own threads through task.spawn,
//! like RBXScriptSignal handlers; Wait suspends the calling thread until the
//! next Fire and returns its arguments.

use mlua::{Function, Lua, Table};

const SIGNAL_LUAU: &str = r#"
local spawn, running, yield = task.spawn, coroutine.running, coroutine.yield
local find, remove, clone, clear = table.find, table.remove, table.clone, table.clear
local error, type, setmetatable = error, type, setmetatable

local handlers = setmetatable({}, { __mode = "k" }) -- signal -> {connection}
local state = setmetatable({}, { __mode = "k" })    -- connection -> {signal, fn}

local Connection = {}
local ConnectionMeta = { __index = Connection, __metatable = "The metatable is locked", __type = "SignalConnection" }
function ConnectionMeta.__tostring() return "Connection" end

function Connection:Disconnect()
    local entry = state[self]
    if not entry or not rawget(self, "Connected") then return end
    rawset(self, "Connected", false)
    local list = handlers[entry.signal]
    local at = list and find(list, self)
    if at then remove(list, at) end
end
Connection.Destroy = Connection.Disconnect

local Signal = {}
local SignalMeta = { __index = Signal, __metatable = "The metatable is locked", __type = "Signal" }
function SignalMeta.__tostring() return "Signal" end

local function connect(self, fn, once)
    local list = handlers[self]
    if not list then error("Expected ':' not '.' calling member function Connect", 3) end
    if type(fn) ~= "function" then error("Attempt to connect failed: Passed value is not a function", 3) end
    local connection = setmetatable({ Connected = true }, ConnectionMeta)
    local entry = { signal = self, fn = fn }
    if once then
        entry.fn = function(...)
            connection:Disconnect()
            return fn(...)
        end
    end
    state[connection] = entry
    list[#list + 1] = connection
    return connection
end

function Signal:Connect(fn) return connect(self, fn, false) end
function Signal:Once(fn) return connect(self, fn, true) end

function Signal:Wait()
    if not handlers[self] then error("Expected ':' not '.' calling member function Wait", 2) end
    local thread = running()
    connect(self, function(...) spawn(thread, ...) end, true)
    return yield()
end

function Signal:Fire(...)
    local list = handlers[self]
    if not list then error("Expected ':' not '.' calling member function Fire", 2) end
    for _, connection in clone(list) do
        local entry = state[connection]
        if entry and rawget(connection, "Connected") then spawn(entry.fn, ...) end
    end
end

function Signal:DisconnectAll()
    local list = handlers[self]
    if not list then error("Expected ':' not '.' calling member function DisconnectAll", 2) end
    for _, connection in list do rawset(connection, "Connected", false) end
    clear(list)
end
Signal.Destroy = Signal.DisconnectAll

local library = {}
function library.new()
    local signal = setmetatable({}, SignalMeta)
    handlers[signal] = {}
    return signal
end
table.freeze(Signal)
table.freeze(Connection)
return table.freeze(library)
"#;

pub(super) fn install(lua: &Lua) -> mlua::Result<()> {
    // Handlers run through the scheduler's task.spawn (absent in bare test VMs).
    let has_task = lua.globals().get::<Option<Table>>("task")?.is_some_and(|task| task.contains_key("spawn").unwrap_or(false));
    if !has_task {
        return Ok(());
    }
    let chunk: Function = lua.load(SIGNAL_LUAU).set_name("=Signal").into_function()?;
    // Marks every prototype in the chunk, so its functions are executor closures.
    super::closures::mark_executor_closure(lua, &chunk)?;
    let library: Table = chunk.call(())?;
    lua.globals().set("Signal", library)
}
