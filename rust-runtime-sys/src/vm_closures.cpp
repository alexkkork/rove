// Layout-sensitive closure operations on the pinned local Luau VM.
// This is compiled into Luau.VM beside the exact headers for this checkout.
#include "lua.h"
#include "lualib.h"
#include "lapi.h"
#include "lstate.h"
#include "lfunc.h"
#include "lgc.h"
#include "lstring.h"
#include "lmem.h"
#include "ltm.h"
#include "ltable.h"
#include "ldebug.h"
#include <Luau/Bytecode.h>
#include <cmath>
#include <cstdint>
#include <cstring>
#include <cstdio>
#include <cstdlib>
#include <utility>
#include <string>

extern "C" void rove_vm_closures_mark(lua_State* L, int index);
extern "C" void rove_vm_name_unnamed(lua_State* L, int index);
extern "C" void rove_vm_name_aliases(lua_State* L, int index);
extern "C" void rove_vm_wrap_builtin(lua_State* L, int index, const char* name);
extern "C" void rove_vm_set_cname(lua_State* L, int index, const char* name);
extern "C" void rove_vm_wrap_builtin_checked(lua_State* L, int index, int check, const char* name);
extern "C" void rove_vm_make_register_then_yield(lua_State* L, int index, const char* name);

extern "C" void rove_mark_host_frame(lua_State* L); // vendor/luau ldo.cpp
bool rove_counted_namecall(lua_State* L, const TValue* obj); // vendor/luau ldo.cpp

namespace {
char executor_prototype;
constexpr const char* kOwned = "Rove.ExecutorClosures";
constexpr const char* kHooks = "Rove.ClosureHooks";
constexpr const char* kRoutes = "Rove.ClosureRoutes";
constexpr const char* kWrapped = "Rove.WrappedClosures";
constexpr const char* kNativeWrapped = "Rove.NativeWrappedClosures";

void registry_table(lua_State* L, const char* name) {
    lua_rawgetfield(L, LUA_REGISTRYINDEX, name);
    if (lua_istable(L, -1)) return;
    lua_pop(L, 1);
    lua_newtable(L);
    lua_newtable(L);
    lua_pushliteral(L, "k");
    lua_setfield(L, -2, "__mode");
    lua_setmetatable(L, -2);
    lua_pushvalue(L, -1);
    lua_rawsetfield(L, LUA_REGISTRYINDEX, name);
}

void copy_entry(lua_State* L, const char* name, int from, int to) {
    from = lua_absindex(L, from);
    to = lua_absindex(L, to);
    registry_table(L, name);
    lua_pushvalue(L, to);
    lua_pushvalue(L, from);
    lua_rawget(L, -3);
    lua_rawset(L, -3);
    lua_pop(L, 1);
}

void mark_prototype(Proto* p) {
    p->userdata = &executor_prototype;
    for (int i = 0; i < p->sizep; ++i) mark_prototype(p->p[i]);
}

int continuation(lua_State* L, int status) {
    if (status != LUA_OK) {
        lua_error(L);
        return 0;
    }
    return lua_gettop(L);
}

int wrapped_continuation(lua_State* L, int status) { return continuation(L, status); }

int call_wrapped(lua_State* L) {
    const int argc = lua_gettop(L);
    rove_mark_host_frame(L);  // the trampoline costs the caller no C-call depth
    registry_table(L, kWrapped);
    luaA_pushvalue(L, L->ci->func);
    lua_rawget(L, -2);
    if (!lua_isfunction(L, -1)) {
        lua_pop(L, 1);
        lua_pop(L, 1);
        registry_table(L, kNativeWrapped);
        luaA_pushvalue(L, L->ci->func);
        lua_rawget(L, -2);
    }
    lua_remove(L, -2);
    if (!lua_isfunction(L, -1)) {
        lua_pushliteral(L, "wrapped function is unavailable");
        lua_error(L);
        return 0;
    }
    lua_insert(L, 1);
    return lua_callyieldable(L, argc, LUA_MULTRET);
}

void copy_body(lua_State* L, Closure* to, Closure* from) {
    to->inactive = from->inactive;
    to->env = from->env;
    to->stacksize = from->stacksize;
    to->preload = from->preload;
    luaC_objbarrier(L, to, to->env);
    if (to->isC) {
        to->c.f = from->c.f;
        to->c.cont = from->c.cont;
        to->c.debugname = from->c.debugname;
        if (to->c.debugname) luaC_objbarrier(L, to, to->c.debugname);
    } else {
        to->l.p = from->l.p;
        luaC_objbarrier(L, to, to->l.p);
    }
    TValue* dst = to->isC ? to->c.upvals : to->l.uprefs;
    TValue* src = from->isC ? from->c.upvals : from->l.uprefs;
    for (int i = 0; i < from->nupvalues; ++i) {
        setobj(L, &dst[i], &src[i]);
        luaC_barrier(L, to, &dst[i]);
    }
    for (int i = from->nupvalues; i < to->nupvalues; ++i) setnilvalue(&dst[i]);
}

void push_clone(lua_State* L, int index) {
    index = lua_absindex(L, index);
    Closure* original = clvalue(luaA_toobject(L, index));
    if (!original->isC) {
        lua_clonefunction(L, index);
        lua_getfenv(L, index);
        lua_setfenv(L, -2);
        if (original->l.p->userdata == &executor_prototype)
            mark_prototype(clvalue(luaA_toobject(L, -1))->l.p);
        return;
    }
    Closure* clone = luaF_newCclosure(L, original->nupvalues, original->env);
    TValue value;
    setclvalue(L, &value, clone);
    luaA_pushvalue(L, &value);
    copy_body(L, clone, original);
    copy_entry(L, kRoutes, index, -1);
    copy_entry(L, kWrapped, index, -1);
    copy_entry(L, kNativeWrapped, index, -1);
    copy_entry(L, kOwned, index, -1);
}

int clonefunction(lua_State* L) {
    luaL_checktype(L, 1, LUA_TFUNCTION);
    push_clone(L, 1);
    return 1;
}

int hook_target(lua_State* L) {
    const int argc = lua_gettop(L);
    rove_mark_host_frame(L);
    registry_table(L, kRoutes);
    luaA_pushvalue(L, L->ci->func);
    lua_rawget(L, -2);
    lua_remove(L, -2);
    if (!lua_isfunction(L, -1)) {
        lua_pushliteral(L, "hook target is unavailable");
        lua_error(L);
        return 0;
    }
    lua_insert(L, 1);
    return lua_callyieldable(L, argc, LUA_MULTRET);
}

// Minimal 1-interval line table so active-frame debug.info(level, "l")
// reports linedefined rather than 0, matching lvmload.cpp allocation layout.
void init_single_lineinfo(lua_State* L, Proto* p, int code_count, int linedefined) {
    p->linedefined = linedefined;
    if (code_count <= 0) return;
    p->linegaplog2 = 3;
    const int abs_offset = (code_count + 3) & ~3;
    const int intervals = ((code_count - 1) >> 3) + 1;
    const int size_lineinfo = abs_offset + intervals * int(sizeof(int));
    p->lineinfo = luaM_newarray(L, size_lineinfo, uint8_t, p->memcat);
    p->sizelineinfo = size_lineinfo;
    std::memset(p->lineinfo, 0, size_lineinfo);
    p->abslineinfo = reinterpret_cast<int*>(p->lineinfo + abs_offset);
    for (int i = 0; i < intervals; ++i) p->abslineinfo[i] = linedefined;
}

// Forward a hooked Lua closure through a 5-instruction vararg stub while
// preserving the target's prototype identity (executor marker, source,
// linedefined, debugname, nups, and original arity/vararg flag in hook_numparams
// + PEF_HOOK_FORWARD / PEF_HOOK_VARARG). Keeping numparams=0 + is_vararg=1 avoids
// nil-padding caller-omitted args and handles up to Luau's 200-param limit.
Proto* forwarding_prototype(lua_State* L, int replacement, Proto* original) {
    const bool chained = (original->execflags & PEF_HOOK_FORWARD) != 0;
    const uint8_t orig_numparams = chained ? original->hook_numparams : original->numparams;
    const bool orig_vararg =
        chained ? ((original->execflags & PEF_HOOK_VARARG) != 0) : (original->is_vararg != 0);

    Proto* p = luaF_newproto(L);
    p->nups = original->nups;
    p->numparams = 0;
    p->is_vararg = 1;
    p->maxstacksize = 2;
    p->execflags = uint8_t(PEF_HOOK_FORWARD | (orig_vararg ? PEF_HOOK_VARARG : 0));
    p->hook_numparams = orig_numparams;

    constexpr int kCodeCount = 5;
    p->code = luaM_newarray(L, kCodeCount, Instruction, p->memcat);
    p->sizecode = kCodeCount;
    p->code[0] = LOP_PREPVARARGS;
    p->code[1] = LOP_LOADK;
    p->code[2] = LOP_GETVARARGS | (1u << 8);
    p->code[3] = LOP_CALL;
    p->code[4] = LOP_RETURN;
    p->codeentry = p->code;

    init_single_lineinfo(L, p, kCodeCount, original->linedefined);

    p->k = luaM_newarray(L, 1, TValue, p->memcat);
    p->sizek = 1;
    setobj(L, &p->k[0], luaA_toobject(L, replacement));
    luaC_barrier(L, p, &p->k[0]);

    p->source = original->source;
    if (p->source) luaC_objbarrier(L, p, p->source);
    p->debugname = original->debugname;
    if (p->debugname) luaC_objbarrier(L, p, p->debugname);
    p->userdata = original->userdata;
    return p;
}

// Script environments are Luau "safe" environments, as on Roblox, so their
// builtin calls take the fastcall path and never reach a hooked C closure.
// Hooking a C function deoptimizes them, like getfenv does, so the hook runs.
void deoptimize_safe_environments(lua_State* L) {
    lua_getfield(L, LUA_REGISTRYINDEX, "Rove.SafeEnvironments");
    if (lua_istable(L, -1)) {
        lua_pushnil(L);
        while (lua_next(L, -2)) {
            lua_pop(L, 1);
            if (lua_istable(L, -1))
                lua_setsafeenv(L, -1, false);
        }
    }
    lua_pop(L, 1);
}

int hookfunction(lua_State* L) {
    luaL_checktype(L, 1, LUA_TFUNCTION);
    luaL_checktype(L, 2, LUA_TFUNCTION);
    Closure* target = clvalue(luaA_toobject(L, 1));
    Closure* replacement = clvalue(luaA_toobject(L, 2));
    if (target->inactive || replacement->inactive) {
        lua_pushliteral(L, "inactive prototypes cannot be hooked");
        lua_error(L);
        return 0;
    }
    push_clone(L, 1);
    const int previous = lua_gettop(L);
    registry_table(L, kHooks);
    lua_pushvalue(L, 1);
    lua_rawget(L, -2);
    const bool first = lua_isnil(L, -1);
    lua_pop(L, 1);
    if (first) {
        lua_pushvalue(L, 1);
        push_clone(L, previous);
        lua_rawset(L, -3);
    }
    lua_pop(L, 1);

    // A hook to a C function forwards to that function object itself, so a
    // later hook of it carries through (sUNC: L -> C -> L chain through a
    // hooked coroutine.wrap). Hooking a function to itself uses a copy.
    // Only a C replacement is forwarded to live; a Lua replacement is copied
    // (as executors do: sUNC's setup hangs if Lua hooks follow later hooks).
    const bool self_hook = lua_rawequal(L, 1, 2) || !replacement->isC;
    if (target->isC) {
        if (self_hook) push_clone(L, 2); else lua_pushvalue(L, 2);
        const int route = lua_gettop(L);
        registry_table(L, kRoutes);
        lua_pushvalue(L, 1);
        lua_pushvalue(L, route);
        lua_rawset(L, -3);
        lua_pop(L, 2);
        target->c.f = hook_target;
        target->c.cont = continuation;
        deoptimize_safe_environments(L);
    } else {
        if (self_hook) push_clone(L, 2); else lua_pushvalue(L, 2);
        target->l.p = forwarding_prototype(L, -1, target->l.p);
        lua_pop(L, 1);
        target->stacksize = target->l.p->maxstacksize;
        target->preload = 0;
        luaC_objbarrier(L, target, target->l.p);
    }
    lua_setsafeenv(L, LUA_GLOBALSINDEX, false);
    lua_pushvalue(L, previous);
    return 1;
}

int restorefunction(lua_State* L) {
    luaL_checktype(L, 1, LUA_TFUNCTION);
    registry_table(L, kHooks);
    lua_pushvalue(L, 1);
    lua_rawget(L, -2);
    if (!lua_isfunction(L, -1)) {
        lua_pushliteral(L, "function has not been hooked");
        lua_error(L);
        return 0;
    }
    Closure* target = clvalue(luaA_toobject(L, 1));
    Closure* original = clvalue(luaA_toobject(L, -1));
    copy_body(L, target, original);
    copy_entry(L, kRoutes, -1, 1);
    lua_pop(L, 1);
    lua_pushvalue(L, 1);
    lua_pushnil(L);
    lua_rawset(L, -3);
    return 0;
}

// isfunctionhooked(f): whether hookfunction (or hookmetamethod on a Lua
// metamethod) replaced f and restorefunction has not undone it yet.
int isfunctionhooked(lua_State* L) {
    luaL_checktype(L, 1, LUA_TFUNCTION);
    registry_table(L, kHooks);
    lua_pushvalue(L, 1);
    lua_rawget(L, -2);
    const bool hooked = lua_isfunction(L, -1);
    lua_pop(L, 2);
    lua_pushboolean(L, hooked);
    return 1;
}

bool has_debug_name(lua_State* L, int index) {
    if (lua_isnoneornil(L, index)) return false;
    luaL_checktype(L, index, LUA_TSTRING);
    const TString* ts = tsvalue(luaA_toobject(L, index));
    return ts->len != 0 && getstr(ts)[0] != '\0';
}

TString* intern_debug_name(lua_State* L, int index) {
    // Call only after luaC_checkGC + luaC_threadbarrier (or lua_pushcclosurek)
    // so a truncated TString cannot be collected before attachment.
    TString* ts = tsvalue(luaA_toobject(L, index));
    const char* raw = getstr(ts);
    const size_t c_len = std::strlen(raw);
    return c_len == ts->len ? ts : luaS_newlstr(L, raw, c_len);
}

int newcclosure(lua_State* L) {
    luaL_checktype(L, 1, LUA_TFUNCTION);
    const bool has_name = has_debug_name(L, 2);
    if (!has_name && lua_iscfunction(L, 1)) {
        lua_pushvalue(L, 1);
        return 1;
    }
    lua_pushcclosurek(L, call_wrapped, nullptr, 0, wrapped_continuation);
    Closure* cl = clvalue(luaA_toobject(L, -1));
    if (has_name) {
        TString* debug_name = intern_debug_name(L, 2);
        cl->c.debugname = debug_name;
        luaC_objbarrier(L, cl, debug_name);
    }
    registry_table(L, kWrapped);
    lua_pushvalue(L, -2);
    lua_pushvalue(L, 1);
    lua_rawset(L, -3);
    lua_pop(L, 1);
    if (lua_iscfunction(L, 1)) {
        cl->env = L->gt;
        luaC_objbarrier(L, cl, cl->env);
    } else {
        lua_getfenv(L, 1);
        lua_setfenv(L, -2);
    }
    rove_vm_closures_mark(L, -1);
    return 1;
}

int isnewcclosure(lua_State* L) {
    luaL_checktype(L, 1, LUA_TFUNCTION);
    registry_table(L, kWrapped);
    lua_pushvalue(L, 1);
    lua_rawget(L, -2);
    const bool result = lua_isfunction(L, -1);
    lua_pop(L, 2);
    lua_pushboolean(L, result);
    return 1;
}

int newlclosure(lua_State* L) {
    luaL_checktype(L, 1, LUA_TFUNCTION);
    const bool has_name = has_debug_name(L, 2);
    luaC_checkGC(L);
    luaC_threadbarrier(L);
    luaL_checkstack(L, 1, "newlclosure");

    TString* debug_name = has_name ? intern_debug_name(L, 2) : nullptr;
    TString* source = luaS_new(L, "=[C]");
    Proto* p = luaF_newproto(L);
    p->funid = L->global->lastprotoid == 0 ? 0 : L->global->lastprotoid++;
    p->nups = 1;
    p->numparams = 0;
    p->is_vararg = 1;
    p->maxstacksize = 2;

    constexpr int kCodeCount = 5;
    p->code = luaM_newarray(L, kCodeCount, Instruction, p->memcat);
    p->sizecode = kCodeCount;
    p->code[0] = LOP_PREPVARARGS;
    p->code[1] = LOP_GETUPVAL;
    p->code[2] = LOP_GETVARARGS | (1u << 8);
    p->code[3] = LOP_CALL;
    p->code[4] = LOP_RETURN;
    p->codeentry = p->code;
    init_single_lineinfo(L, p, kCodeCount, 1);

    p->source = source;
    luaC_objbarrier(L, p, source);
    if (debug_name) {
        p->debugname = debug_name;
        luaC_objbarrier(L, p, debug_name);
    }
    p->userdata = &executor_prototype;

    Closure* target = clvalue(luaA_toobject(L, 1));
    LuaTable* env = target->isC ? L->gt : target->env;
    Closure* cl = luaF_newLclosure(L, 1, env, p);
    luaC_objbarrier(L, cl, p);
    luaC_objbarrier(L, cl, cl->env);
    setobj(L, &cl->l.uprefs[0], luaA_toobject(L, 1));
    luaC_barrier(L, cl, &cl->l.uprefs[0]);
    TValue value{};
    setclvalue(L, &value, cl);
    luaA_pushvalue(L, &value);
    return 1;
}

int iscclosure(lua_State* L) {
    luaL_checktype(L, 1, LUA_TFUNCTION);
    lua_pushboolean(L, lua_iscfunction(L, 1));
    return 1;
}

int islclosure(lua_State* L) {
    luaL_checktype(L, 1, LUA_TFUNCTION);
    lua_pushboolean(L, lua_isLfunction(L, 1));
    return 1;
}

// A C function with a continuation makes the calls it nests yieldable (Luau
// keeps baseCcalls <= nCcalls for them, see luaD_callint), yet only a call
// made with lua_callyieldable/lua_pcallyieldable can be continued after a
// yield. A yield inside any other nested call (the scheduler's deadline
// preemption in a Lua __index helper, a metamethod that yields) returns to
// the C function with its thread already suspended; it then keeps using a
// stack that belongs to the yield and crashes the process. Such a call is
// made one C level deeper so it is not yieldable, as when the VM's own
// NAMECALL looks a method up: a yield fails with "attempt to yield across
// metamethod/C-call boundary" and preemption waits for a yieldable point.
// On an error the enclosing protected call or resume restores nCcalls.
void begin_nonyieldable(lua_State* L) { L->nCcalls++; }
void end_nonyieldable(lua_State* L) { L->nCcalls--; }

// The method name whose member lookup a __namecall function is making right
// now (see rove_vm_index_by_namecall): the lookup is `obj:name(...)` even
// though no NAMECALL instruction is running it.
thread_local const TString* rove_namecall_lookup = nullptr;
struct NamecallLookup {
    const TString* previous;
    explicit NamecallLookup(const TString* name) : previous(rove_namecall_lookup) { rove_namecall_lookup = name; }
    ~NamecallLookup() { rove_namecall_lookup = previous; }
};

int instance_namecall(lua_State* L) {
    const int argc = lua_gettop(L);
    if (argc < 1) {
        lua_pushliteral(L, "expected ':' not '.' calling member function");
        lua_error(L);
        return 0;
    }
    TString* method = L->namecall;
    if (!method) {
        lua_pushliteral(L, "namecall method is unavailable");
        lua_error(L);
        return 0;
    }
    lua_pushlstring(L, getstr(method), method->len);
    const int method_slot = lua_gettop(L);
    lua_pushvalue(L, method_slot);
    // Roblox's __namecall is one native frame: finding and calling the method
    // costs the script no C-call depth (see luaD_checkCstack in ldo.cpp).
    rove_mark_host_frame(L);
    begin_nonyieldable(L);
    {
        NamecallLookup lookup(method);
        lua_gettable(L, 1);
    }
    end_nonyieldable(L);
    if (!lua_isfunction(L, -1)) {
        lua_pushliteral(L, "attempt to call missing method '");
        lua_pushvalue(L, method_slot);
        lua_pushliteral(L, "'");
        lua_concat(L, 3);
        lua_error(L);
        return 0;
    }
    lua_remove(L, method_slot);
    lua_insert(L, 1);
    return lua_callyieldable(L, argc, LUA_MULTRET);
}

int isexecutorclosure(lua_State* L) {
    if (!lua_isfunction(L, 1)) {
        lua_pushboolean(L, 0);
        return 1;
    }
    Closure* closure = clvalue(luaA_toobject(L, 1));
    if (!closure->isC) {
        lua_pushboolean(L, closure->l.p->userdata == &executor_prototype);
        return 1;
    }
    registry_table(L, kOwned);
    lua_pushvalue(L, 1);
    lua_rawget(L, -2);
    const bool result = lua_toboolean(L, -1);
    lua_pop(L, 2);
    lua_pushboolean(L, result);
    return 1;
}

int hookmetamethod(lua_State* L) {
    luaL_checkany(L, 1);
    luaL_checktype(L, 2, LUA_TSTRING);
    luaL_checktype(L, 3, LUA_TFUNCTION);
    if (!lua_getmetatable(L, 1)) {
        lua_pushliteral(L, "target has no metatable");
        lua_error(L);
        return 0;
    }
    // hookmetamethod is an executor primitive and must be able to update a
    // protected metatable, while leaving its readonly state intact for Lua.
    const int metatable = lua_absindex(L, -1);
    const bool was_readonly = lua_getreadonly(L, metatable) != 0;
    if (was_readonly) {
        lua_setreadonly(L, metatable, 0);
    }
    lua_pushvalue(L, 2);
    lua_rawget(L, -2);
    // A Lua metamethod (a table's own __index function) is hooked in place,
    // like hookfunction: the metatable keeps the same function and calling
    // that function runs the hook. Native metamethods are swapped below.
    if (lua_isLfunction(L, -1)) {
        lua_pushcfunction(L, hookfunction, "hookfunction");
        lua_insert(L, -2);
        lua_pushvalue(L, 3);
        lua_call(L, 2, 1);
        if (was_readonly) lua_setreadonly(L, metatable, 1);
        return 1;
    }
    if (lua_isnil(L, -1) && lua_type(L, 1) == LUA_TUSERDATA &&
        std::strcmp(lua_tostring(L, 2), "__namecall") == 0) {
        lua_pop(L, 1);
        lua_pushcclosurek(L, instance_namecall, "Rove.__namecall", 0, continuation);
        rove_vm_closures_mark(L, -1);
        lua_pushvalue(L, 2);
        lua_pushvalue(L, -2);
        lua_rawset(L, -4);
        // The inserted forwarding closure is the previous namecall callback.
        // The common replacement code below returns it to the hooking script.
    }
    // Native clients commonly add a first __namecall hook to a userdata
    // metatable where no Lua field existed yet; nil is a valid old value.
    lua_pushvalue(L, 2);
    lua_pushvalue(L, 3);
    lua_rawset(L, -4);
    if (was_readonly) {
        lua_setreadonly(L, metatable, 1);
    }
    // The VM caches absent metamethods in the table flags. Reassigning the
    // same metatable invalidates those negative-cache bits after the raw write.
    lua_pushvalue(L, -2);
    lua_setmetatable(L, 1);
    return 1;
}

extern "C" int rove_vm_index_by_namecall(lua_State* L, const char* key, size_t key_len);

// A nested call made on the script's behalf from a native member function:
// it costs the script no extra C-call level, and may use the call-stack
// slack near the limit like any host frame (obfuscators probe both edges).
static void host_call(lua_State* L, int nargs, int nresults) {
    rove_mark_host_frame(L);
    const bool neutral = L->nCcalls > 0;
    if (neutral) L->nCcalls--;
    lua_call(L, nargs, nresults);
    if (neutral) L->nCcalls++;
}

// Instance __index: one native function, as on Roblox, around mlua's member
// lookup helper (upvalue 1). A key that is not a string fails here, from
// this frame: scripts find Roblox's __index as the C function at level 2 of
// the error's stack.
int instance_index(lua_State* L) {
    lua_settop(L, 2);
    const int type = lua_type(L, 2);
    if (type == LUA_TNUMBER) {
        lua_tostring(L, 2);  // game[1] looks up "1"
    } else if (type != LUA_TSTRING) {
        const char* name = type == LUA_TVECTOR ? "Vector3" : luaT_objtypename(L, luaA_toobject(L, 2));
        luaL_error(L, "invalid argument #2 (string expected, got %s)", name);
    }
    // Upvalues: 1 the generated member-lookup helper (mlua's =__mlua_index),
    // 2 the type's field getters, 3 its methods, 4 the host's own __index.
    // The helper's steps for a string key are done here, in its order: a
    // field getter's value, else a method, else the host's __index. (As a
    // Luau function it was a fifth of every property read and method call.)
    const TValue* getters = luaA_toobject(L, lua_upvalueindex(2));
    const TValue* methods = luaA_toobject(L, lua_upvalueindex(3));
    if (ttistable(getters) && ttistable(methods) && lua_isfunction(L, lua_upvalueindex(4))) {
        const TString* key = tsvalue(luaA_toobject(L, 2));
        const TValue* getter = luaH_getstr(hvalue(getters), const_cast<TString*>(key));
        if (ttisnil(getter)) {
            const TValue* method = luaH_getstr(hvalue(methods), const_cast<TString*>(key));
            if (!ttisnil(method)) {
                luaA_pushvalue(L, method);
                return 1;
            }
            lua_pushvalue(L, lua_upvalueindex(4));
            lua_insert(L, 1);
            host_call(L, 2, 1);
            return 1;
        }
        if (ttisfunction(getter)) {
            luaA_pushvalue(L, getter);
            lua_pushvalue(L, 1);
            host_call(L, 1, 1);
            if (lua_isfunction(L, -1) || !rove_vm_index_by_namecall(L, getstr(key), key->len)) return 1;
            // obj:Name(): a property called as a method is no member. The
            // class and full name come straight from their own getter and
            // method (looked up as members they would be taken for part of
            // the same obj:Name() call).
            lua_pop(L, 1);
            lua_rawgetfield(L, lua_upvalueindex(2), "ClassName");
            lua_rawgetfield(L, lua_upvalueindex(3), "GetFullName");
            if (lua_isfunction(L, -1) && lua_isfunction(L, -2)) {
                lua_pushvalue(L, 1);
                host_call(L, 1, 1);  // full name
                lua_insert(L, -2);
                lua_pushvalue(L, 1);
                host_call(L, 1, 1);  // class name
                const int cls = lua_gettop(L);
                lua_pushvalue(L, 2);
                lua_pushliteral(L, " is not a valid member of ");
                lua_pushvalue(L, cls);
                lua_pushliteral(L, " \"");
                lua_pushvalue(L, cls - 1);
                lua_pushliteral(L, "\"");
                lua_concat(L, 6);
                lua_error(L);
            }
            lua_settop(L, 2);
        }
    }
    lua_pushvalue(L, lua_upvalueindex(1));
    lua_insert(L, 1);
    host_call(L, 2, 1);
    return 1;
}

// Whether hookfunction (or hookmetamethod on a Lua metamethod) replaced this
// function's body: the function object is the same, but calling it runs the
// hook.
static bool hooked_in_place(const Closure* cl) {
    return cl->isC ? cl->c.f == hook_target : (cl->l.p->execflags & PEF_HOOK_FORWARD) != 0;
}

// __namecall of Instance and of every host datatype with methods (upvalues:
// 1 the type's methods, 2 its field getters or nil, 3 its __index). Roblox
// dispatches obj:Method(...) through a native __namecall too. The method is
// what `obj.Method` gives, found without the lookup when the metatable's
// __index is still the type's own and unhooked (an executor hook of __index
// sees every lookup, as before) and the name is one of the type's methods; it then runs
// in this very frame, so it sees the same call stack as when the VM called
// it right after looking it up. (The lookup was a Luau helper call, plus a
// fresh copy of the function for the datatypes that hand those out.)
int userdata_namecall(lua_State* L) {
    const int argc = lua_gettop(L);
    if (argc < 1) {
        lua_pushliteral(L, "expected ':' not '.' calling member function");
        lua_error(L);
    }
    TString* method = L->namecall;
    if (!method) {
        lua_pushliteral(L, "namecall method is unavailable");
        lua_error(L);
    }
    const TValue* self = luaA_toobject(L, 1);
    // At the C-call limit (see luaD_checkCstack in ldo.cpp): Roblox finds a
    // method of an Instance or a math datatype natively, at no C-call depth,
    // and so does this function, whichever way it finds it below. Signals,
    // connections and enums have no __namecall on Roblox: there obj:Method()
    // looks the method up through a metamethod call the script pays one
    // level for, and fails with the script's position when that level is
    // the limit.
    if (LUAU_UNLIKELY(L->nCcalls >= LUAI_MAXCCALLS - 16)) {
        if (L->nCcalls + 1 == LUAI_MAXCCALLS && rove_counted_namecall(L, self)) luaL_error(L, "C stack overflow");
        rove_mark_host_frame(L);
    }
    const TValue* methods = luaA_toobject(L, lua_upvalueindex(1));
    const TValue* getters = luaA_toobject(L, lua_upvalueindex(2));
    const TValue* found = nullptr;
    if (ttisuserdata(self) && uvalue(self)->metatable && ttistable(methods)) {
        const TValue* index = luaH_getstr(uvalue(self)->metatable, L->global->tmname[TM_INDEX]);
        if (luaO_rawequalObj(index, luaA_toobject(L, lua_upvalueindex(3))) && ttisfunction(index) && !hooked_in_place(clvalue(index)) &&
            (!ttistable(getters) || ttisnil(luaH_getstr(hvalue(getters), method)))) {
            const TValue* own = luaH_getstr(hvalue(methods), method);
            if (ttisfunction(own)) found = own;
        }
    }
    if (!found) {
        lua_rawcheckstack(L, 2);
        setsvalue(L, L->top, method);
        L->top++;
        begin_nonyieldable(L);
        {
            NamecallLookup lookup(method);
            lua_gettable(L, 1);
        }
        end_nonyieldable(L);
        // What the VM reports when a method lookup gives no function.
        if (lua_isnil(L, -1))
            luaL_error(L, "attempt to call missing method '%s' of %s", getstr(method), luaT_objtypename(L, luaA_toobject(L, 1)));
        if (!lua_isfunction(L, -1)) {
            // Roblox's own datatypes: "X is not a valid member of CFrame".
            luaG_rovenamecallcheck(L, luaA_toobject(L, 1), method);
            luaL_error(L, "attempt to call a %s value", luaT_objtypename(L, luaA_toobject(L, -1)));
        }
        found = luaA_toobject(L, -1);
    }
    Closure* target = clvalue(found);
    if (target->isC) {
        // Become the method: its closure takes this frame's function slot
        // (upvalues, continuation and debug name are read from there).
        setobj2s(L, L->ci->func, found);
        lua_settop(L, argc);
        return target->c.f(L);
    }
    lua_insert(L, 1);
    return lua_callyieldable(L, argc, LUA_MULTRET);
}

// Executor job environment __index (upvalues: executor globals, engine
// globals, the engine values copied from the executor globals). A global the
// executor still shares with the engine is read from the engine table, so
// getrenv().warn = f changes warn for executor code too.
int executor_env_index(lua_State* L) {
    lua_settop(L, 2);
    lua_pushvalue(L, 2);
    lua_rawget(L, lua_upvalueindex(1));
    if (lua_isnil(L, -1)) return 1;
    lua_pushvalue(L, 2);
    lua_rawget(L, lua_upvalueindex(3));
    if (!lua_rawequal(L, -1, -2)) {
        lua_pop(L, 1);
        return 1;
    }
    lua_pushvalue(L, 2);
    lua_gettable(L, lua_upvalueindex(2));
    return 1;
}

int getnamecallmethod(lua_State* L) {
    if (L->namecall) lua_pushlstring(L, getstr(L->namecall), L->namecall->len);
    else lua_pushnil(L);
    return 1;
}

int setnamecallmethod(lua_State* L) {
    luaL_checktype(L, 1, LUA_TSTRING);
    TString* ts = tsvalue(luaA_toobject(L, 1));
    luaS_updateatom(L, ts);
    L->namecall = ts;
    luaC_threadbarrier(L);
    return 0;
}

void wrap_coroutine_entry(lua_State* L, int coroutine, const char* name) {
    coroutine = lua_absindex(L, coroutine);
    lua_getfield(L, coroutine, name);
    if (!lua_isfunction(L, -1)) {
        lua_pop(L, 1);
        return;
    }
    const int original = lua_absindex(L, -1);
    lua_pushcclosurek(L, call_wrapped, name, 0, wrapped_continuation);
    const int wrapper = lua_absindex(L, -1);
    registry_table(L, kNativeWrapped);
    lua_pushvalue(L, wrapper);
    lua_pushvalue(L, original);
    lua_rawset(L, -3);
    lua_pop(L, 1);
    lua_pushvalue(L, wrapper);
    lua_setfield(L, coroutine, name);
    lua_pop(L, 2);
}

// Rove's coroutine.create/resume/wrap: Luau's own resume logic as plain C
// functions, plus host hooks. Roblox's versions are C functions, and a nested
// coroutine.wrap costs one C-stack level, not three (obfuscators measure the
// overflow depth and check iscclosure on the function wrap returns).
// Hooks (registry arrays, called with the thread): create hooks give a new
// coroutine its parent's scheduler identity and owning script; resume hooks
// mark it started. A host preemption (the deadline interrupt yields the
// coroutine with the registry marker) is passed up by yielding this thread
// with the marker; when the scheduler resumes it, the coroutine continues.
constexpr const char* kCoCreateHooks = "Rove.CoroutineCreateHooks";
constexpr const char* kCoResumeHooks = "Rove.CoroutineResumeHooks";
constexpr const char* kPreemptMarker = "__rove_host_deadline_interrupt";
// task.wait's yield marker and the scheduler function that takes over a wait which was
// yielded to a coroutine.resume instead of to the scheduler (see co_resume).
constexpr const char* kTaskWaitMarker = "Rove.TaskWaitMarker";
constexpr const char* kAdoptWait = "Rove.AdoptWait";
const char* const kCoStatus[] = {"running", "suspended", "normal", "dead", "dead"};

extern "C" void rove_mark_host_frame(lua_State* L); // vendor/luau ldo.cpp

void run_co_hooks(lua_State* L, const char* key, int thread) {
    thread = lua_absindex(L, thread);
    lua_rawgetfield(L, LUA_REGISTRYINDEX, key);
    if (!lua_istable(L, -1)) {
        lua_pop(L, 1);
        return;
    }
    const int hooks = lua_absindex(L, -1);
    const int count = lua_objlen(L, hooks);
    // The hooks are shallow host bookkeeping Roblox doesn't have: keep them
    // out of the script's C-call depth, so a coroutine nested 199 deep still
    // starts like in Roblox. (A protected call that catches an error from a
    // hook restores its own saved depth.)
    const unsigned short depth = L->nCcalls;
    L->nCcalls = 0;
    // Likewise out of its call-stack depth (see luaD_growCI in ldo.cpp).
    rove_mark_host_frame(L);
    for (int i = 1; i <= count; i++) {
        lua_rawgeti(L, hooks, i);
        lua_pushvalue(L, thread);
        lua_call(L, 1, 0);
    }
    L->nCcalls = depth;
    lua_pop(L, 1);
}

enum { CoError = -1, CoBreak = -2, CoPreempted = -3 };

thread_local int rove_preempt_held = 0;

// Resume co with narg values from L's top. Returns the number of results moved
// to L, or CoError (message on L), CoBreak or CoPreempted.
int co_resume(lua_State* L, lua_State* co, int narg) {
    if (co->status != LUA_YIELD) {
        const int status = lua_costatus(L, co);
        if (status != LUA_COSUS) {
            lua_pushfstring(L, "cannot resume %s coroutine", kCoStatus[status]);
            return CoError;
        }
    }
    if (narg) {
        if (!lua_checkstack(co, narg)) luaL_error(L, "too many arguments to resume");
        lua_xmove(L, co, narg);
    } else if ((co->top - co->base) > LUAI_MAXCSTACK) {
        luaL_error(L, "too many arguments to resume");
    }
    co->singlestep = L->singlestep;
    // A host preemption inside co can only be passed up if this thread can
    // yield; otherwise co runs on (the hard execution budget still applies).
    const bool hold = !lua_isyieldable(L);
    if (hold) rove_preempt_held++;
    const int status = lua_resume(co, L, narg);
    if (hold) rove_preempt_held--;
    if (status == LUA_OK || status == LUA_YIELD) {
        const int nres = int(co->top - co->base);
        if (status == LUA_YIELD && nres == 1) {
            lua_rawcheckstack(co, 1);
            lua_rawgetfield(co, LUA_REGISTRYINDEX, kPreemptMarker);
            const bool preempted = !lua_isnil(co, -1) && lua_rawequal(co, -1, -2);
            lua_pop(co, preempted ? 2 : 1);
            if (preempted) return CoPreempted;
        }
        // task.wait inside co yields (marker, seconds) meant for the scheduler. Script code
        // resumed co, so the scheduler never sees it: hand the wait over, and report an
        // ordinary yield with no values to the caller.
        if (status == LUA_YIELD && nres == 2) {
            lua_rawcheckstack(co, 1);
            lua_rawgetfield(co, LUA_REGISTRYINDEX, kTaskWaitMarker);
            const bool waiting = !lua_isnil(co, -1) && lua_rawequal(co, -1, -3);
            lua_pop(co, 1);
            if (waiting) {
                lua_rawcheckstack(L, 4);
                lua_xmove(co, L, 2);                        // L: marker, seconds
                lua_rawgetfield(L, LUA_REGISTRYINDEX, kAdoptWait);
                if (lua_isfunction(L, -1)) {
                    lua_pushthread(co);
                    lua_xmove(co, L, 1);                    // L: marker, seconds, adopt, co
                    lua_pushvalue(L, -3);                   // seconds
                    rove_mark_host_frame(L);
                    lua_call(L, 2, 0);
                    lua_pop(L, 2);
                    return 0;
                }
                lua_pop(L, 1);
                lua_xmove(L, co, 2);                        // no scheduler: unchanged
            }
        }
        if (nres + 1 > LUA_MINSTACK && !lua_checkstack(L, nres + 1))
            luaL_error(L, "too many results to resume");
        lua_xmove(co, L, nres);
        return nres;
    }
    if (status == LUA_BREAK) return CoBreak;
    lua_xmove(co, L, 1);
    return CoError;
}

int co_preempt(lua_State* L) {
    if (!lua_isyieldable(L)) luaL_error(L, "attempt to yield across metamethod/C-call boundary");
    lua_rawgetfield(L, LUA_REGISTRYINDEX, kPreemptMarker);
    return lua_yield(L, 1);
}

int co_resume_finish(lua_State* L, lua_State* co, int r) {
    if (r == CoPreempted) return co_preempt(L);
    if (r == CoBreak) return lua_break(L);
    if (r == CoError) {
        lua_pushboolean(L, 0);
        lua_insert(L, -2);
        return 2;
    }
    lua_pushboolean(L, 1);
    lua_insert(L, -(r + 1));
    return r + 1;
}

int co_wrap_finish(lua_State* L, int r) {
    if (r == CoPreempted) return co_preempt(L);
    if (r == CoBreak) return lua_break(L);
    if (r == CoError) {
        if (lua_isstring(L, -1)) {
            luaL_where(L, 1);
            lua_insert(L, -2);
            lua_concat(L, 2);
        }
        lua_error(L);
    }
    return r;
}

int rove_cocreate(lua_State* L) {
    luaL_checktype(L, 1, LUA_TFUNCTION);
    lua_State* NL = lua_newthread(L);
    lua_xpush(L, NL, 1);
    run_co_hooks(L, kCoCreateHooks, -1);
    return 1;
}

int rove_coresume(lua_State* L) {
    lua_State* co = lua_tothread(L, 1);
    luaL_argexpected(L, co, 1, "thread");
    run_co_hooks(L, kCoResumeHooks, 1);
    const int narg = lua_gettop(L) - 1;
    return co_resume_finish(L, co, co_resume(L, co, narg));
}

// Runs when this thread continues after a debugger break or a preemption.
int rove_coresume_cont(lua_State* L, int) {
    lua_State* co = lua_tothread(L, 1);
    luaL_argexpected(L, co, 1, "thread");
    if (co->status == LUA_BREAK) return lua_break(L);
    lua_settop(L, 1);
    return co_resume_finish(L, co, co_resume(L, co, 0));
}

int rove_auxwrap(lua_State* L) {
    lua_State* co = lua_tothread(L, lua_upvalueindex(1));
    lua_pushvalue(L, lua_upvalueindex(1));
    run_co_hooks(L, kCoResumeHooks, -1);
    lua_pop(L, 1);
    const int narg = lua_gettop(L);
    // The coroutine inherits this thread's C-call depth plus one, as in
    // Luau's own auxwrap (checked on a Roblox server: 199 nested wraps call
    // through, the 200th fails with "C stack overflow"; Luraph counts them).
    return co_wrap_finish(L, co_resume(L, co, narg));
}

int rove_auxwrap_cont(lua_State* L, int) {
    lua_State* co = lua_tothread(L, lua_upvalueindex(1));
    if (co->status == LUA_BREAK) return lua_break(L);
    lua_settop(L, 0);
    return co_wrap_finish(L, co_resume(L, co, 0));
}

int rove_cowrap(lua_State* L) {
    rove_cocreate(L);
    lua_pushcclosurek(L, rove_auxwrap, nullptr, 1, rove_auxwrap_cont);
    return 1;
}

void install_coroutine_c_wrappers(lua_State* L) {
    lua_getglobal(L, "coroutine");
    if (!lua_istable(L, -1)) {
        lua_pop(L, 1);
        return;
    }
    const int coroutine = lua_absindex(L, -1);
    const bool was_readonly = lua_getreadonly(L, coroutine) != 0;
    if (was_readonly) lua_setreadonly(L, coroutine, 0);
    lua_pushcfunction(L, rove_cocreate, "create");
    lua_setfield(L, coroutine, "create");
    lua_pushcclosurek(L, rove_coresume, "resume", 0, rove_coresume_cont);
    lua_setfield(L, coroutine, "resume");
    lua_pushcfunction(L, rove_cowrap, "wrap");
    lua_setfield(L, coroutine, "wrap");
    if (was_readonly) lua_setreadonly(L, coroutine, 1);
    lua_pop(L, 1);
}

} // namespace

extern "C" void rove_vm_closures_mark(lua_State* L, int index) {
    index = lua_absindex(L, index);
    Closure* closure = clvalue(luaA_toobject(L, index));
    if (!closure->isC) {
        mark_prototype(closure->l.p);
        return;
    }
    registry_table(L, kOwned);
    lua_pushvalue(L, index);
    lua_pushboolean(L, 1);
    lua_rawset(L, -3);
    lua_pop(L, 1);
}

extern "C" void rove_vm_deoptimize_safe_environments(lua_State* L) {
    deoptimize_safe_environments(L);
}

// Sets whether the running thread's globals table is a safe environment and
// returns the previous setting. Chunk loads clear it for the duration of the
// load so Luau never resolves (and caches) imports against whichever thread
// happens to be loading the chunk.
extern "C" int rove_vm_set_thread_safeenv(lua_State* L, int enabled) {
    const int previous = L->gt->safeenv ? 1 : 0;
    L->gt->safeenv = enabled != 0;
    return previous;
}

extern "C" int rove_vm_getmemcat(lua_State* L) {
    return L->activememcat;
}

extern "C" void rove_vm_coroutines_wrap(lua_State* L) {
    install_coroutine_c_wrappers(L);
}

extern "C" void rove_vm_closures_install(lua_State* L) {
    for (const auto& item : {
             std::pair<const char*, lua_CFunction>{"hookfunction", hookfunction},
             {"replaceclosure", hookfunction}, {"restorefunction", restorefunction},
             {"hookmetamethod", hookmetamethod}, {"clonefunction", clonefunction},
             {"clonefunc", clonefunction}, {"newcclosure", newcclosure},
             {"isnewcclosure", isnewcclosure}, {"newlclosure", newlclosure},
             {"iscclosure", iscclosure}, {"islclosure", islclosure},
             {"isexecutorclosure", isexecutorclosure}, {"getnamecallmethod", getnamecallmethod},
             {"setnamecallmethod", setnamecallmethod}, {"restorefunc", restorefunction},
             {"isfunctionhooked", isfunctionhooked}}) {
        lua_pushcfunction(L, item.second, item.first);
        rove_vm_closures_mark(L, -1);
        lua_setglobal(L, item.first);
    }
    // hookfunc is the same function object as hookfunction (alias checks
    // compare them).
    lua_getglobal(L, "hookfunction");
    lua_setglobal(L, "hookfunc");
    install_coroutine_c_wrappers(L);
}

namespace {
// Name every unnamed C function in a table (and one level of sub-tables such
// as Vector3, debug or task) after its key, like Luau's own library
// functions: debug.info(print, "n") is "print", Vector3.new is "new".
bool roblox_library(const char* name) {
    static const char* const kNames[] = {"Vector3", "Vector2", "CFrame", "Color3", "UDim", "UDim2", "Rect", "Random",
        "BrickColor", "TweenInfo", "NumberRange", "NumberSequence", "NumberSequenceKeypoint", "ColorSequence",
        "ColorSequenceKeypoint", "Ray", "Region3", "Region3int16", "Vector2int16", "Vector3int16", "PhysicalProperties",
        "Faces", "Axes", "DateTime", "Font", "OverlapParams", "RaycastParams", "PathWaypoint", "Path2DControlPoint",
        "Instance", "string", "table", "math", "bit32", "buffer", "utf8", "os", "coroutine", "task", "vector"};
    for (const char* n : kNames)
        if (std::strcmp(n, name) == 0) return true;
    return false;
}

void name_unnamed(lua_State* L, int index, int depth, bool copy_aliases = false) {
    index = lua_absindex(L, index);
    lua_pushnil(L);
    while (lua_next(L, index) != 0) {
        if (lua_type(L, -2) == LUA_TSTRING) {
            if (lua_iscfunction(L, -1)) {
                Closure* cl = clvalue(luaA_toobject(L, -1));
                const char* key = lua_tostring(L, -2);
                if (cl->isC && cl->c.debugname == nullptr) {
                    TString* name = luaS_new(L, key);
                    cl->c.debugname = name;
                    luaC_objbarrier(L, cl, name);
                } else if (copy_aliases && cl->isC && cl->c.f != call_wrapped && std::strcmp(getstr(cl->c.debugname), key) != 0 &&
                           std::strcmp(getstr(cl->c.debugname), "?") != 0 &&
                           // Roblox's own internal name for PhysicalProperties.new.
                           std::strcmp(getstr(cl->c.debugname), "newPhysicalPropertiesWithClampedMsgClosure") != 0) {
                    // An alias (Vector3.FromAxis / fromAxis, Spawn / spawn):
                    // Roblox registers each name as its own function, so give
                    // this key a copy that reports its own name.
                    const int nup = cl->nupvalues;
                    for (int i = 1; i <= nup; i++) lua_getupvalue(L, -1 - (i - 1), i);
                    lua_pushcclosurek(L, cl->c.f, key, nup, cl->c.cont);
                    lua_pushvalue(L, -3);  // key
                    lua_insert(L, -2);
                    const bool readonly = lua_getreadonly(L, index) != 0;
                    if (readonly) lua_setreadonly(L, index, 0);
                    lua_rawset(L, index);
                    if (readonly) lua_setreadonly(L, index, 1);
                }
            } else if (depth > 0 && lua_type(L, -1) == LUA_TTABLE) {
                name_unnamed(L, -1, depth - 1, roblox_library(lua_tostring(L, -2)));
            }
        }
        lua_pop(L, 1);
    }
}
} // namespace

// Give a C closure a debug name (debug.info(f, "n")) if it has none.
extern "C" void rove_vm_set_cname(lua_State* L, int index, const char* name) {
    if (!lua_iscfunction(L, index)) return;
    Closure* cl = clvalue(luaA_toobject(L, index));
    if (!cl->isC || cl->c.debugname != nullptr) return;
    TString* s = luaS_new(L, name);
    cl->c.debugname = s;
    luaC_objbarrier(L, cl, s);
}

extern "C" void rove_vm_name_unnamed(lua_State* L, int index) {
    name_unnamed(L, index, 1);
}

// Like rove_vm_name_unnamed, but a C function already named something else
// (vector.lerp reused as Vector3.Lerp) is replaced in the table by a copy
// named after its key, as Roblox registers each name as its own function.
extern "C" void rove_vm_name_aliases(lua_State* L, int index) {
    name_unnamed(L, index, 0, true);
}

namespace {
// Forward to the Luau function in upvalue 1, keeping yields (task.wait).
int call_builtin(lua_State* L) {
    const int argc = lua_gettop(L);
    rove_mark_host_frame(L);
    lua_pushvalue(L, lua_upvalueindex(1));
    lua_insert(L, 1);
    return lua_callyieldable(L, argc, LUA_MULTRET);
}
} // namespace

// Wrap a Luau-written built-in (task.wait, require ...) in a plain named C
// closure, pushed on the stack. Unlike newcclosure it is not registered as an
// executor closure or a wrapped function: it should look like Roblox's own.
extern "C" void rove_vm_wrap_builtin(lua_State* L, int index, const char* name) {
    index = lua_absindex(L, index);
    lua_pushvalue(L, index);
    lua_pushcclosurek(L, call_builtin, name, 1, wrapped_continuation);
    lua_getfenv(L, index);
    lua_setfenv(L, -2);
}

namespace {
// Like call_builtin, but first runs a validator (upvalue 2) on the arguments.
// A validator error, or a string it returns, is raised from this native
// frame, so an error handler sees the named built-in at level 2, as with
// Roblox's own member functions.
int call_builtin_checked(lua_State* L) {
    const int argc = lua_gettop(L);
    rove_mark_host_frame(L);
    lua_pushvalue(L, lua_upvalueindex(2));
    for (int i = 1; i <= argc; i++) lua_pushvalue(L, i);
    begin_nonyieldable(L);
    const int status = lua_pcall(L, argc, 1, 0);
    end_nonyieldable(L);
    if (status != LUA_OK) lua_error(L);
    if (!lua_isnil(L, -1)) lua_error(L);
    lua_pop(L, 1);
    lua_pushvalue(L, lua_upvalueindex(1));
    lua_insert(L, 1);
    return lua_callyieldable(L, argc, LUA_MULTRET);
}
} // namespace

extern "C" void rove_vm_wrap_builtin_checked(lua_State* L, int index, int check, const char* name) {
    index = lua_absindex(L, index);
    check = lua_absindex(L, check);
    lua_pushvalue(L, index);
    lua_pushvalue(L, check);
    lua_pushcclosurek(L, call_builtin_checked, name, 2, wrapped_continuation);
    lua_getfenv(L, index);
    lua_setfenv(L, -2);
}


namespace {
// A waiting built-in (RBXScriptSignal:Wait): run the host's register function
// (upvalue 1) on the arguments, then yield; the scheduler resumes the thread
// with the results, which become this call's results. Entirely native, so
// like Roblox's own Wait it leaves no Luau frame in a waiting thread's
// traceback or debug.info.
int register_then_yield(lua_State* L) {
    const int argc = lua_gettop(L);
    rove_mark_host_frame(L);
    lua_pushvalue(L, lua_upvalueindex(1));
    lua_insert(L, 1);
    begin_nonyieldable(L);
    const int status = lua_pcall(L, argc, 0, 0);
    end_nonyieldable(L);
    if (status != LUA_OK) {
        luaL_tolstring(L, -1, nullptr);
        lua_error(L);
    }
    lua_settop(L, 0);
    return lua_yield(L, 0);
}
} // namespace

extern "C" void rove_vm_make_register_then_yield(lua_State* L, int index, const char* name) {
    index = lua_absindex(L, index);
    lua_pushvalue(L, index);
    lua_pushcclosurek(L, register_then_yield, name, 1, nullptr);
}

// Nonzero while a coroutine runs under a thread that cannot yield: the
// deadline interrupt must not preempt it (see co_resume).
extern "C" int rove_vm_preempt_held(void) {
    return rove_preempt_held;
}

// Debug name of the running C function (for host error messages such as
// "invalid argument #1 to 'cancel' (...)"), or null.
extern "C" const char* rove_vm_current_cname(lua_State* L) {
    if (L->ci == L->base_ci || !ttisfunction(L->ci->func)) return nullptr;
    Closure* cl = clvalue(L->ci->func);
    if (!cl->isC || !cl->c.debugname) return nullptr;
    return getstr(cl->c.debugname);
}

// lua_CFunction: a new C closure with the same function, continuation, debug
// name, upvalues and environment as the C function in argument 1 (any other
// value is returned as it is). Roblox makes a fresh closure each time a
// datatype method is indexed (Vector3.one.Dot ~= Vector3.one.Dot).
extern "C" int rove_vm_clone_cfunction(lua_State* L) {
    lua_settop(L, 1);
    if (!lua_iscfunction(L, 1)) return 1;
    Closure* cl = clvalue(luaA_toobject(L, 1));
    const int nup = cl->nupvalues;
    luaL_checkstack(L, nup + 2, "clone");
    for (int i = 1; i <= nup; i++) lua_getupvalue(L, 1, i);
    lua_pushcclosurek(L, cl->c.f, cl->c.debugname ? getstr(cl->c.debugname) : nullptr, nup, cl->c.cont);
    lua_getfenv(L, 1);
    lua_setfenv(L, -2);
    return 1;
}

// Nonzero when the running C function was called as obj:Method(...) on a
// userdata or vector. Roblox dispatches those through __namecall, so their
// argument errors carry no function name ("invalid argument #2 (Vector3
// expected, got number)"); string and table methods keep it ("invalid
// argument #2 to 'rep' ..."). NAMECALL is always followed by its CALL.
extern "C" int rove_vm_called_by_namecall(lua_State* L) {
    if (L->ci == L->base_ci) return 0;
    CallInfo* caller = L->ci - 1;
    if (!ttisfunction(caller->func) || clvalue(caller->func)->isC || !caller->savedpc) return 0;
    const Proto* p = caller->p;
    if (!p) return 0;
    const Instruction* pc = caller->savedpc;
    if (pc - p->code < 3 || pc > p->code + p->sizecode) return 0;
    const Instruction call = pc[-1];
    const Instruction namecall = pc[-3];
    const int op = LUAU_INSN_OP(namecall);
    if (LUAU_INSN_OP(call) != LOP_CALL || (op != LOP_NAMECALL && op != LOP_NAMECALLUDATA)) return 0;
    if (LUAU_INSN_A(call) != LUAU_INSN_A(namecall) || L->ci->func != caller->base + LUAU_INSN_A(call)) return 0;
    const TValue* self = L->ci->func + 1;
    return ttisuserdata(self) || ttisvector(self);
}

// Nonzero when the running C function is an __index lookup made by
// obj:key(...) for this key, seen through mlua's own =__mlua_index helper
// frames. Roblox's Instance __namecall only finds methods, so `game:Name()`
// fails with "Name is not a valid member of DataModel" instead of calling
// the property's value.
extern "C" int rove_vm_index_by_namecall(lua_State* L, const char* key, size_t key_len) {
    // A __namecall function is looking this member up for obj:key(...).
    if (rove_namecall_lookup != nullptr && rove_namecall_lookup->len == key_len &&
        std::memcmp(getstr(rove_namecall_lookup), key, key_len) == 0)
        return 1;
    // The native frames on top are the __index callback itself and the
    // host's protected call around this check.
    CallInfo* ci = L->ci;
    for (int skipped = 0; ci != L->base_ci && ttisfunction(ci->func) && clvalue(ci->func)->isC; skipped++) {
        if (skipped == 3) return 0;
        ci--;
    }
    for (;;) {
        if (ci == L->base_ci || !ttisfunction(ci->func)) return 0;
        if (clvalue(ci->func)->isC) {
            if (clvalue(ci->func)->c.f != instance_index) return 0;
            ci--;  // Instance's native __index around the helper
            continue;
        }
        const Proto* p = ci->p;
        if (!p) return 0;
        if (!p->source || std::strcmp(getstr(p->source), "=__mlua_index") != 0) break;
        ci--;
    }
    const Proto* p = ci->p;
    const Instruction* pc = ci->savedpc;
    if (!p || !pc || pc - p->code < 2 || pc > p->code + p->sizecode) return 0;
    const Instruction insn = pc[-2];
    const int op = LUAU_INSN_OP(insn);
    if (op != LOP_NAMECALL && op != LOP_NAMECALLUDATA) return 0;
    const uint32_t aux = op == LOP_NAMECALLUDATA ? LUAU_INSN_AUX_KV16(pc[-1]) : pc[-1];
    if (aux >= unsigned(p->sizek) || !ttisstring(&p->k[aux])) return 0;
    const TString* name = tsvalue(&p->k[aux]);
    return name->len == key_len && std::memcmp(getstr(name), key, key_len) == 0;
}

namespace {
// task.wait([seconds]): yields (marker, seconds) to the host scheduler, which
// resumes the thread with the elapsed time. A C function like Roblox's, so a
// bad argument reads "invalid argument #1 to 'wait' (number expected, got
// table)" with no script position.
int rove_task_wait(lua_State* L) {
    double seconds = 0;
    const int type = lua_type(L, 1);
    if (type != LUA_TNONE && type != LUA_TNIL) {
        if (type != LUA_TNUMBER) luaL_typeerrorL(L, 1, "number");
        seconds = lua_tonumber(L, 1);
    }
    if (!(seconds >= 0)) seconds = 0;  // negative or NaN: next resumption
    if (seconds > 1e7) seconds = 1e7;  // about 115 days
    lua_settop(L, 0);
    lua_pushvalue(L, lua_upvalueindex(1));
    lua_pushnumber(L, seconds);
    return lua_yield(L, 2);
}
} // namespace

// Pushes task.wait, a C closure over the scheduler's yield marker (on top).
extern "C" void rove_vm_make_task_wait(lua_State* L) {
    lua_pushcclosurek(L, rove_task_wait, "wait", 1, nullptr);
}

// Roblox's task scheduler resumes a thread (task.spawn, waits, event handlers)
// on a fresh C-call budget: the resumed thread does not inherit the nesting of
// the code that resumed it. Nested scheduler resumptions are capped separately
// and the innermost one fails with "C stack overflow" (task.spawn recursing
// into itself runs 200 levels on Roblox).
namespace {
// The last scheduler resume that ended in an error, captured while the
// thread's frames and error value are still intact (mlua replaces the value
// with a traceback string afterwards). Read by the scheduler, which reports
// game-script errors the way Roblox does (ScriptContext.Error, LogService).
struct ResumeError {
    lua_State* co = nullptr;
    int is_string = 0;
    std::string message;
    // One line per Lua frame, innermost first: "<short_src>\x1f<line>\x1f<name>\n".
    std::string frames;
};
thread_local ResumeError resume_error;
constexpr size_t kResumeErrorMessageMax = 64 * 1024;
constexpr int kResumeErrorFramesMax = 64;

void capture_resume_error(lua_State* co)
{
    resume_error.co = co;
    resume_error.message.clear();
    resume_error.frames.clear();
    resume_error.is_string = 0;
    if (lua_gettop(co) > 0)
    {
        // A number is still a number here only for error(n, 0) and friends;
        // Roblox prints it like a string (error(5) is "Script:1: 5").
        const int type = lua_type(co, -1);
        if (type == LUA_TSTRING || type == LUA_TNUMBER)
        {
            lua_pushvalue(co, -1);
            size_t len = 0;
            const char* text = lua_tolstring(co, -1, &len);
            if (text)
                resume_error.message.assign(text, len < kResumeErrorMessageMax ? len : kResumeErrorMessageMax);
            lua_pop(co, 1);
            resume_error.is_string = 1;
        }
    }
    lua_Debug ar;
    int kept = 0;
    for (int level = 0; kept < kResumeErrorFramesMax && lua_getinfo(co, level, "sln", &ar); level++)
    {
        if (!ar.what || std::strcmp(ar.what, "C") == 0)
            continue;
        resume_error.frames += ar.short_src;
        resume_error.frames += '\x1f';
        resume_error.frames += std::to_string(ar.currentline);
        resume_error.frames += '\x1f';
        if (ar.name)
            resume_error.frames += ar.name;
        resume_error.frames += '\n';
        kept++;
    }
}
} // namespace

extern "C" int rove_resume_scheduled(lua_State* co, lua_State* from, int narg)
{
    static thread_local int depth = 0;
    const int limit = 201;
    const unsigned short saved = from->nCcalls;
    from->nCcalls = depth >= limit ? LUAI_MAXCCALLS : 0;
    depth++;
    const int status = narg == -1 ? lua_resumeerror(co, from) : lua_resume(co, from, narg);
    depth--;
    from->nCcalls = saved;
    if (status != LUA_OK && status != LUA_YIELD && status != LUA_ERRMEM)
        capture_resume_error(co);
    return status;
}

// The error captured for `co` by its last failed scheduler resume, if that was
// the most recent failure. Pointers stay valid until the next failed resume.
extern "C" int rove_resume_error(lua_State* co, const char** message, size_t* message_len, int* is_string,
    const char** frames, size_t* frames_len)
{
    if (resume_error.co != co)
        return 0;
    *message = resume_error.message.data();
    *message_len = resume_error.message.size();
    *is_string = resume_error.is_string;
    *frames = resume_error.frames.data();
    *frames_len = resume_error.frames.size();
    return 1;
}

// table[s] for a string key, without creating the string: every Luau string is
// interned, so a key that is not in the string table is in no table. Nothing
// here allocates or raises, so callers need no protected call (the host looks
// an instance handle up by id on every instance it hands to a script).
// Pushes the value (nil when absent).
extern "C" void rove_vm_rawget_existing_str(lua_State* L, int idx, const char* s, size_t len) {
    const TValue* t = luaA_toobject(L, idx);
    if (t != nullptr && ttistable(t)) {
        global_State* g = L->global;
        const unsigned int hash = luaS_hash(s, len);
        for (TString* el = g->strt.hash[lmod(hash, g->strt.size)]; el != nullptr; el = el->next) {
            if (el->len == len && std::memcmp(s, getstr(el), len) == 0) {
                setobj2s(L, L->top, luaH_getstr(hvalue(t), el));
                L->top++;
                return;
            }
        }
    }
    setnilvalue(L->top);
    L->top++;
}

// Writes "chunk:line" for the innermost Lua function running on L (skipping
// native frames) into out and returns 1, or returns 0. For the host's
// sampling of where scripts spend their time.
extern "C" int rove_vm_sample_location(lua_State* L, char* out, int cap) {
    lua_Debug ar;
    for (int level = 0; level < 4; level++) {
        if (!lua_getinfo(L, level, "sl", &ar)) return 0;
        if (ar.currentline > 0) {
            std::snprintf(out, size_t(cap), "%s:%d", ar.short_src, ar.currentline);
            return 1;
        }
    }
    return 0;
}

// How many VM interrupt points (loop iterations, calls) pass before the VM
// calls the interrupt hook again; see global_State::roveInterruptCountdown.
extern "C" void rove_vm_set_interrupt_countdown(lua_State* L, int count) {
    L->global->roveInterruptCountdown = count;
}

// Vector3 fast paths. A vector is a native Luau value, and scripts build and
// combine millions of them: going through the host's general callback layer
// for `Vector3.new(x, y, z)`, `v.Magnitude` or `v:Dot(w)` cost 20-60x what
// the arithmetic does. Each function answers the plain, well-typed case here
// and hands everything else (argument conversion, errors, other members) to
// the host function in upvalue 1, so behaviour is unchanged.
static int vector_fallback(lua_State* L, int nargs, int nresults) {
    lua_pushvalue(L, lua_upvalueindex(1));
    lua_insert(L, 1);
    rove_mark_host_frame(L);
    const bool neutral = L->nCcalls > 0;
    if (neutral) L->nCcalls--;
    const int status = lua_pcall(L, nargs, nresults, 0);
    if (neutral) L->nCcalls++;
    if (status != LUA_OK) {
        // The host adds the calling script's position to argument errors
        // from the frame below it, which is this one; add the script's.
        size_t len = 0;
        const char* msg = lua_type(L, -1) == LUA_TSTRING ? lua_tolstring(L, -1, &len) : nullptr;
        if (msg != nullptr && (std::strncmp(msg, "invalid argument #", 18) == 0 ||
                               std::strncmp(msg, "missing argument #", 18) == 0)) {
            luaL_where(L, 1);
            lua_insert(L, -2);
            lua_concat(L, 2);
        }
        lua_error(L);
    }
    return nresults == LUA_MULTRET ? lua_gettop(L) : nresults;
}

// The same fallback for the host's own native front ends (fast_paths.rs).
extern "C" int rove_vm_fast_fallback(lua_State* L, int nargs, int nresults) {
    return vector_fallback(L, nargs, nresults);
}

static int vector3_new(lua_State* L) {
    const int n = lua_gettop(L);
    float c[3] = {0.0f, 0.0f, 0.0f};
    for (int i = 0; i < 3 && i < n; i++) {
        const int type = lua_type(L, i + 1);
        if (type == LUA_TNUMBER) {
            c[i] = float(lua_tonumber(L, i + 1));
        } else if (type != LUA_TNIL) {
            return vector_fallback(L, n, 1);
        }
    }
    lua_pushvector(L, c[0], c[1], c[2]);
    return 1;
}

static int vector_index(lua_State* L) {
    lua_settop(L, 2);
    size_t len = 0;
    const char* key = lua_type(L, 2) == LUA_TSTRING ? lua_tolstring(L, 2, &len) : nullptr;
    // v:X() is no method call on Roblox: the host reports it.
    if (key != nullptr && lua_isvector(L, 1) && !rove_vm_index_by_namecall(L, key, len)) {
        const float* v = lua_tovector(L, 1);
        if (len == 9 && (std::memcmp(key, "Magnitude", 9) == 0 || std::memcmp(key, "magnitude", 9) == 0)) {
            const float m = std::sqrt(v[0] * v[0] + v[1] * v[1] + v[2] * v[2]);
            lua_pushnumber(L, double(m));
            return 1;
        }
        if (len == 4 && (std::memcmp(key, "Unit", 4) == 0 || std::memcmp(key, "unit", 4) == 0)) {
            const float inv = 1.0f / std::sqrt(v[0] * v[0] + v[1] * v[1] + v[2] * v[2]);
            lua_pushvector(L, v[0] * inv, v[1] * inv, v[2] * inv);
            return 1;
        }
        if (len == 1) {
            const int at = (key[0] | ' ') - 'x';
            if (at >= 0 && at < 3) {
                lua_pushnumber(L, double(v[at]));
                return 1;
            }
        }
    }
    return vector_fallback(L, 2, 1);
}

// Each replaces the host function on top of the stack with its fast path.
extern "C" void rove_vm_wrap_vector3_new(lua_State* L) {
    lua_pushcclosurek(L, vector3_new, "new", 1, nullptr);
}
extern "C" void rove_vm_wrap_vector_index(lua_State* L) {
    lua_pushcclosurek(L, vector_index, nullptr, 1, nullptr);
}

// GetChildren/GetDescendants in one call: with the instance handle cache and a
// result table presized to n array slots at cache_idx and result_idx, stores
// cache[ids[i]] at result[i + 1] for every id that already has a handle and
// writes the indexes of the others to `missing`. Pushes how many are missing.
// Looks up without creating strings and stores into existing array slots, so
// nothing allocates or raises (per-element host calls were most of the cost).
extern "C" void rove_vm_fill_cached_instances(lua_State* L, int cache_idx, int result_idx,
    const char* const* ids, const size_t* lens, size_t n, size_t* missing) {
    const TValue* cache_tv = luaA_toobject(L, cache_idx);
    const TValue* result_tv = luaA_toobject(L, result_idx);
    size_t count = 0;
    if (cache_tv == nullptr || result_tv == nullptr || !ttistable(cache_tv) || !ttistable(result_tv)) {
        for (size_t i = 0; i < n; i++) missing[i] = i;
        lua_pushnumber(L, double(n));
        return;
    }
    LuaTable* cache = hvalue(cache_tv);
    LuaTable* result = hvalue(result_tv);
    global_State* g = L->global;
    for (size_t i = 0; i < n; i++) {
        const char* s = ids[i];
        const size_t len = lens[i];
        const TValue* value = nullptr;
        const unsigned int hash = luaS_hash(s, len);
        for (TString* el = g->strt.hash[lmod(hash, g->strt.size)]; el != nullptr; el = el->next) {
            if (el->len == len && std::memcmp(s, getstr(el), len) == 0) {
                value = luaH_getstr(cache, el);
                break;
            }
        }
        if (value != nullptr && ttisuserdata(value) && i < size_t(result->sizearray) && !result->readonly) {
            setobj2t(L, &result->array[i], value);
            luaC_barriert(L, result, value);
        } else {
            missing[count++] = i;
        }
    }
    lua_pushnumber(L, double(count));
}

// Pushes the string when it is already interned and returns 1; pushes nothing
// and returns 0 otherwise. Finding an existing string allocates nothing and
// cannot raise, so the host needs no protected call for it (property names,
// instance ids and table field names are pushed over and over).
extern "C" int rove_vm_push_existing_str(lua_State* L, const char* s, size_t len) {
    global_State* g = L->global;
    const unsigned int hash = luaS_hash(s, len);
    for (TString* el = g->strt.hash[lmod(hash, g->strt.size)]; el != nullptr; el = el->next) {
        if (el->len == len && std::memcmp(s, getstr(el), len) == 0) {
            // Like luaS_newlstr: a string waiting to be swept is live again.
            if (isdead(g, obj2gco(el))) changewhite(obj2gco(el));
            luaC_threadbarrier(L);
            setsvalue(L, L->top, el);
            L->top++;
            return 1;
        }
    }
    return 0;
}

// With a table, a key and a value on top of the stack: when the key names a
// slot of the table's array part, stores the value there and returns 1. Such
// a store allocates nothing and cannot raise, so the host needs no protected
// call for it (filling the result of GetChildren was one per element). The
// stack is left as it was.
extern "C" int rove_vm_rawset_array_slot(lua_State* L) {
    const TValue* t = L->top - 3;
    const TValue* k = L->top - 2;
    if (!ttistable(t) || !ttisnumber(k)) return 0;
    LuaTable* h = hvalue(t);
    const double n = nvalue(k);
    if (h->readonly || !(n >= 1 && n <= double(h->sizearray))) return 0;
    const int i = int(n);
    if (double(i) != n) return 0;
    setobj2t(L, &h->array[i - 1], L->top - 1);
    luaC_barriert(L, h, L->top - 1);
    return 1;
}

// Replaces the four values on top (an Instance metatable's generated __index,
// its field getters, its methods and the host's own __index) with the native
// instance_index over them.
extern "C" void rove_vm_wrap_instance_index(lua_State* L) {
    lua_pushcclosurek(L, instance_index, nullptr, 4, nullptr);
}

// Pops the type's methods, field getters and __index; pushes its __namecall.
extern "C" void rove_vm_make_userdata_namecall(lua_State* L) {
    lua_pushcclosurek(L, userdata_namecall, "Rove.__namecall", 3, continuation);
}

namespace {
// Engine globals __index (upvalue: the VM's globals table). The DataModel and
// Workspace can arrive after the engine table is built, so `game` and
// `workspace` are read from the live globals; every other missing name is
// nil. Every `game` or `workspace` a game script mentions comes through here
// (as a host callback it cost about forty times a table read).
int engine_env_index(lua_State* L) {
    if (lua_type(L, 2) == LUA_TSTRING) {
        size_t len = 0;
        const char* name = lua_tolstring(L, 2, &len);
        if ((len == 4 && std::memcmp(name, "game", 4) == 0) || (len == 9 && std::memcmp(name, "workspace", 9) == 0)) {
            lua_pushvalue(L, 2);
            lua_rawget(L, lua_upvalueindex(1));
            return 1;
        }
    }
    lua_pushnil(L);
    return 1;
}
} // namespace

// Replaces the globals table on top with the engine globals' __index.
extern "C" void rove_vm_make_engine_env_index(lua_State* L) {
    lua_pushcclosurek(L, engine_env_index, nullptr, 1, nullptr);
}

// Pops executor globals, engine globals and the shared-value table; pushes the
// executor job environment's __index (executor_env_index).
extern "C" void rove_vm_make_executor_env_index(lua_State* L) {
    lua_pushcclosurek(L, executor_env_index, nullptr, 3, nullptr);
}

namespace {
// The closures luau_load prebuilds for DUPCLOSURE constants carry the load
// environment. Rebind them to the script's environment (the function on the
// stack) so the running chunk reuses them, as when Roblox loads a script
// straight into its own environment: otherwise each such function exists
// twice (the stale prebuilt one plus the one the chunk makes), which
// filtergc/getgc observe (sUNC filtergc expects exactly one).
void rebind_constant_closures(lua_State* L, Proto* p, LuaTable* env, int depth) {
    if (depth > 200) return;
    for (int i = 0; i < p->sizek; ++i) {
        if (!ttisfunction(&p->k[i])) continue;
        Closure* c = clvalue(&p->k[i]);
        if (c->isC) continue;
        bool child = false;
        for (int j = 0; j < p->sizep; ++j)
            if (p->p[j] == c->l.p) { child = true; break; }
        if (!child) continue;
        c->env = env;
        luaC_objbarrier(L, c, env);
    }
    for (int j = 0; j < p->sizep; ++j)
        rebind_constant_closures(L, p->p[j], env, depth + 1);
}
}

extern "C" void rove_vm_rebind_constant_closures(lua_State* L) {
    if (!lua_isLfunction(L, -1)) return;
    Closure* f = clvalue(luaA_toobject(L, -1));
    rebind_constant_closures(L, f->l.p, f->env, 0);
}
