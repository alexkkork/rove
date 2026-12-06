// The editor's Luau checker, built to WebAssembly by build.sh.
//
// It runs Luau's own parser (the same luau0-src version Rove's runtime
// compiles scripts with, so the editor accepts exactly what Rove runs) and
// walks the tree once for a few light lints and the symbols the editor needs
// for completion, hover and go-to-definition. One call, one JSON answer:
//
//   e: syntax errors      [line, col, endLine, endCol, message]
//   w: lint warnings      [line, col, endLine, endCol, code, message]
//   s: declared symbols   [name, kind, line, col, endLine, endCol,
//                          scopeLine, scopeCol, scopeEndLine, scopeEndCol,
//                          a, b]   a/b: [line, col, endLine, endCol] or 0
//   f: fields of locals   [symbol, name, kind, line, col, endLine, endCol, a]
//
// Lines and columns are 0-based; columns count UTF-8 bytes (the JS side turns
// them into UTF-16 columns for Monaco).

#include "Luau/Ast.h"
#include "Luau/Lexer.h"
#include "Luau/Parser.h"
#include "Luau/ParseOptions.h"
#include "Luau/ParseResult.h"

#include <cstdlib>
#include <cstring>
#include <string>
#include <string_view>
#include <unordered_map>
#include <unordered_set>
#include <vector>

using namespace Luau;

#define EXPORT(name) extern "C" __attribute__((export_name(#name)))

// ---------- fatal errors ----------
// The parser throws only for fatal errors (nesting past the recursion limit;
// the error limit is off). WebAssembly here has no exception handling, so a
// throw records the error and traps; the JS side catches the trap, reads the
// error and starts a fresh instance.

static std::string fatalMessage;
static Location fatalLocation;

extern "C" void* __cxa_allocate_exception(size_t size) noexcept
{
    return std::malloc(size);
}

extern "C" [[noreturn]] void __cxa_throw(void* object, void*, void (*)(void*))
{
    // ParseError is the only exception type the Ast code throws.
    auto* error = static_cast<ParseError*>(object);
    fatalMessage = error->getMessage();
    fatalLocation = error->getLocation();
    __builtin_trap();
}

EXPORT(rv_fatal_line) unsigned rv_fatal_line() { return fatalLocation.begin.line; }
EXPORT(rv_fatal_col) unsigned rv_fatal_col() { return fatalLocation.begin.column; }
EXPORT(rv_fatal_message) const char* rv_fatal_message() { return fatalMessage.c_str(); }

// ---------- memory for the JS side ----------

EXPORT(rv_alloc) char* rv_alloc(size_t size) { return static_cast<char*>(std::malloc(size)); }
EXPORT(rv_free) void rv_free(char* p) { std::free(p); }

// ---------- known globals ----------

static std::unordered_set<std::string> knownGlobals;

/** Newline-separated global names every script can read without defining them. */
EXPORT(rv_globals) void rv_globals(const char* list, size_t size)
{
    knownGlobals.clear();
    size_t start = 0;
    for (size_t i = 0; i <= size; i++)
    {
        if (i == size || list[i] == '\n')
        {
            if (i > start)
                knownGlobals.emplace(list + start, i - start);
            start = i + 1;
        }
    }
}

// ---------- JSON ----------

struct Json
{
    std::string out;

    void str(std::string_view s)
    {
        out += '"';
        for (unsigned char c : s)
        {
            if (c == '"' || c == '\\')
            {
                out += '\\';
                out += char(c);
            }
            else if (c == '\n')
                out += "\\n";
            else if (c == '\r')
                out += "\\r";
            else if (c == '\t')
                out += "\\t";
            else if (c < 0x20)
            {
                char buf[8];
                snprintf(buf, sizeof(buf), "\\u%04x", c);
                out += buf;
            }
            else
                out += char(c);
        }
        out += '"';
    }
    void num(long long n) { out += std::to_string(n); }
    void loc(const Location& l)
    {
        num(l.begin.line), out += ',', num(l.begin.column), out += ',', num(l.end.line), out += ',', num(l.end.column);
    }
    void optLoc(const Location* l)
    {
        if (!l)
        {
            out += '0';
            return;
        }
        out += '[';
        loc(*l);
        out += ']';
    }
};

// ---------- the walk ----------

enum SymKind
{
    KLocal = 0,
    KLocalFunction = 1,
    KParam = 2,
    KLoopVar = 3,
    KGlobalFunction = 4,
    KGlobal = 5,
};

struct Symbol
{
    std::string name;
    int kind;
    Location decl{};
    Position scopeBegin{0, 0};
    Position scopeEnd{0, 0};
    bool hasA = false, hasB = false;
    Location a, b; // functions: argument list, return annotation; locals: initializer, annotation
    int reads = 0;
    bool import = false;
};

struct Field
{
    int symbol;
    std::string name;
    int kind; // 0 value, 1 function
    Location loc;
    bool hasArgs = false;
    Location args;
};

struct Lint
{
    Location loc;
    const char* code;
    std::string message;
};

static bool isServiceOrRequire(AstExpr* e)
{
    auto* call = e->as<AstExprCall>();
    if (!call)
        return false;
    if (auto* g = call->func->as<AstExprGlobal>())
        return std::strcmp(g->name.value, "require") == 0;
    if (auto* idx = call->func->as<AstExprIndexName>())
        return call->self && (std::strcmp(idx->index.value, "GetService") == 0);
    return false;
}

/** getgenv().X / getrenv().X / getfenv().X / _G.X / shared.X: the name becomes a global for the script. */
static const char* environmentField(AstExpr* target)
{
    auto* idx = target->as<AstExprIndexName>();
    if (!idx)
        return nullptr;
    AstExpr* base = idx->expr;
    if (auto* g = base->as<AstExprGlobal>())
    {
        const char* n = g->name.value;
        if (!std::strcmp(n, "_G") || !std::strcmp(n, "shared"))
            return idx->index.value;
        return nullptr;
    }
    if (auto* call = base->as<AstExprCall>())
    {
        if (auto* g = call->func->as<AstExprGlobal>())
        {
            const char* n = g->name.value;
            if (!std::strcmp(n, "getgenv") || !std::strcmp(n, "getrenv") || !std::strcmp(n, "getfenv"))
                return idx->index.value;
        }
    }
    return nullptr;
}

struct Walker : AstVisitor
{
    std::vector<Symbol> symbols;
    std::vector<Field> fields;
    std::unordered_map<AstLocal*, int> index;
    std::vector<Position> blockEnds;
    std::unordered_set<std::string> defined; // globals the script assigns
    std::unordered_set<std::string> globalSymbols;
    std::vector<AstExprGlobal*> globalReads;

    int declare(AstLocal* local, int kind, Position scopeBegin, Position scopeEnd)
    {
        Symbol s;
        s.name = local->name.value;
        s.kind = kind;
        s.decl = local->location;
        s.scopeBegin = scopeBegin;
        s.scopeEnd = scopeEnd;
        if (local->annotation)
        {
            s.hasB = true;
            s.b = local->annotation->location;
        }
        int id = int(symbols.size());
        symbols.push_back(std::move(s));
        index[local] = id;
        return id;
    }

    void declareFunction(Symbol& s, AstExprFunction* f)
    {
        if (f->argLocation)
        {
            s.hasA = true;
            s.a = *f->argLocation;
        }
        if (f->returnAnnotation)
        {
            s.hasB = true;
            s.b = f->returnAnnotation->location;
        }
    }

    void params(AstExprFunction* f)
    {
        Position begin = f->body->location.begin, end = f->body->location.end;
        if (f->argLocation)
            begin = f->argLocation->begin;
        if (f->self)
            declare(f->self, KParam, begin, end);
        for (AstLocal* arg : f->args)
            declare(arg, KParam, begin, end);
    }

    Position blockEnd() const
    {
        return blockEnds.empty() ? Position{0x7fffffff, 0} : blockEnds.back();
    }

    void block(AstStatBlock* b, Position end)
    {
        blockEnds.push_back(end);
        for (AstStat* stat : b->body)
            stat->visit(this);
        blockEnds.pop_back();
    }

    bool visit(AstStatBlock* node) override
    {
        block(node, node->location.end);
        return false;
    }

    bool visit(AstStatRepeat* node) override
    {
        // The body's locals are visible in the until condition.
        blockEnds.push_back(node->location.end);
        for (AstStat* stat : node->body->body)
            stat->visit(this);
        node->condition->visit(this);
        blockEnds.pop_back();
        return false;
    }

    bool visit(AstExprFunction* node) override
    {
        for (AstLocal* arg : node->args)
            if (arg->annotation)
                arg->annotation->visit(this);
        params(node);
        block(node->body, node->body->location.end);
        return false;
    }

    bool visit(AstStatLocal* node) override
    {
        for (AstLocal* var : node->vars)
            if (var->annotation)
                var->annotation->visit(this);
        for (AstExpr* e : node->values)
            e->visit(this);
        for (size_t i = 0; i < node->vars.size; i++)
        {
            int id = declare(node->vars.data[i], KLocal, node->location.end, blockEnd());
            if (i < node->values.size && (i + 1 < node->vars.size || i + 1 == node->values.size))
            {
                AstExpr* value = node->values.data[i];
                symbols[id].hasA = true;
                symbols[id].a = value->location;
                symbols[id].import = isServiceOrRequire(value);
                if (auto* fn = value->as<AstExprFunction>())
                {
                    symbols[id].hasA = false;
                    declareFunction(symbols[id], fn);
                    symbols[id].kind = KLocalFunction;
                }
                if (auto* table = value->as<AstExprTable>())
                {
                    for (const auto& item : table->items)
                    {
                        if (item.kind != AstExprTable::Item::Kind::Record || !item.key)
                            continue;
                        auto* key = item.key->as<AstExprConstantString>();
                        if (!key)
                            continue;
                        Field f;
                        f.symbol = id;
                        f.name.assign(key->value.data, key->value.size);
                        f.loc = key->location;
                        if (auto* fn = item.value->as<AstExprFunction>())
                        {
                            f.kind = 1;
                            if (fn->argLocation)
                                f.hasArgs = true, f.args = *fn->argLocation;
                        }
                        else
                            f.kind = 0;
                        fields.push_back(std::move(f));
                    }
                }
            }
        }
        return false;
    }

    bool visit(AstStatLocalFunction* node) override
    {
        int id = declare(node->name, KLocalFunction, node->name->location.begin, blockEnd());
        declareFunction(symbols[id], node->func);
        node->func->visit(this);
        return false;
    }

    bool visit(AstStatFor* node) override
    {
        if (node->var->annotation)
            node->var->annotation->visit(this);
        node->from->visit(this);
        node->to->visit(this);
        if (node->step)
            node->step->visit(this);
        declare(node->var, KLoopVar, node->body->location.begin, node->body->location.end);
        block(node->body, node->body->location.end);
        return false;
    }

    bool visit(AstStatForIn* node) override
    {
        for (AstLocal* var : node->vars)
            if (var->annotation)
                var->annotation->visit(this);
        for (AstExpr* e : node->values)
            e->visit(this);
        for (AstLocal* var : node->vars)
            declare(var, KLoopVar, node->body->location.begin, node->body->location.end);
        block(node->body, node->body->location.end);
        return false;
    }

    void field(AstExpr* target, int kind, AstExprFunction* fn)
    {
        auto* idx = target->as<AstExprIndexName>();
        if (!idx)
            return;
        auto* base = idx->expr->as<AstExprLocal>();
        if (!base)
            return;
        auto it = index.find(base->local);
        if (it == index.end())
            return;
        Field f;
        f.symbol = it->second;
        f.name = idx->index.value;
        f.kind = kind;
        f.loc = idx->indexLocation;
        if (fn && fn->argLocation)
            f.hasArgs = true, f.args = *fn->argLocation;
        fields.push_back(std::move(f));
    }

    void globalSymbol(const char* name, int kind, const Location& loc, AstExprFunction* fn)
    {
        if (!globalSymbols.insert(name).second)
            return;
        Symbol s;
        s.name = name;
        s.kind = kind;
        s.decl = loc;
        s.scopeBegin = Position{0, 0};
        s.scopeEnd = Position{0x7fffffff, 0};
        if (fn)
            declareFunction(s, fn);
        s.reads = 1;
        symbols.push_back(std::move(s));
    }

    bool visit(AstStatFunction* node) override
    {
        if (auto* g = node->name->as<AstExprGlobal>())
        {
            defined.insert(g->name.value);
            globalSymbol(g->name.value, KGlobalFunction, g->location, node->func);
        }
        else
        {
            node->name->visit(this);
            field(node->name, 1, node->func);
        }
        node->func->visit(this);
        return false;
    }

    bool visit(AstStatAssign* node) override
    {
        for (AstExpr* var : node->vars)
        {
            if (auto* g = var->as<AstExprGlobal>())
            {
                defined.insert(g->name.value);
                globalSymbol(g->name.value, KGlobal, g->location, nullptr);
                continue;
            }
            if (var->is<AstExprLocal>())
                continue; // a write, not a read
            if (const char* name = environmentField(var))
                defined.insert(name);
            var->visit(this);
        }
        for (size_t i = 0; i < node->vars.size; i++)
        {
            AstExpr* value = i < node->values.size ? node->values.data[i] : nullptr;
            auto* fn = value ? value->as<AstExprFunction>() : nullptr;
            field(node->vars.data[i], fn ? 1 : 0, fn);
        }
        for (AstExpr* e : node->values)
            e->visit(this);
        return false;
    }

    bool visit(AstExprLocal* node) override
    {
        auto it = index.find(node->local);
        if (it != index.end())
            symbols[it->second].reads++;
        return false;
    }

    bool visit(AstExprGlobal* node) override
    {
        globalReads.push_back(node);
        return false;
    }
};

static void lints(Walker& w, bool hasErrors, std::vector<Lint>& out)
{
    for (AstExprGlobal* g : w.globalReads)
    {
        const char* name = g->name.value;
        if (!std::strcmp(name, "wait") || !std::strcmp(name, "spawn") || !std::strcmp(name, "delay"))
        {
            out.push_back({g->location, "DeprecatedGlobal", std::string("Global '") + name + "' is deprecated, use 'task." + name + "' instead"});
            continue;
        }
        if (knownGlobals.count(name) || w.defined.count(name))
            continue;
        out.push_back({g->location, "UnknownGlobal", std::string("Unknown global '") + name + "'"});
    }
    // Half-typed code leaves locals unread for a moment; only report unused
    // locals once the script parses.
    if (hasErrors)
        return;
    for (const Symbol& s : w.symbols)
    {
        if (s.reads || s.name.empty() || s.name[0] == '_')
            continue;
        if (s.kind == KLocal)
            out.push_back({s.decl, s.import ? "ImportUnused" : "LocalUnused",
                std::string(s.import ? "Import '" : "Variable '") + s.name + "' is never used; prefix with '_' to silence"});
        else if (s.kind == KLocalFunction)
            out.push_back({s.decl, "FunctionUnused", std::string("Function '") + s.name + "' is never used; prefix with '_' to silence"});
    }
}

static std::string result;

EXPORT(rv_check) const char* rv_check(const char* source, size_t size)
{
    Allocator allocator;
    AstNameTable names(allocator);
    ParseOptions options;
    options.noErrorLimit = true;
    ParseResult parsed = Parser::parse(source, size, names, allocator, options);

    Json j;
    j.out.reserve(4096);
    j.out += "{\"e\":[";
    for (size_t i = 0; i < parsed.errors.size(); i++)
    {
        if (i)
            j.out += ',';
        j.out += '[';
        j.loc(parsed.errors[i].getLocation());
        j.out += ',';
        j.str(parsed.errors[i].getMessage());
        j.out += ']';
    }
    j.out += "],\"w\":[";

    Walker w;
    if (parsed.root)
        parsed.root->visit(&w);
    std::vector<Lint> found;
    lints(w, !parsed.errors.empty(), found);
    for (size_t i = 0; i < found.size(); i++)
    {
        if (i)
            j.out += ',';
        j.out += '[';
        j.loc(found[i].loc);
        j.out += ',';
        j.str(found[i].code);
        j.out += ',';
        j.str(found[i].message);
        j.out += ']';
    }
    j.out += "],\"s\":[";
    for (size_t i = 0; i < w.symbols.size(); i++)
    {
        const Symbol& s = w.symbols[i];
        if (i)
            j.out += ',';
        j.out += '[';
        j.str(s.name);
        j.out += ',';
        j.num(s.kind);
        j.out += ',';
        j.loc(s.decl);
        j.out += ',';
        j.loc(Location{s.scopeBegin, s.scopeEnd});
        j.out += ',';
        j.optLoc(s.hasA ? &s.a : nullptr);
        j.out += ',';
        j.optLoc(s.hasB ? &s.b : nullptr);
        j.out += ']';
    }
    j.out += "],\"f\":[";
    for (size_t i = 0; i < w.fields.size(); i++)
    {
        const Field& f = w.fields[i];
        if (i)
            j.out += ',';
        j.out += '[';
        j.num(f.symbol);
        j.out += ',';
        j.str(f.name);
        j.out += ',';
        j.num(f.kind);
        j.out += ',';
        j.loc(f.loc);
        j.out += ',';
        j.optLoc(f.hasArgs ? &f.args : nullptr);
        j.out += ']';
    }
    j.out += "]}";
    result = std::move(j.out);
    return result.c_str();
}

EXPORT(rv_result_size) size_t rv_result_size()
{
    return result.size();
}
