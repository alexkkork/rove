// Safe ABI callbacks for introspection of this pinned, in-process Luau VM.
// The VM heap traversal uses Luau's own GC visitor; it does not read another
// process and never returns objects already marked dead by the collector.
#include "lua.h"
#include "lualib.h"
#include "lapi.h"
#include "lstate.h"
#include "lobject.h"
#include "lgc.h"
#include "ltm.h"
#include "lmem.h"
#include "lfunc.h"
#include "ltable.h"
#include <Luau/Bytecode.h>
#include <cstring>
#include <Luau/BytecodeUtils.h>
#include <algorithm>
#include <cmath>
#include <cstdint>
#include <limits>
#include <stdexcept>
#include <string>
#include <vector>

namespace {
int checked_index(lua_State* L, int index, int minimum) {
    const double value = luaL_checknumber(L, index);
    if (!std::isfinite(value) || std::trunc(value) != value || value < minimum || value > INT32_MAX) {
        luaL_error(L, "debug index or level out of range");
        return minimum;
    }
    return static_cast<int>(value);
}

Closure* checked_lclosure(lua_State* L, int index) {
    if (lua_type(L, index) == LUA_TNUMBER) {
        const int level = checked_index(L, index, 0);
        if (level >= L->ci - L->base_ci) {
            luaL_error(L, "stack level out of range");
            return nullptr;
        }
        CallInfo* frame = L->ci - level;
        if (!isLfunction(frame->func)) {
            luaL_error(L, "Luau closure required");
            return nullptr;
        }
        return clvalue(frame->func);
    }
    luaL_checktype(L, index, LUA_TFUNCTION);
    if (!lua_isLfunction(L, index)) {
        luaL_error(L, "Luau closure required");
        return nullptr;
    }
    return clvalue(luaA_toobject(L, index));
}

struct GcSnapshot {
    lua_State* state;
    Proto* prototype = nullptr;
    bool include_tables = false;
    GCObject* excluded = nullptr;
    int count = 0;
    bool write_results = false;
};

void push_gc_object(lua_State* L, GCObject* object);

bool visit_gc(void* context, lua_Page*, GCObject* object) {
    GcSnapshot& snapshot = *static_cast<GcSnapshot*>(context);
    if (isdead(snapshot.state->global, object))
        return false;

    const bool include = snapshot.prototype
        ? object->gch.tt == LUA_TFUNCTION && !object->cl.isC && !object->cl.inactive &&
              !object->cl.preload && object->cl.l.p == snapshot.prototype
        : object->gch.tt == LUA_TFUNCTION || object->gch.tt == LUA_TUSERDATA ||
              (snapshot.include_tables && object->gch.tt == LUA_TTABLE);
    if (!include || object == snapshot.excluded)
        return false;

    if (snapshot.write_results) {
        // The exact result array capacity is allocated before this pass, so
        // inserting an integer slot cannot resize the table or trigger GC.
        push_gc_object(snapshot.state, object);
        lua_rawseti(snapshot.state, -2, ++snapshot.count);
    } else {
        ++snapshot.count;
    }
    return false;
}

// Drop unreachable objects before counting the snapshot. A second pass fills
// the result table directly, avoiding a native pointer vector and avoiding
// allocating a large Luau table while the collector is stopped.
void collect_before_snapshot(lua_State* L) {
    if (lua_gc(L, LUA_GCISRUNNING, 0) != 0)
        lua_gc(L, LUA_GCCOLLECT, 0);
}

// Prototype inspection must not collect the very closures it is inspecting.
// Pause only for the two-pass snapshot and its exactly sized result array.
// The pinned VM uses C++ exceptions, so the threshold is restored on OOM too.
struct PrototypeSnapshotGuard {
    global_State* global;
    size_t threshold;
    explicit PrototypeSnapshotGuard(lua_State* L)
        : global(L->global), threshold(global->GCthreshold) {
        global->GCthreshold = SIZE_MAX;
    }
    ~PrototypeSnapshotGuard() { global->GCthreshold = threshold; }
};

void push_gc_object(lua_State* L, GCObject* object) {
    TValue value;
    value.value.gc = object;
    value.tt = object->gch.tt;
    luaA_pushvalue(L, &value);
}

void append_u32(std::string& output, uint32_t value) {
    for (int i = 0; i < 4; ++i)
        output.push_back(char(value >> (i * 8)));
}

void canonical_proto(lua_State* L, std::string& output, const Proto* proto, int depth = 0) {
    if (depth > 128 || output.size() > 64 * 1024 * 1024)
        throw std::runtime_error("function prototype traversal limit exceeded");
    const bool hook_forward = (proto->execflags & PEF_HOOK_FORWARD) != 0;
    output.push_back(char(hook_forward ? proto->hook_numparams : proto->numparams));
    output.push_back(char(
        hook_forward ? ((proto->execflags & PEF_HOOK_VARARG) != 0 ? 1 : 0) : proto->is_vararg));
    output.push_back(char(proto->nups));
    append_u32(output, static_cast<uint32_t>(proto->sizek));
    std::vector<bool> imports(static_cast<size_t>(proto->sizek), false);
    for (int pc = 0; pc < proto->sizecode;) {
        const auto op = LuauOpcode(LUAU_INSN_OP(proto->code[pc]));
        if (op == LOP_GETIMPORT) {
            const int index = LUAU_INSN_D(proto->code[pc]);
            if (index >= 0 && index < proto->sizek)
                imports[static_cast<size_t>(index)] = true;
        }
        pc += Luau::getOpLength(op);
    }
    for (int i = 0; i < proto->sizek; ++i) {
        const TValue& value = proto->k[i];
        if (imports[static_cast<size_t>(i)]) {
            output.push_back('I');
            continue;
        }
        output.push_back(char(ttype(&value)));
        if (ttisstring(&value)) {
            const TString* string = tsvalue(&value);
            append_u32(output, string->len);
            output.append(getstr(string), string->len);
        } else if (ttisnumber(&value)) {
            uint64_t bits;
            const double number = nvalue(&value);
            std::memcpy(&bits, &number, sizeof(bits));
            for (int j = 0; j < 8; ++j)
                output.push_back(char(bits >> (j * 8)));
        } else if (ttisboolean(&value)) {
            output.push_back(char(bvalue(&value)));
        } else if (ttisvector(&value)) {
            for (int j = 0; j < LUA_VECTOR_SIZE; ++j) {
                uint32_t bits;
                const float number = vvalue(&value)[j];
                std::memcpy(&bits, &number, sizeof(bits));
                append_u32(output, bits);
            }
        } else if (ttistable(&value)) {
            const LuaTable* table = hvalue(&value);
            std::vector<std::string> keys;
            for (int j = 0; j < sizenode(table); ++j) {
                TValue key_value;
                getnodekey(L, &key_value, &table->node[j]);
                if (ttisstring(&key_value)) {
                    const TString* key = tsvalue(&key_value);
                    keys.emplace_back(getstr(key), key->len);
                }
            }
            std::sort(keys.begin(), keys.end());
            append_u32(output, static_cast<uint32_t>(keys.size()));
            for (const auto& key : keys) {
                append_u32(output, static_cast<uint32_t>(key.size()));
                output.append(key);
            }
        } else if (isLfunction(&value)) {
            canonical_proto(L, output, clvalue(&value)->l.p, depth + 1);
        }
    }
    append_u32(output, static_cast<uint32_t>(proto->sizecode));
    for (int pc = 0; pc < proto->sizecode;) {
        Instruction instruction = proto->code[pc];
        auto op = LuauOpcode(LUAU_INSN_OP(instruction));
        if (op == LOP_BREAK && proto->debuginsn) {
            op = LuauOpcode(proto->debuginsn[pc]);
            instruction = (instruction & ~Instruction(255)) | Instruction(op);
        }
        if (op == LOP_GETGLOBAL || op == LOP_SETGLOBAL || op == LOP_GETTABLEKS ||
            op == LOP_SETTABLEKS || op == LOP_NAMECALL)
            instruction &= 0x00ffffffu;
        append_u32(output, instruction);
        const int length = Luau::getOpLength(op);
        for (int j = 1; j < length; ++j)
            append_u32(output, proto->code[pc + j]);
        pc += length;
    }
    append_u32(output, static_cast<uint32_t>(proto->sizep));
    for (int i = 0; i < proto->sizep; ++i)
        canonical_proto(L, output, proto->p[i], depth + 1);
}
} // namespace

extern "C" {

int rove_vm_getgc(lua_State* L) {
    const bool include_tables = lua_toboolean(L, 1) != 0;
    if (!lua_checkstack(L, 3)) {
        luaL_error(L, "stack space unavailable");
        return 0;
    }
    collect_before_snapshot(L);
    PrototypeSnapshotGuard guard(L);
    GcSnapshot count{L, nullptr, include_tables};
    luaM_visitgco(L, &count, visit_gc);
    lua_createtable(L, count.count, 0);
    GcSnapshot fill{L, nullptr, include_tables, gcvalue(luaA_toobject(L, -1)), 0, true};
    luaM_visitgco(L, &fill, visit_gc);
    return 1;
}

int rove_vm_getconstants(lua_State* L) {
    Proto* proto = checked_lclosure(L, 1)->l.p;
    lua_createtable(L, proto->sizek, 0);
    for (int index = 0; index < proto->sizek; ++index) {
        // A GETIMPORT cache is an implementation detail, not a literal constant.
        if (ttisfunction(&proto->k[index]))
            lua_pushnil(L);
        else
            luaA_pushvalue(L, &proto->k[index]);
        lua_rawseti(L, -2, index + 1);
    }
    return 1;
}

int rove_vm_getconstant(lua_State* L) {
    Proto* proto = checked_lclosure(L, 1)->l.p;
    const int index = checked_index(L, 2, 1);
    if (index < 1 || index > proto->sizek) {
        luaL_error(L, "constant index out of range");
        return 0;
    }
    if (ttisfunction(&proto->k[index - 1]))
        lua_pushnil(L);
    else
        luaA_pushvalue(L, &proto->k[index - 1]);
    return 1;
}

int rove_vm_setconstant(lua_State* L) {
    Proto* proto = checked_lclosure(L, 1)->l.p;
    const int index = checked_index(L, 2, 1);
    luaL_checkany(L, 3);
    if (index < 1 || index > proto->sizek) {
        luaL_error(L, "constant index out of range");
        return 0;
    }

    const TValue* replacement = luaA_toobject(L, 3);
    TValue* slot = &proto->k[index - 1];
    if (ttype(replacement) != ttype(slot) ||
        (!ttisnil(replacement) && !ttisboolean(replacement) && !ttisnumber(replacement) &&
         !ttisstring(replacement))) {
        luaL_error(L, "constant replacement must preserve its primitive type");
        return 0;
    }

    // Imported-function cache entries are function TValue slots, so the
    // primitive type check above rejects them. Keep the write barrier because
    // replacing a primitive can still change the Proto's collector edges.
    setobj(L, slot, replacement);
    luaC_barrier(L, proto, replacement);
    lua_setsafeenv(L, LUA_GLOBALSINDEX, 0);
    return 0;
}

int rove_vm_functiondata(lua_State* L) {
    Closure* closure = checked_lclosure(L, 1);
    try {
        std::string bytes;
        canonical_proto(L, bytes, closure->l.p);
        lua_pushlstring(L, bytes.data(), bytes.size());
        return 1;
    } catch (const std::exception& error) {
        luaL_error(L, "getfunctionhash: %s", error.what());
        return 0;
    }
}

void rove_vm_pushproto(lua_State* L, Closure* parent, Proto* proto, int active) {
    if (active) {
        if (!lua_checkstack(L, 3)) {
            luaL_error(L, "stack space unavailable");
            return;
        }
        PrototypeSnapshotGuard guard(L);
        GcSnapshot count{L, proto, false};
        luaM_visitgco(L, &count, visit_gc);
        lua_createtable(L, count.count, 0);
        GcSnapshot fill{L, proto, false, gcvalue(luaA_toobject(L, -1)), 0, true};
        luaM_visitgco(L, &fill, visit_gc);
    } else {
        Closure* closure = luaF_newLclosure(L, proto->nups, parent->env, proto);
        closure->inactive = 1;
        TValue value;
        setclvalue(L, &value, closure);
        luaA_pushvalue(L, &value);
    }
}

int rove_vm_getproto(lua_State* L) {
    Closure* closure = checked_lclosure(L, 1);
    const int index = checked_index(L, 2, 1);
    if (index > closure->l.p->sizep) {
        luaL_error(L, "prototype index out of range");
        return 0;
    }
    rove_vm_pushproto(L, closure, closure->l.p->p[index - 1], lua_toboolean(L, 3));
    return 1;
}

int rove_vm_getprotos(lua_State* L) {
    Closure* closure = checked_lclosure(L, 1);
    lua_createtable(L, closure->l.p->sizep, 0);
    for (int index = 0; index < closure->l.p->sizep; ++index) {
        rove_vm_pushproto(L, closure, closure->l.p->p[index], 0);
        lua_rawseti(L, -2, index + 1);
    }
    return 1;
}

bool is_hook_forwarder(const CallInfo* frame) {
    return isLua(frame) && frame->p != nullptr &&
        (frame->p->execflags & PEF_HOOK_FORWARD) != 0;
}

// Debug stack access is defined over the VM register slots in a running Luau
// frame, including temporary registers without source-level local names.
// A stack level counted the way scripts see it: hookfunction's forwarding
// stubs are not frames of their own (an executor that hooks in place has
// none), so level 2 inside a hook is the hooked function's caller (sUNC
// debug.getstack/setstack on a hooked game function).
int effective_level(lua_State* target, int level) {
    const ptrdiff_t depth = target->ci - target->base_ci;
    int distance = 0;
    while (distance < depth && is_hook_forwarder(target->ci - distance))
        ++distance;
    int seen = 0;
    while (seen < level && distance < depth) {
        ++distance;
        if (distance >= depth)
            return distance;
        if (!is_hook_forwarder(target->ci - distance))
            ++seen;
    }
    return distance;
}

CallInfo* checked_stack_frame(
    lua_State* L,
    lua_State* target,
    int level_argument,
    int* out_distance = nullptr
) {
    const int level = checked_index(L, level_argument, 0);
    if (target != L) {
        const int status = lua_costatus(L, target);
        if (status == LUA_COFIN || status == LUA_COERR) {
            luaL_error(L, "stack level out of range");
            return nullptr;
        }
    }
    const int distance = effective_level(target, level);
    if (distance >= target->ci - target->base_ci) {
        luaL_error(L, "stack level out of range");
        return nullptr;
    }

    CallInfo* frame = target->ci - distance;
    if (!isLua(frame) || (frame->flags & LUA_CALLINFO_NATIVE)) {
        luaL_error(L, "interpreted Luau frame required");
        return nullptr;
    }
    if (out_distance)
        *out_distance = distance;
    return frame;
}

// Upper bound of inspectable/writable slots for `frame`. On another thread
// (`target != L`), slots at or above `target->top` are unmarked by GC and
// wiped by `clearstack`, and slots at or above `(frame + 1)->func` overlap
// active child frames (such as `coroutine.yield` or `coroutine.resume`).
StkId stack_frame_top(const lua_State* L, const lua_State* target, const CallInfo* frame) {
    StkId limit = frame->top;
    if (target != L) {
        if (target->top < limit)
            limit = target->top;
        if (frame < target->ci && (frame + 1)->func < limit)
            limit = (frame + 1)->func;
    }
    return limit;
}

void reserve_debug_stack_output(lua_State* L) {
    StkId protected_top = L->top;
    // The current C frame's top is reserved capacity, not caller registers.
    // lua_checkstack expands it, so it must not define this boundary.
    for (CallInfo* frame = L->base_ci; frame < L->ci; ++frame)
        if (frame->top > protected_top)
            protected_top = frame->top;
    const ptrdiff_t protected_offset = protected_top - L->stack;
    const ptrdiff_t gap = protected_top - L->top;
    if (gap > INT32_MAX - 2 || !lua_checkstack(L, static_cast<int>(gap) + 2)) {
        luaL_error(L, "stack space unavailable");
        return;
    }

    // Stack growth rebases pointers without collecting. Extend the live range
    // without lua_settop, which would replace caller registers with nil. The
    // pinned collector clears unmarked slots before reclaiming their objects.
    // The result and its temporary value can now be pushed above every caller.
    luaC_threadbarrier(L);
    L->top = L->stack + protected_offset;
}

lua_State* resolve_stack_target(lua_State* L, int& arg_offset) {
    if (lua_isthread(L, 1)) {
        arg_offset = 1;
        return lua_tothread(L, 1);
    }
    arg_offset = 0;
    return L;
}

int rove_vm_getstack(lua_State* L) {
    int arg_offset = 0;
    lua_State* target = resolve_stack_target(L, arg_offset);

    int distance = 0;
    CallInfo* frame = checked_stack_frame(L, target, arg_offset + 1, &distance);
    const StkId frame_top = stack_frame_top(L, target, frame);
    const ptrdiff_t register_count = frame_top - frame->base;
    if (register_count < 0 || register_count > INT32_MAX) {
        luaL_error(L, "stack frame is unavailable");
        return 0;
    }

    if (!lua_isnoneornil(L, arg_offset + 2)) {
        const int index = checked_index(L, arg_offset + 2, 1);
        if (index > register_count) {
            luaL_error(L, "stack index out of range");
            return 0;
        }
        reserve_debug_stack_output(L);
        frame = target->ci - distance;
        luaA_pushvalue(L, frame->base + (index - 1));
        return 1;
    }

    reserve_debug_stack_output(L);
    lua_createtable(L, static_cast<int>(register_count), 0);
    // Table creation can run GC and move the CallInfo array, so resolve the
    // source frame again before iterating its registers.
    frame = target->ci - distance;
    const int result = lua_absindex(L, -1);
    // Access frame->base afresh: table allocation or GC may relocate the VM
    // value stack and update the CallInfo pointers.
    for (int index = 1; index <= register_count; ++index) {
        luaA_pushvalue(L, frame->base + (index - 1));
        lua_rawseti(L, result, index);
    }
    return 1;
}

int rove_vm_setstack(lua_State* L) {
    int arg_offset = 0;
    lua_State* target = resolve_stack_target(L, arg_offset);

    CallInfo* frame = checked_stack_frame(L, target, arg_offset + 1);
    const int index = checked_index(L, arg_offset + 2, 1);
    luaL_checkany(L, arg_offset + 3);
    const StkId frame_top = stack_frame_top(L, target, frame);
    const ptrdiff_t register_count = frame_top - frame->base;
    if (register_count < 0 || register_count > INT32_MAX) {
        luaL_error(L, "stack frame is unavailable");
        return 0;
    }
    if (index > register_count) {
        luaL_error(L, "stack index out of range");
        return 0;
    }

    StkId slot = frame->base + (index - 1);
    for (const CallInfo* child = frame + 1; child <= target->ci; ++child) {
        if (slot == child->func) {
            luaL_error(L, "cannot overwrite active call frame function");
            return 0;
        }
    }
    // For deeper frames on the current thread (level >= 2), refuse writes into
    // active child frames or above the active L->top (where GC clearstack wipes
    // values before returning to `frame`). Level 1 keeps full `frame->top`
    // access for temporary registers above `debug.setstack`'s call slot.
    if (target == L && frame < L->ci - 1 &&
        (slot >= (frame + 1)->func || slot >= L->top)) {
        luaL_error(L, "stack index out of range");
        return 0;
    }

    // Write the actual active register so ordinary VM reads observe the new
    // value; lua_setlocal only addresses slots with debug local metadata.
    luaC_threadbarrier(target);
    setobj2s(target, slot, luaA_toobject(L, arg_offset + 3));
    return 0;
}

} // extern "C"

namespace {
struct ThreadScan {
    std::vector<lua_State*> threads;
};
bool collect_threads(void* context, lua_Page*, GCObject* object) {
    auto& scan = *static_cast<ThreadScan*>(context);
    if (object->gch.tt == LUA_TTHREAD)
        scan.threads.push_back(gco2th(object));
    return false;
}
} // namespace

extern "C" {
// The `script` globals of every thread in this VM that is not finished:
// executors list running scripts this way (a script whose main body returned
// but which keeps a suspended coroutine still runs; one whose threads all
// finished does not; sUNC getrunningscripts).
int rove_vm_live_thread_scripts(lua_State* L) {
    if (!lua_checkstack(L, 4)) {
        luaL_error(L, "stack space unavailable");
        return 0;
    }
    PrototypeSnapshotGuard guard(L);
    ThreadScan scan;
    luaM_visitgco(L, &scan, collect_threads);
    lua_createtable(L, 0, 0);
    const int out = lua_gettop(L);
    int n = 0;
    for (lua_State* co : scan.threads) {
        if (co == L) continue;
        const int status = lua_costatus(L, co);
        if (status == LUA_COFIN || status == LUA_COERR) continue;
        // A script's environment is on its functions, not the thread: use
        // the innermost Luau function on the thread's call stack.
        LuaTable* env = nullptr;
        for (CallInfo* ci = co->ci; ci >= co->base_ci; --ci) {
            if (ci->func >= co->stack && ci->func < co->top && ttisfunction(ci->func) && !clvalue(ci->func)->isC) {
                env = clvalue(ci->func)->env;
                break;
            }
        }
        // A coroutine that was created but never resumed keeps its body
        // function in a stack slot, with no call frame yet.
        if (!env) {
            for (StkId slot = co->stack; slot < co->top; ++slot) {
                if (ttisfunction(slot) && !clvalue(slot)->isC) {
                    env = clvalue(slot)->env;
                    break;
                }
            }
        }
        if (!env) env = co->gt;
        if (!env) continue;
        sethvalue(L, L->top, env);
        L->top++;
        lua_rawgetfield(L, -1, "script");
        if (lua_type(L, -1) == LUA_TUSERDATA) {
            lua_rawseti(L, out, ++n);
            lua_pop(L, 1);
        } else {
            lua_pop(L, 2);
        }
    }
    return 1;
}
}

// Opt-in memory diagnostics (ROVE_MEMORY_DIAGNOSTICS): totals of this VM's
// heap by object kind, printed to stderr. Reads sizes only, never contents
// beyond Proto layout and userdata type names.
#include "lstring.h"
#include "ludata.h"
#include "lbuffer.h"
#include <cstdio>
#include <map>
#include <unordered_map>
namespace {
struct HeapTotals {
    lua_State* state;
    uint64_t count[32] = {};
    uint64_t bytes[32] = {};
    uint64_t proto_code = 0, proto_k = 0, proto_p = 0, proto_lineinfo = 0, proto_locvars = 0,
             proto_upvalues = 0, proto_typeinfo = 0, proto_debuginsn = 0, proto_feedback = 0;
    uint64_t table_array = 0, table_node = 0, table_meta = 0, table_empty = 0;
    uint64_t lclosures = 0, cclosures = 0, lclosure_bytes = 0, cclosure_bytes = 0;
    uint64_t big_strings = 0, big_string_bytes = 0;
    uint64_t thread_stack = 0, thread_ci = 0;
    uint64_t thread_yielded[2] = {}, thread_finished[2] = {}, thread_other[2] = {};
    std::unordered_map<uint64_t, std::pair<uint64_t, uint64_t>> code_hashes;
    std::map<std::string, std::pair<uint64_t, uint64_t>> udata_types;
    std::map<std::string, uint64_t> thread_sites;
    // Second report line: tables grouped by shape (metatable + up to five
    // string keys), Lua closures by their function's source line, C closures
    // by debug name. Shows which code made the objects.
    std::unordered_map<std::string, std::pair<uint64_t, uint64_t>> table_shapes;
    std::unordered_map<std::string, std::pair<uint64_t, uint64_t>> lclosure_sites;
    std::unordered_map<std::string, std::pair<uint64_t, uint64_t>> cclosure_names;
    std::unordered_map<const void*, int> metatable_ids;
    std::unordered_map<std::string, std::pair<uint64_t, uint64_t>> other_threads;
};
std::string clean(const char* s, size_t max) {
    std::string out;
    for (size_t i = 0; s[i] && out.size() < max; ++i) {
        char c = s[i];
        if (c != '"' && c != '\\' && (unsigned char)c >= 32 && (unsigned char)c < 127) out += c;
    }
    return out;
}
std::string table_shape(HeapTotals& t, LuaTable* h) {
    std::vector<std::string> keys;
    int nkeys = 0;
    if (h->node != &luaH_dummynode)
        for (int i = 0; i < sizenode(h); ++i) {
            const LuaNode& n = h->node[i];
            if (ttisnil(gval(&n))) continue;
            ++nkeys;
            if (ttisstring(&n.key)) keys.push_back(clean(svalue(&n.key), 24));
            else if (ttisnumber(&n.key)) keys.push_back("#n");
            else if (ttisuserdata(&n.key)) keys.push_back("#ud");
            else if (ttisthread(&n.key)) keys.push_back("#thread");
            else if (ttistable(&n.key)) keys.push_back("#table");
            else if (ttisfunction(&n.key)) keys.push_back("#fn");
            else keys.push_back("#other");
        }
    std::sort(keys.begin(), keys.end());
    keys.erase(std::unique(keys.begin(), keys.end()), keys.end());
    std::string shape;
    if (h->metatable) {
        auto it = t.metatable_ids.find(h->metatable);
        int id = it == t.metatable_ids.end() ? (t.metatable_ids[h->metatable] = int(t.metatable_ids.size()) + 1) : it->second;
        shape += "mt" + std::to_string(id);
        // A metatable's own string keys, for recognising it.
        LuaTable* m = h->metatable;
        int shown = 0;
        if (m->node != &luaH_dummynode)
            for (int i = 0; i < sizenode(m) && shown < 3; ++i)
                if (ttisstring(&m->node[i].key) && !ttisnil(gval(&m->node[i]))) {
                    shape += (shown ? "," : "(") + clean(svalue(&m->node[i].key), 16);
                    ++shown;
                }
        if (shown) shape += ")";
        shape += " ";
    }
    shape += "a" + std::string(h->sizearray ? (h->sizearray > 8 ? "+" : "1") : "0");
    shape += " n" + std::to_string(nkeys > 16 ? 17 : nkeys) + " {";
    for (size_t i = 0; i < keys.size() && i < 5; ++i) shape += (i ? "," : "") + keys[i];
    if (keys.size() > 5) shape += ",...";
    return shape + "}";
}

uint64_t proto_bytes(Proto* p) {
    return sizeof(Proto) + sizeof(Instruction) * p->sizecode + sizeof(Proto*) * p->sizep + sizeof(TValue) * p->sizek +
           p->sizelineinfo + sizeof(LocVar) * p->sizelocvars + sizeof(TString*) * p->sizeupvalues + p->sizetypeinfo +
           (p->debuginsn ? p->sizecode : 0) + sizeof(FeedbackVectorSlot) * p->feedbackvecsize;
}
bool heap_visit(void* context, lua_Page*, GCObject* o) {
    HeapTotals& t = *static_cast<HeapTotals*>(context);
    if (isdead(t.state->global, o))
        return false;
    uint8_t tt = o->gch.tt;
    uint64_t size = 0;
    switch (tt) {
    case LUA_TSTRING: {
        TString* ts = gco2ts(o);
        size = sizestring(ts->len);
        if (ts->len >= 1024) { t.big_strings++; t.big_string_bytes += size; }
        break;
    }
    case LUA_TTABLE: {
        LuaTable* h = gco2h(o);
        uint64_t node = h->node == &luaH_dummynode ? 0 : sizenode(h) * sizeof(LuaNode);
        uint64_t arr = h->sizearray * sizeof(TValue);
        size = sizeof(LuaTable) + node + arr;
        t.table_array += arr; t.table_node += node;
        if (h->metatable) t.table_meta++;
        if (!node && !arr) t.table_empty++;
        auto& e = t.table_shapes[table_shape(t, h)]; e.first++; e.second += size;
        break;
    }
    case LUA_TFUNCTION: {
        Closure* cl = gco2cl(o);
        if (cl->isC) {
            size = sizeCclosure(cl->nupvalues); t.cclosures++; t.cclosure_bytes += size;
            auto& e = t.cclosure_names[cl->c.debugname ? clean(getstr(cl->c.debugname), 40) : std::string("?")]; e.first++; e.second += size;
        } else {
            size = sizeLclosure(cl->nupvalues); t.lclosures++; t.lclosure_bytes += size;
            Proto* p = cl->l.p;
            std::string key = (p->source ? clean(getstr(p->source), 110) : std::string("?")) + ":" + std::to_string(p->linedefined);
            auto& e = t.lclosure_sites[key]; e.first++; e.second += size;
        }
        break;
    }
    case LUA_TUSERDATA: {
        Udata* u = gco2u(o);
        size = sizeudata(u->len);
        const char* name = "?";
        if (LuaTable* h = u->metatable) {
            if (h->node != &luaH_dummynode)
                for (int i = 0; i < sizenode(h); ++i) {
                    const LuaNode& n = h->node[i];
                    if (ttisstring(&n.key) && ttisstring(&n.val) && strcmp(svalue(&n.key), "__type") == 0) { name = svalue(&n.val); break; }
                }
        } else name = "nometa";
        auto& e = t.udata_types[name]; e.first++; e.second += size;
        break;
    }
    case LUA_TTHREAD: {
        lua_State* th = gco2th(o);
        t.thread_stack += sizeof(TValue) * th->stacksize; t.thread_ci += sizeof(CallInfo) * th->size_ci;
        size = sizeof(lua_State) + sizeof(TValue) * th->stacksize + sizeof(CallInfo) * th->size_ci;
        uint64_t* bucket = th->status == LUA_YIELD ? t.thread_yielded
                           : (th->status == LUA_OK && th->ci == th->base_ci && th->top == th->base) ? t.thread_finished
                                                                                                  : t.thread_other;
        bucket[0]++; bucket[1] += size;
        if (bucket == t.thread_other) {
            // Neither yielded nor finished: not started yet, running/normal, or ended by an error.
            const char* where = "?";
            int line = 0;
            for (CallInfo* ci = th->ci; ci >= th->base_ci; --ci)
                if (ci->func >= th->stack && ci->func < th->stack + th->stacksize && ttisfunction(ci->func) && !clvalue(ci->func)->isC) {
                    Proto* p = clvalue(ci->func)->l.p;
                    where = p->source ? getstr(p->source) : "?";
                    line = p->linedefined;
                    break;
                }
            // What the first value above the base is (a thread not started yet holds its function there).
            const char* held = "none";
            std::string heldAt;
            if (th->top > th->base) {
                const TValue* v = th->base;
                held = luaT_typenames[ttype(v)];
                if (ttisfunction(v) && !clvalue(v)->isC) {
                    Proto* p = clvalue(v)->l.p;
                    heldAt = std::string(p->source ? clean(getstr(p->source), 100) : "?") + ":" + std::to_string(p->linedefined);
                } else if (ttisfunction(v)) {
                    heldAt = clvalue(v)->c.debugname ? getstr(clvalue(v)->c.debugname) : "cfn";
                }
            }
            char key[360];
            snprintf(key, sizeof(key), "status=%d ci=%d top=%d stack=%s %s:%d held=%s %s", int(th->status), int(th->ci - th->base_ci),
                     int(th->top - th->base), th->stacksize > 1000 ? ">1000" : th->stacksize > 100 ? ">100" : "small",
                     clean(where, 120).c_str(), line, held, heldAt.c_str());
            auto& e = t.other_threads[key]; e.first++; e.second += size;
        }
        if (bucket != t.thread_finished) {
            // Where the thread waits: its innermost Luau function.
            const char* where = "?";
            int line = 0;
            for (CallInfo* ci = th->ci; ci >= th->base_ci; --ci)
                if (ci->func >= th->stack && ci->func < th->top && ttisfunction(ci->func) && !clvalue(ci->func)->isC) {
                    Proto* p = clvalue(ci->func)->l.p;
                    where = p->source ? getstr(p->source) : "?";
                    line = p->linedefined;
                    break;
                }
            char key[180];
            snprintf(key, sizeof(key), "%.150s:%d", where, line);
            t.thread_sites[key]++;
        }
        break;
    }
    case LUA_TBUFFER: size = sizebuffer(gco2buf(o)->len); break;
    case LUA_TPROTO: {
        Proto* p = gco2p(o);
        size = proto_bytes(p);
        t.proto_code += sizeof(Instruction) * p->sizecode; t.proto_k += sizeof(TValue) * p->sizek;
        t.proto_p += sizeof(Proto*) * p->sizep; t.proto_lineinfo += p->sizelineinfo;
        t.proto_locvars += sizeof(LocVar) * p->sizelocvars; t.proto_upvalues += sizeof(TString*) * p->sizeupvalues;
        t.proto_typeinfo += p->sizetypeinfo; t.proto_debuginsn += p->debuginsn ? p->sizecode : 0;
        t.proto_feedback += sizeof(FeedbackVectorSlot) * p->feedbackvecsize;
        uint64_t h = 1469598103934665603ull;
        const unsigned char* b = reinterpret_cast<const unsigned char*>(p->code);
        for (size_t i = 0; i < sizeof(Instruction) * size_t(p->sizecode); ++i) { h ^= b[i]; h *= 1099511628211ull; }
        h ^= uint64_t(p->sizek) << 32 ^ uint64_t(p->sizep) << 16 ^ uint64_t(p->linedefined);
        auto& e = t.code_hashes[h]; e.first++; e.second = size;
        break;
    }
    case LUA_TUPVAL: size = sizeof(UpVal); break;
    default: break;
    }
    if (tt < 32) { t.count[tt]++; t.bytes[tt] += size; }
    return false;
}
} // namespace

extern "C" void rove_vm_heap_report(lua_State* L, const char* label) {
    HeapTotals t;
    t.state = L;
    luaM_visitgco(L, &t, heap_visit);
    uint64_t dup_protos = 0, dup_bytes = 0;
    for (auto& [h, e] : t.code_hashes)
        if (e.first > 1) { dup_protos += e.first - 1; dup_bytes += (e.first - 1) * e.second; }
    std::string ud;
    std::vector<std::pair<uint64_t, std::string>> rows;
    for (auto& [k, e] : t.udata_types) rows.push_back({e.second, k});
    std::sort(rows.rbegin(), rows.rend());
    for (size_t i = 0; i < rows.size() && i < 12; ++i) {
        char buf[200];
        snprintf(buf, sizeof(buf), "%s[\"%.60s\",%llu,%llu]", i ? "," : "", rows[i].second.c_str(),
                 (unsigned long long)t.udata_types[rows[i].second].first, (unsigned long long)rows[i].first);
        ud += buf;
    }
    std::string sites;
    {
        std::vector<std::pair<uint64_t, std::string>> top;
        for (auto& [k, n] : t.thread_sites) top.push_back({n, k});
        std::sort(top.rbegin(), top.rend());
        for (size_t i = 0; i < top.size() && i < 10; ++i) {
            std::string k;
            for (char c : top[i].second) if (c != '"' && c != '\\' && (unsigned char)c >= 32) k += c;
            char buf[240];
            snprintf(buf, sizeof(buf), "%s[\"%s\",%llu]", i ? "," : "", k.c_str(), (unsigned long long)top[i].first);
            sites += buf;
        }
    }
    const char* names[32] = {};
    names[LUA_TSTRING] = "string"; names[LUA_TTABLE] = "table"; names[LUA_TFUNCTION] = "function";
    names[LUA_TUSERDATA] = "userdata"; names[LUA_TTHREAD] = "thread"; names[LUA_TBUFFER] = "buffer";
    names[LUA_TPROTO] = "proto"; names[LUA_TUPVAL] = "upval";
    std::string kinds;
    for (int i = 0; i < 32; ++i)
        if (names[i]) {
            char buf[120];
            snprintf(buf, sizeof(buf), "%s\"%s\":[%llu,%llu]", kinds.empty() ? "" : ",", names[i],
                     (unsigned long long)t.count[i], (unsigned long long)t.bytes[i]);
            kinds += buf;
        }
    fprintf(stderr,
            "MEMORY_DIAG_LUAU {\"label\":\"%s\",\"totalbytes\":%llu,\"cycle_end_bytes\":%llu,\"gcstate\":%d,\"gcgoal\":%d,\"kinds\":{%s},"
            "\"proto\":{\"code\":%llu,\"k\":%llu,\"p\":%llu,\"lineinfo\":%llu,\"locvars\":%llu,\"upvalues\":%llu,"
            "\"typeinfo\":%llu,\"debuginsn\":%llu,\"feedback\":%llu,\"duplicate_protos\":%llu,\"duplicate_bytes\":%llu},"
            "\"table\":{\"array\":%llu,\"node\":%llu,\"with_meta\":%llu,\"empty\":%llu},"
            "\"closure\":{\"lua\":[%llu,%llu],\"c\":[%llu,%llu]},\"big_strings\":[%llu,%llu],"
            "\"thread\":{\"stack\":%llu,\"ci\":%llu,\"yielded\":[%llu,%llu],\"finished\":[%llu,%llu],\"other\":[%llu,%llu],\"sites\":[%s]},\"userdata_types\":[%s]}\n",
            label, (unsigned long long)L->global->totalbytes, (unsigned long long)L->global->gcstats.endtotalsizebytes,
            int(L->global->gcstate), L->global->gcgoal, kinds.c_str(),
            (unsigned long long)t.proto_code, (unsigned long long)t.proto_k, (unsigned long long)t.proto_p,
            (unsigned long long)t.proto_lineinfo, (unsigned long long)t.proto_locvars, (unsigned long long)t.proto_upvalues,
            (unsigned long long)t.proto_typeinfo, (unsigned long long)t.proto_debuginsn, (unsigned long long)t.proto_feedback,
            (unsigned long long)dup_protos, (unsigned long long)dup_bytes, (unsigned long long)t.table_array,
            (unsigned long long)t.table_node, (unsigned long long)t.table_meta, (unsigned long long)t.table_empty,
            (unsigned long long)t.lclosures, (unsigned long long)t.lclosure_bytes, (unsigned long long)t.cclosures,
            (unsigned long long)t.cclosure_bytes, (unsigned long long)t.big_strings, (unsigned long long)t.big_string_bytes,
            (unsigned long long)t.thread_stack, (unsigned long long)t.thread_ci,
            (unsigned long long)t.thread_yielded[0], (unsigned long long)t.thread_yielded[1],
            (unsigned long long)t.thread_finished[0], (unsigned long long)t.thread_finished[1],
            (unsigned long long)t.thread_other[0], (unsigned long long)t.thread_other[1], sites.c_str(), ud.c_str());
    auto top = [](const std::unordered_map<std::string, std::pair<uint64_t, uint64_t>>& m, size_t n) {
        std::vector<std::pair<uint64_t, const std::string*>> rows;
        for (auto& [k, e] : m) rows.push_back({e.second, &k});
        std::sort(rows.begin(), rows.end(), [](auto& a, auto& b) { return a.first > b.first; });
        std::string out;
        for (size_t i = 0; i < rows.size() && i < n; ++i) {
            const auto& e = m.at(*rows[i].second);
            out += (i ? "," : "") + std::string("[\"") + *rows[i].second + "\"," + std::to_string(e.first) + "," + std::to_string(e.second) + "]";
        }
        return out;
    };
    fprintf(stderr, "MEMORY_DIAG_LUAU_SHAPES {\"label\":\"%s\",\"tables\":[%s],\"lua_closures\":[%s],\"c_closures\":[%s],\"other_threads\":[%s]}\n", label,
            top(t.table_shapes, 40).c_str(), top(t.lclosure_sites, 25).c_str(), top(t.cclosure_names, 15).c_str(),
            top(t.other_threads, 12).c_str());
}

// Idle-time collection. Luau's collector only advances when scripts
// allocate, so a VM that goes quiet keeps every object that died since its
// last cycle (up to the heap goal, twice the live heap) for as long as it
// stays quiet. Between frames the host lends the collector a little time:
// it finishes a cycle already under way, and starts one early when the heap
// has grown well past what the last cycle kept, or when no cycle has run for
// a while. It is the same incremental
// work allocation would trigger later; only its timing changes, as it would
// on a client with spare frame time.
//
// Returns 1 when a cycle finished during this call, else 0.
extern "C" int rove_vm_gc_idle(
    lua_State* L, double budget_seconds, int start_percent, size_t start_floor_bytes, double revisit_seconds) {
    global_State* g = L->global;
    if (g->GCthreshold == SIZE_MAX)
        return 0; // collector stopped by the host (debug inspection)
    if (g->gcstate == GCSpause) {
        const size_t kept = g->gcstats.endtotalsizebytes;
        if (kept == 0)
            return 0; // no cycle has finished yet: leave start-up to the allocator's pacing
        const size_t start_at = kept / 100 * size_t(start_percent) + start_floor_bytes;
        // Data can also die without the heap growing (a script drops a big
        // table and goes quiet): look again once in a while.
        const bool stale = lua_clock() - g->gcstats.endtimestamp >= revisit_seconds && g->totalbytes >= start_floor_bytes;
        if (g->totalbytes < start_at && !stale)
            return 0;
    }
    const double deadline = lua_clock() + budget_seconds;
    do {
        // 32 KB of allocation credit per step: about 64 KB of traversal at
        // the default step multiplier.
        if (lua_gc(L, LUA_GCSTEP, 32))
            return 1;
    } while (lua_clock() < deadline);
    return 0;
}

// Keep the collector's heap goal inside the VM's memory cap. Luau aims for
// twice what the last cycle kept, so a game whose live data is past half the
// cap fails with "not enough memory" although its data fits. When the cap is
// that close, aim lower (never under 110%) and run the collector
// proportionally faster, so each cycle still finishes before the heap
// reaches its goal. Far from the cap the configured settings apply as is.
//
// The cap counts what the allocator handed out (whole pages for small
// objects); the collector counts object bytes. `allocated_bytes` is the
// former now, so the cap is scaled to object bytes by the current ratio.
extern "C" void rove_vm_gc_fit(lua_State* L, size_t limit_bytes, size_t allocated_bytes, int base_goal, int base_stepmul) {
    global_State* g = L->global;
    int goal = base_goal;
    int stepmul = base_stepmul;
    const size_t kept = g->gcstats.endtotalsizebytes;
    if (limit_bytes > 0 && kept > 0) {
        if (allocated_bytes > g->totalbytes && g->totalbytes > 0)
            limit_bytes = size_t(double(limit_bytes) * double(g->totalbytes) / double(allocated_bytes));
        const size_t room = limit_bytes / 100 * 85;
        const size_t fit = room / (kept / 100 + 1);
        if (fit < size_t(base_goal)) {
            goal = fit < 110 ? 110 : int(fit);
            const int scaled = base_stepmul * (base_goal - 100) / (goal - 100);
            stepmul = scaled > 2000 ? 2000 : (scaled < base_stepmul ? base_stepmul : scaled);
            // The next cycle's start was placed for the old goal; between
            // cycles, move it to halfway between what was kept and the new
            // goal when it lies beyond that goal.
            const size_t heapgoal = kept / 100 * size_t(goal);
            if (g->gcstate == GCSpause && g->GCthreshold != SIZE_MAX && g->GCthreshold > heapgoal) {
                const size_t start = kept + (heapgoal - kept) / 2;
                g->GCthreshold = start > g->totalbytes ? start : g->totalbytes;
            }
        }
    }
    g->gcgoal = goal;
    g->gcstepmul = stepmul;
}

// Test hook for the idle collector: pretend the last cycle ended `seconds` ago.
extern "C" void rove_vm_gc_rewind_cycle_end(lua_State* L, double seconds) {
    L->global->gcstats.endtimestamp -= seconds;
}
