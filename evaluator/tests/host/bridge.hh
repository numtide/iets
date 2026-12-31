// The side of Nix 2.36.0 behind eval_core.h, for tests of the evaluator. The product has its own one in the tree of Nix.
#pragma once
#include "nix/expr/eval-inline.hh"
#include "nix/expr/eval-settings.hh"
#include "nix/expr/primops.hh"
#include "nix/store/derivation/aterm.hh"
#include "nix/store/derivation/masked.hh"
#include "nix/store/derivations.hh"
#include "nix/store/globals.hh"
#include "nix/store/local-fs-store.hh"
#include "nix/store/store-api.hh"
#include "nix/util/environment-variables.hh"
#include "nix/util/file-system.hh"
#include "nix/util/logging.hh"
#include "nix/util/memory-source-accessor.hh"
#include "nix/util/mounted-source-accessor.hh"
#include "nix/util/signals.hh"
#include "eval_core.h"

#include <boost/unordered/concurrent_flat_map.hpp>
#include <fcntl.h>
#include <fstream>
#include <map>
#include <mutex>
#include <set>
#ifdef __APPLE__
#include <libproc.h>
#endif

namespace nix {

inline ec_text text(std::string_view s) { return {s.data(), s.size()}; }
inline std::string_view view(ec_text t) { return {t.data, t.size}; }

/// `EvalState::callDepth` is private. The language allows its name in an explicit instantiation.
template<size_t EvalState::*depth>
struct Depth
{
    friend size_t & depthOf(EvalState & state) { return state.*depth; }
};
template struct Depth<&EvalState::callDepth>;
size_t & depthOf(EvalState & state);

/// A computer with so much memory. Other processes have some of it. 0: nobody knows it.
struct Memory
{
    uint64_t all = 0;
    std::atomic<uint64_t> others = 0, least = ~0ull, questions = 0;
    bool canEnd = false;
};

struct Bridge;

/// A value of the core that Nix has not asked for. The environment has its number.
struct ExprForceCore : Expr
{
    Bridge & bridge;
    ExprForceCore(Bridge & bridge) : bridge(bridge) {}
    void eval(EvalState & state, Env & env, Value & v) override;
    void show(const SymbolTable &, std::ostream & str) const override { str << "<value of the core>"; }
    void bindVars(EvalState &, const std::shared_ptr<const StaticEnv> &) override {}
};

struct ExprCoreDefault : Expr
{
    Value * maybeThunk(EvalState &, Env &) override { return nullptr; }
    void show(const SymbolTable &, std::ostream & str) const override { str << "..."; }
};

/// The body of a function of the core.
struct ExprCallCore : Expr
{
    Bridge & bridge;
    ExprLambda * lambda = nullptr;
    ExprCallCore(Bridge & bridge) : bridge(bridge) {}
    void eval(EvalState & state, Env & env, Value & v) override;
    void show(const SymbolTable &, std::ostream & str) const override { str << "<body in the core>"; }
};

/// The errors of the core that no exception has any more. Exceptions can end after the bridge.
struct DeadErrors
{
    std::mutex lock;
    std::vector<ec_failure> numbers;
};

struct CoreNumber
{
    std::shared_ptr<const ec_failure> number;
    CoreNumber(ec_failure number, std::shared_ptr<DeadErrors> dead) : number(new ec_failure(number), [dead](const ec_failure * n) {
        std::lock_guard l(dead->lock);
        dead->numbers.push_back(*n);
        delete n;
    }) {}
    virtual ~CoreNumber() = default;
};

/// An error of the core as an exception of the same class. It keeps its number for the way back.
template<class T>
struct CoreError final : T, CoreNumber
{
    CoreError(const T & e, CoreNumber number) : T(e), CoreNumber(std::move(number)) {}
    void throwClone() const override { throw CoreError(*this); }
};

/// The core cannot go on.
struct CoreStopped : std::runtime_error
{
    uint32_t why;
    CoreStopped(uint32_t why, std::string_view text) : runtime_error(std::string(text)), why(why) {}
};

/// The program that has the bridge decides what happens then.
[[noreturn]] void coreStopped(EvalState & state, const CoreStopped & e);

struct Bridge
{
    EvalState & state;
    const ec_core * core = nullptr;
    ec_host host;
    std::unique_ptr<InterruptCallback> onInterrupt;

    ExprForceCore * exprForce = new ExprForceCore(*this);
    ExprCoreDefault exprDefault;
    std::optional<SourcePath> named;

    template<typename K, typename V>
    using GcMap = boost::unordered_flat_map<K, V, std::hash<K>, std::equal_to<K>, traceable_allocator<std::pair<const K, V>>>;
    /// What Nix has for a number of the core. Only `env` has the number.
    struct Known
    {
        Value * value = nullptr;
        Env * env = nullptr;
    };
    GcMap<uint64_t, Known> known;
    GcMap<const Bindings *, uint64_t> homes;
    GcMap<uint64_t, const Bindings *> sets;
    boost::unordered_flat_map<uint64_t, ExprLambda *> codes;
    boost::unordered_flat_map<uint32_t, Symbol> names;
    boost::unordered_flat_map<uint32_t, PosTable::Origin> origins;
    boost::unordered_flat_set<Value *, std::hash<Value *>, std::equal_to<Value *>, traceable_allocator<Value *>> shown;
    /// With `_NIX_EVAL_CORE_STRESS`, each question looks for numbers that nobody has.
    bool isStressed = getEnv("_NIX_EVAL_CORE_STRESS").value_or("0") != "0";
    size_t questions = 0;

    /// If it is set, this host cannot begin again, and this file changes each time after the evaluator has read it.
    std::string grows;

    /// If it is set, the first read of this file ends when another thread reads it, too, or after a minute.
    std::string waits;
    std::atomic<int> waiting = 0;

    void wait()
    {
        if (waiting++ != 0) return;
        for (int i = 0; i < 6000 && waiting < 2; i++) usleep(10000);
    }

    std::mutex failuresLock;
    std::map<ec_failure, std::exception_ptr> failures;
    ec_failure lastFailure = 0;
    std::shared_ptr<DeadErrors> deadErrors = std::make_shared<DeadErrors>();

    /// What the last answer points to.
    std::vector<ec_attr> attrs;
    std::vector<ec_ref> items;
    std::vector<ec_formal> formals;
    std::vector<ec_text> contexts;
    std::list<std::string> texts;
    ec_function function;

    std::mutex addLock;
    std::set<std::string> added;
    struct Early
    {
        uint32_t kind, isFiltered;
        std::string text, source;
        std::vector<std::string> references, kept;
    };
    /// What the core gave ahead and did not need yet. As in Nix, it is not in the store.
    std::map<std::string, Early> early;
    size_t knownSymbols = 0;
    /// Read-only: no store has these.
    std::map<StorePath, std::string> unwritten;
    bool parses = state.store->config.getHumanReadableURI().starts_with("dummy");

    std::map<std::string, std::atomic<size_t>> counts;

    static inline Memory memory;

    static Bridge & of(void * self) { return *(Bridge *) self; }

    explicit Bridge(EvalState & state) : state(state)
    {
        for (auto name : {"type", "read", "list", "locate", "references", "add", "message", "builtin", "realise", "place", "force", "call", "scan", "given-back", "taken-back"}) counts[name] = 0;
        host = {
            .version = EC_VERSION,
            .size = sizeof(ec_host),
            .self = this,
            .values = {
                .force = [](void * self, uint64_t value, ec_pos pos, uint32_t depth, ec_value * out) {
                    auto & c = of(self);
                    c.counts["force"]++;
                    return c.nested(depth, [&] {
                        auto & v = c.valueOf(value);
                        c.beginQuestion();
                        c.state.forceValue(v, c.fromPos(pos));
                        c.toCore(v, *out);
                    });
                },
                .call = [](void * self, uint64_t function, const ec_ref * arg, ec_pos pos, uint32_t depth, ec_value * out) {
                    auto & c = of(self);
                    c.counts["call"]++;
                    return c.nested(depth, [&] {
                        auto & f = c.valueOf(function);
                        auto & argument = *c.fromRef(*arg);
                        c.beginQuestion();
                        auto v = c.state.allocValue();
                        c.state.callFunction(f, argument, *v, c.fromPos(pos));
                        c.state.forceValue(*v, c.fromPos(pos));
                        c.toCore(*v, *out);
                    });
                },
                .look = [](void * self, uint64_t value) {
                    auto & v = of(self).valueOf(value);
                    return int(v.isBlackhole() ? EC_RUNNING : v.isThunk() || v.isApp() ? EC_WAITING : EC_DONE);
                },
                .name = [](void * self, uint32_t name) { return text(of(self).state.symbols[std::bit_cast<Symbol>(name)]); },
                .error = [](void * self, ec_failure number, ec_error * out) { of(self).describe(number, *out); },
                .release = [](void * self, const uint64_t * values, size_t count, const ec_failure * errors, size_t errorCount) {
                    of(self).takeBack({values, count}, {errors, errorCount});
                },
            },
            .type = [](void * self, ec_text path, uint32_t * out) {
                auto & c = of(self);
                c.counts["type"]++;
                return c.guarded([&] {
                    auto s = c.state.rootFS->maybeLstat(CanonPath(view(path)));
                    *out = s ? typeOf(*s) : EC_MISSING;
                });
            },
            .read = [](void * self, ec_text path, uint64_t most, uint64_t * size, void * to, ec_put put) {
                auto & c = of(self);
                c.counts["read"]++;
                if (view(path).ends_with(getEnv("BRIDGE_ABORTS").value_or("//"))) {
                    // The asking thread comes to the same value in this time, and waits for this thread.
                    sleep(1);
                    abort();
                }
                // No thread of the evaluator may get this answer here, so it ends in its own code.
                if (view(path).ends_with(getEnv("BRIDGE_IS_LATE").value_or("//"))) return EC_LATER;
                if (!c.waits.empty() && view(path).ends_with(c.waits)) c.wait();
                return c.guarded([&] {
                    CanonPath p(view(path));
                    auto s = c.state.rootFS->maybeLstat(p);
                    auto t = s && s->type == SourceAccessor::tSymlink ? c.state.rootFS->readLink(p) : c.state.rootFS->readFile(p);
                    *size = t.size();
                    if (t.size() > most) return;
                    for (size_t i = 0; i < t.size(); i += 1000) put(to, text(std::string_view(t).substr(i, 1000)));
                });
            },
            .list = [](void * self, ec_text path, void * to, ec_put_entry put) {
                auto & c = of(self);
                c.counts["list"]++;
                return c.guarded([&] {
                    for (auto & [name, type] : c.state.rootFS->readDirectory(CanonPath(view(path))))
                        put(to, text(name), type ? typeOf({.type = *type}) : EC_UNKNOWN);
                });
            },
            .locate = [](void * self, ec_text folder, void * to, ec_put put) {
                auto & c = of(self);
                c.counts["locate"]++;
                return c.guarded([&] {
                    if (c.state.settings.restrictEval || c.state.settings.pureEval) return;
                    CanonPath p(view(folder));
                    auto local = dynamic_cast<LocalFSStore *>(&*c.state.store);
                    if (!local || c.state.storeFS->getMount(p)) return;
                    auto real = local->toRealPath(c.state.store->parseStorePath(p.abs())).string();
                    if (pathExists(real)) put(to, text(real));
                });
            },
            .references = [](void * self, ec_text path, uint32_t * valid, void * to, ec_put put) {
                auto & c = of(self);
                c.counts["references"]++;
                return c.guarded([&] {
                    auto p = c.state.store->parseStorePath(view(path));
                    if (c.state.storeFS->getMount(CanonPath(view(path)))) {
                        *valid = c.state.settings.isReadOnly() || c.state.store->isValidPath(p) ? 1 : 2;
                        return;
                    }
                    *valid = c.state.store->isValidPath(p);
                    if (*valid)
                        for (auto & r : c.state.store->queryPathInfo(p)->references) put(to, text(c.state.store->printStorePath(r)));
                });
            },
            .add = [](void * self, const ec_object * o, void * to, ec_put put) {
                auto & c = of(self);
                auto changes = !c.grows.empty() && o->kind != EC_DERIVATION && o->kind != EC_TEXT;
                if (changes && o->is_early) {
                    put(to, text(""));
                    return EC_OK;
                }
                if (changes) c.append(c.grows, "a");
                auto now = c.add(*o);
                if (changes && now) put(to, text(c.state.store->printStorePath(*now)));
                return EC_OK;
            },
            .need = [](void * self, ec_text path) {
                auto & c = of(self);
                std::lock_guard l(c.addLock);
                c.need(std::string(view(path)));
            },
            .message = [](void * self, const ec_message * m) { of(self).say(*m); },
            .builtin = [](void * self, ec_text name, ec_pos pos, const ec_ref * args, size_t n, uint32_t depth, ec_value * out) {
                auto & c = of(self);
                c.counts["builtin"]++;
                if (auto log = getEnv("BRIDGE_CALLS")) c.append(*log, fmt("%s\n", view(name)));
                return c.nested(depth, [&] {
                    if (view(name) == "derivationStrict") c.hashUnwritten();
                    auto f = c.primOp(view(name));
                    ValueVector vArgs;
                    for (size_t i = 0; i < n; i++) vArgs.push_back(c.fromRef(args[i]));
                    c.beginQuestion();
                    auto v = c.state.allocValue();
                    f->primOp()->impl(c.state, CallSite{c.fromPos(pos)}, vArgs.data(), *v);
                    c.state.forceValue(*v, noPos);
                    c.toCore(*v, *out);
                });
            },
            .realise = [](void * self, ec_text s, const ec_text * contexts, size_t n, void * to, ec_put put) {
                auto & c = of(self);
                c.counts["realise"]++;
                return c.guarded([&] {
                    NixStringContext context;
                    for (size_t i = 0; i < n; i++) context.insert(NixStringContextElem::parse(view(contexts[i])));
                    auto rewrites = c.state.realiseContext(context);
                    auto t = rewriteStrings(std::string(view(s)), rewrites);
                    put(to, text(t));
                });
            },
            .place = [](void * self, ec_pos pos, void * to, ec_put put, uint32_t * line, uint32_t * column) {
                auto & c = of(self);
                c.counts["place"]++;
                auto p = c.state.positions[c.fromPos(pos)];
                *line = p.line;
                *column = p.column;
                if (auto path = std::get_if<SourcePath>(&p.origin)) put(to, text(path->path.abs()));
            },
            .file = [](void * self, ec_text path, uint32_t depth, ec_value * out) {
                auto & c = of(self);
                return c.nested(depth, [&] {
                    auto v = c.state.allocValue();
                    c.state.eval(c.state.parseExprFromFile({c.state.rootFS, CanonPath(view(path))}), *v);
                    c.toCore(*v, *out);
                });
            },
            .memory = [](void * self, ec_memory * out) {
                auto & c = of(self);
                *out = {.free = ~0ull, .most = c.memory.all, .can_end = c.memory.canEnd};
                if (!c.memory.all) return;
                auto taken = c.memory.others + ownMemory();
                out->free = c.memory.all - std::min(c.memory.all, taken);
                c.memory.least = std::min<uint64_t>(c.memory.least, out->free);
                c.memory.questions++;
            },
        };
    }

    /// The bytes of this process without the pages of files.
    static uint64_t ownMemory()
    {
#ifdef __APPLE__
        rusage_info_v4 usage;
        if (proc_pid_rusage(getpid(), RUSAGE_INFO_V4, reinterpret_cast<rusage_info_t *>(&usage)) != 0) throw Error("no size of the memory");
        return usage.ri_phys_footprint;
#else
        uint64_t size = 0, all = 0, ofFiles = 0;
        std::ifstream("/proc/self/statm") >> size >> all >> ofFiles;
        return (all - ofFiles) * getpagesize();
#endif
    }

    static uint32_t typeOf(const SourceAccessor::Stat & s)
    {
        switch (s.type) {
        case SourceAccessor::tRegular: return s.isExecutable ? EC_EXECUTABLE : EC_REGULAR;
        case SourceAccessor::tDirectory: return EC_FOLDER;
        case SourceAccessor::tSymlink: return EC_LINK;
        case SourceAccessor::tChar:
        case SourceAccessor::tBlock:
        case SourceAccessor::tSocket:
        case SourceAccessor::tFifo:
        case SourceAccessor::tUnknown: return EC_SPECIAL;
        }
        unreachable();
    }

    /// False: there is no core, and `why` has the reason.
    bool open(std::string & why, uint32_t flags = 0)
    {
        std::vector<ec_builtin> builtins;
        std::list<std::string> kept;
        std::set<std::string_view> globals;
        for (auto & [name, _] : state.staticBaseEnv->vars) globals.insert(state.symbols[name]);
        auto outside = getEnv("BRIDGE_EXTERNAL").value_or("");
        auto add = [&](std::string_view name, Value * v, bool isInternal) {
            auto isFunction = v->isPrimOp();
            builtins.push_back({
                .name = text(name),
                .arity = isFunction ? uint32_t(v->primOp()->arity) : 0,
                .is_internal = isInternal,
                .is_global = globals.contains(name),
                .is_external = outside == name,
                .value = isFunction ? ec_ref{} : toRef(v),
            });
        };
        for (auto & a : *state.getBuiltins().attrs()) add(state.symbols[a.name], a.value, false);
        for (auto & [name, v] : state.internalPrimOps) add(name, v, true);
        auto storeDir = state.store->storeDir;
        std::string home = state.settings.pureEval ? "" : getHome().string();
        std::vector<ec_text> features;
        for (auto & f : experimentalFeatureSettings.experimentalFeatures.get())
            features.push_back(text(kept.emplace_back(showExperimentalFeature(f))));
        flags |= (loggerSettings.showTrace ? EC_SHOW_TRACE : 0) | EC_WARNINGS_ARE_SHOWN;
        if (state.settings.pureEval) flags |= EC_PURE;
        if (state.settings.isReadOnly()) flags |= EC_READ_ONLY;
        if (state.settings.traceVerbose) flags |= EC_TRACE_VERBOSE;
        if (state.settings.builtinsAbortOnWarn) flags |= EC_ABORT_ON_WARN;
        auto lint = [](Diagnose d) -> uint32_t { return d == Diagnose::Ignore ? EC_LINT_IGNORE : d == Diagnose::Warn ? EC_LINT_WARN : EC_LINT_FATAL; };
        ec_options options{
            .version = EC_VERSION,
            .size = sizeof(ec_options),
            .flags = flags,
            .threads = uint32_t(std::stoi(getEnv("BRIDGE_THREADS").value_or("0"))),
            .max_call_depth = uint32_t(state.settings.maxCallDepth),
            .lint_url_literals = lint(state.settings.lintUrlLiterals.get()),
            .lint_short_paths = lint(state.settings.lintShortPathLiterals.get()),
            .lint_absolute_paths = lint(state.settings.lintAbsolutePathLiterals.get()),
            .now = time(nullptr),
            .max_bytes = std::stoull(getEnv("BRIDGE_BYTES").value_or("0")),
            .store_folder = text(storeDir),
            .home = text(home),
            .feature_count = features.size(),
            .features = features.data(),
            .builtin_count = builtins.size(),
            .builtins = builtins.data(),
        };
        char reason[256];
        core = eval_core_open(&host, &options, reason, sizeof reason);
        if (!core) {
            why = reason;
            return false;
        }
        onInterrupt = createInterruptCallback([c = core] { c->stop(c->self); });
        return true;
    }

    static void append(const std::string & file, const std::string & line)
    {
        AutoCloseFD fd = ::open(file.c_str(), O_WRONLY | O_CREAT | O_APPEND | O_CLOEXEC, 0644);
        if (fd) writeFull(fd.get(), line);
    }

    ~Bridge()
    {
        if (!core) return;
        onInterrupt.reset();
        if (auto log = getEnv("_NIX_EVAL_CORE_LOG")) {
            std::string line = fmt("adds %d", added.size());
            for (auto & [name, n] : counts) line += fmt(" %s %d", name, n.load());
            core->statistics(core->self, &line, [](void * to, ec_text name, uint64_t n) { *(std::string *) to += fmt(" core-%s %d", view(name), n); });
            append(*log, line + "\n");
        }
        core->end(core->self);
    }

    /* ---- Errors ---- */

    template<typename F>
    ec_failure guarded(F && f) noexcept
    {
        try {
            f();
            return EC_OK;
        } catch (...) {
            std::lock_guard l(failuresLock);
            failures.emplace(++lastFailure, std::current_exception());
            return lastFailure;
        }
    }

    template<typename F>
    ec_failure nested(uint32_t depth, F && f) noexcept
    {
        auto before = std::exchange(depthOf(state), depth);
        auto failure = guarded(f);
        depthOf(state) = before;
        return failure;
    }

    static uint32_t classOf(const BaseError & e)
    {
#define IS(type, number) if (dynamic_cast<const type *>(&e)) return number;
        IS(ThrownError, EC_THROWN)
        IS(AssertionError, EC_ASSERTION)
        IS(Abort, EC_ABORT)
        IS(TypeError, EC_TYPE)
        IS(UndefinedVarError, EC_UNDEFINED_VARIABLE)
        IS(MissingArgumentError, EC_MISSING_ARGUMENT)
        IS(InfiniteRecursionError, EC_INFINITE_RECURSION)
        IS(InvalidPathError, EC_INVALID_PATH)
        IS(EvalError, EC_EVAL)
        IS(StackOverflowError, EC_STACK_OVERFLOW)
        IS(IFDError, EC_IFD)
        IS(RecoverableEvalError, EC_RECOVERABLE)
        IS(EvalBaseError, EC_EVAL_BASE)
        IS(ParseError, EC_PARSE)
        IS(RestrictedPathError, EC_RESTRICTED_PATH)
        IS(FileNotFound, EC_FILE_NOT_FOUND)
        IS(Interrupted, EC_INTERRUPTED)
        IS(UsageError, EC_USAGE)
#undef IS
        return EC_ERROR;
    }

    void describe(ec_failure number, ec_error & out)
    {
        texts.clear();
        std::exception_ptr e;
        { std::lock_guard l(failuresLock); e = failures.at(number); }
        out = {.status = 1};
        try {
            std::rethrow_exception(e);
        } catch (BaseError & e) {
            if (auto own = dynamic_cast<const CoreNumber *>(&e)) out.origin = *own->number;
            out.error_class = classOf(e);
            out.status = e.info().status;
            out.text = text(texts.emplace_back(e.info().msg.str()));
        } catch (std::exception & e) {
            out.text = text(texts.emplace_back(e.what()));
        }
    }

    std::shared_ptr<const Pos> posOf(ec_pos pos)
    {
        auto p = fromPos(pos);
        return p ? std::make_shared<const Pos>(state.positions[p]) : nullptr;
    }

    std::list<Trace> tracesOf(const ec_trace * traces, size_t count)
    {
        std::list<Trace> lines;
        for (size_t n = 0; n < count; n++)
            // Nix has this line only with a place.
            if (traces[n].pos != EC_ASKER || view(traces[n].text) != "from call site") lines.push_back({posOf(traces[n].pos), HintFmt(std::string(view(traces[n].text))), traces[n].always ? TracePrint::Always : TracePrint::Default});
        return lines;
    }

    [[noreturn]] void fail(ec_failure number)
    {
        CoreNumber owner(number, deadErrors);
        ec_error in;
        core->values.error(core->self, number, &in);
        if (in.error_class >= EC_CAREFUL) coreStopped(state, CoreStopped(in.error_class, view(in.text)));
        auto lines = tracesOf(in.traces, in.trace_count);
        if (in.origin) {
            std::exception_ptr own;
            { std::lock_guard l(failuresLock); own = failures.at(in.origin); }
            try {
                rethrowExceptionCopy(own);
            } catch (BaseError & e) {
                auto & t = e.unsafeInfo().traces;
                t.splice(t.begin(), lines);
                e.recalcWhat();
                throw;
            }
        }
        ErrorInfo info{
            .level = lvlError,
            .msg = HintFmt(std::string(view(in.text))),
            .pos = posOf(in.pos),
            .traces = std::move(lines),
            .isFromExpr = bool(in.is_from_expression),
            .status = in.status,
        };
        for (size_t n = 0; n < in.suggestion_count; n++)
            info.suggestions.suggestions.insert({in.distances[n], std::string(view(in.suggestions[n]))});
        auto raise = [&]<typename T> [[noreturn]] (T e) {
            e.unsafeInfo() = info;
            throw CoreError<T>(e, owner);
        };
        switch (in.error_class) {
        case EC_EVAL_BASE: raise(EvalBaseError(state, ""));
        case EC_EVAL: raise(EvalError(state, ""));
        case EC_ASSERTION: raise(AssertionError(state, ""));
        case EC_THROWN: raise(ThrownError(state, ""));
        case EC_ABORT: raise(Abort(state, ""));
        case EC_TYPE: raise(TypeError(state, ""));
        case EC_UNDEFINED_VARIABLE: raise(UndefinedVarError(state, ""));
        case EC_MISSING_ARGUMENT: raise(MissingArgumentError(state, ""));
        case EC_INFINITE_RECURSION: raise(InfiniteRecursionError(state, nullptr, ""));
        case EC_STACK_OVERFLOW: raise(StackOverflowError(state));
        case EC_IFD: raise(IFDError(state, ""));
        case EC_RECOVERABLE: raise(RecoverableEvalError(state, ""));
        case EC_INVALID_PATH: raise(InvalidPathError(state, StorePath::dummy));
        case EC_PARSE: {
            ParseError e("");
            e.unsafeInfo() = info;
            throw std::move(e);
        }
        case EC_RESTRICTED_PATH: raise(RestrictedPathError(""));
        case EC_FILE_NOT_FOUND: raise(FileNotFound(""));
        case EC_USAGE: raise(UsageError(""));
        case EC_INTERRUPTED: raise(Interrupted("interrupted by the user"));
        default: raise(Error(""));
        }
        unreachable();
    }

    void ask(ec_failure number)
    {
        if (number) fail(number);
    }

    void say(const ec_message & m)
    {
        counts["message"]++;
        auto t = std::string(view(m.text));
        if (m.kind == EC_TRACE) {
            printError("trace: %s", t);
            return;
        }
        if (m.kind == EC_WARNING && !m.pos && !m.trace_count) {
            warn("%s", t);
            return;
        }
        logWarning({
            .level = lvlWarn,
            .msg = HintFmt(t),
            .pos = posOf(m.pos),
            .traces = tracesOf(m.traces, m.trace_count),
            .isFromExpr = m.kind == EC_EVALUATION_WARNING,
            .noIndent = m.kind == EC_EVALUATION_WARNING && t.starts_with("\n"),
        });
    }

    /* ---- Objects ---- */

    /// The path of a source that has changed.
    std::optional<StorePath> add(const ec_object & o)
    {
        std::lock_guard l(addLock);
        std::string name(view(o.path));
        if (!added.insert(name).second) writeFull(2, fmt("BRIDGE: '%s' came two times\n", name));
        checkSum(o);
        if (o.is_early) {
            Early object{o.kind, o.is_filtered, std::string(view(o.text)), std::string(view(o.source)), {}, {}};
            for (size_t i = 0; i < o.reference_count; i++) object.references.emplace_back(view(o.references[i]));
            for (size_t i = 0; i < o.kept_count; i++) object.kept.emplace_back(view(o.kept[i]));
            early.emplace(name, std::move(object));
            return std::nullopt;
        }
        return write(o);
    }

    /// `builtins.path` with a hash gives an object that nobody has read.
    void checkSum(const ec_object & o)
    {
        if (o.source_hash.size == 0) return;
        SourcePath source{state.rootFS, CanonPath(view(o.source))};
        HashSink sink(HashAlgorithm::SHA256);
        if (o.kind == EC_TREE && !o.is_filtered) source.dumpPath(sink);
        if (o.kind == EC_FLAT) source.accessor->readFile(source.path, sink);
        auto [hash, size] = sink.finish();
        if (!o.is_filtered && (size != o.source_size || std::string_view((const char *) hash.hash, 32) != view(o.source_hash)))
            writeFull(2, fmt("BRIDGE: another sum for '%s'\n", view(o.path)));
    }

    void checkMasked(const ec_object & o)
    {
        if (!o.masked_kind) return;
        auto path = state.store->parseStorePath(view(o.path));
        auto drv = derivation::parse(*state.store, std::string(view(o.text)), Derivation::nameFromPath(path));
        auto hash = Hash::dummy;
        std::ranges::copy(view(o.masked), hash.hash);
        derivation::masked::MaskedHash own = o.masked_kind == EC_MASKED_OUTPUT
            ? derivation::masked::MaskedHash{std::map<std::string, Hash>{{"out", hash}}} : derivation::masked::MaskedHash{hash};
        if (own != derivation::masked::hashInput(*state.store, drv)) writeFull(2, fmt("BRIDGE: another masked hash for '%s'\n", view(o.path)));
    }

    std::optional<StorePath> write(const ec_object & o)
    {
        std::string name(view(o.path));
        auto & store = *state.store;
        auto path = store.parseStorePath(name);
        StorePathSet references;
        for (size_t i = 0; i < o.reference_count; i++) {
            std::string reference(view(o.references[i]));
            references.insert(store.parseStorePath(reference));
            if (o.kind == EC_DERIVATION && !added.contains(reference) && !state.settings.isReadOnly() && !store.isValidPath(store.parseStorePath(reference)))
                writeFull(2, fmt("BRIDGE: '%s' came before its reference '%s'\n", name, reference));
        }
        if (state.settings.isReadOnly()) {
            if (o.kind == EC_DERIVATION) unwritten.emplace(path, std::string(view(o.text)));
            return std::nullopt;
        }
        if (o.kind == EC_DERIVATION) checkMasked(o);
        std::optional<StorePath> got;
        if (o.kind == EC_DERIVATION && parses) {
            got = store.writeDerivation(derivation::parse(store, std::string(view(o.text)), Derivation::nameFromPath(path)));
        } else if (o.kind == EC_DERIVATION || o.kind == EC_TEXT) {
            store.addTempRoot(path);
            if (store.isValidPath(path)) return std::nullopt;
            StringSource s{view(o.text)};
            got = store.addToStoreFromDump(s, path.name(), FileSerialisationMethod::Flat, ContentAddressMethod::Raw::Text, HashAlgorithm::SHA256, references);
        } else {
            StringSet kept;
            for (size_t i = 0; i < o.kept_count; i++) kept.emplace(view(o.kept[i]));
            std::string source(view(o.source));
            PathFilter filter = [&](const std::string & p) { return !o.is_filtered || p.size() <= source.size() || kept.contains(p.substr(source.size())); };
            auto method = o.kind == EC_TREE ? ContentAddressMethod::Raw::NixArchive : ContentAddressMethod::Raw::Flat;
            got = store.addToStore(path.name(), {state.rootFS, CanonPath(source)}, method, HashAlgorithm::SHA256, references, filter);
        }
        if (got == path) return std::nullopt;
        if (grows.empty()) writeFull(2, fmt("BRIDGE: '%s' is '%s' in the store\n", name, store.printStorePath(*got)));
        return got;
    }

    void need(const std::string & path)
    {
        if (!added.contains(path)) writeFull(2, fmt("BRIDGE: nobody made '%s'\n", path));
        if (auto node = early.extract(path)) {
            auto & object = node.mapped();
            std::vector<ec_text> references, kept;
            for (auto & reference : object.references) {
                if (early.contains(reference)) need(reference);
                references.push_back(text(reference));
            }
            for (auto & name : object.kept) kept.push_back(text(name));
            write({
                .kind = object.kind,
                .is_filtered = object.isFiltered,
                .path = text(path),
                .text = text(object.text),
                .source = text(object.source),
                .reference_count = references.size(),
                .references = references.data(),
                .kept_count = kept.size(),
                .kept = kept.data(),
            });
        }
    }

    void checkNeeded(std::string_view context)
    {
        std::lock_guard l(addLock);
        if (early.contains(state.store->storeDir + "/" + std::string(context.substr(context.find_last_of("=!") + 1))))
            writeFull(2, fmt("BRIDGE: '%s' came before \"need\"\n", context));
    }

    /// For a derivation that Nix makes in read-only mode.
    void hashUnwritten()
    {
        std::lock_guard l(addLock);
        for (auto & [path, _] : unwritten) hashUnwritten(path);
    }

    void hashUnwritten(const StorePath & path)
    {
        auto & hashes = derivation::masked::hashes;
        auto i = unwritten.find(path);
        if (i == unwritten.end() || hashes.contains(path)) return;
        auto drv = derivation::parse(*state.store, std::string(i->second), Derivation::nameFromPath(path));
        for (auto & input : drv.inputs) hashUnwritten(input.getBaseStorePath());
        hashes.insert_or_assign(path, derivation::masked::hashInput(*state.store, drv));
    }

    /* ---- From the core ---- */

    PosIdx fromPos(ec_pos pos)
    {
        if (pos == 0 || pos == EC_ASKER) return noPos;
        if (pos & EC_HOST_POS) return std::bit_cast<PosIdx>(uint32_t(pos));
        uint32_t file = pos >> 32;
        auto i = origins.find(file);
        if (i == origins.end()) {
            ec_text path;
            size_t size;
            core->source(core->self, file, &path, &size);
            auto p = view(path);
            auto from = p.starts_with("/") ? SourcePath{state.rootFS, CanonPath(p)} : named && named->to_string() == p ? *named : state.derivationInternal;
            i = origins.emplace(file, state.positions.addOrigin(from, size)).first;
        }
        return state.positions.add(i->second, uint32_t(pos));
    }

    Env * numberEnv(uint64_t id)
    {
        auto & known = this->known[id].env;
        if (!known) {
            known = &state.mem.allocEnv(1);
            known->up = nullptr;
            known->values[0] = (Value *) id;
        }
        return known;
    }

    /// A value of Nix that the core has. A number that came back is a fault of the core.
    Value & valueOf(uint64_t id)
    {
        if (!shown.contains((Value *) id)) wrong(fmt("the core uses the number %x, which it does not have", id));
        return *(Value *) id;
    }

    [[noreturn]] static void wrong(const std::string & what)
    {
        writeFull(2, "BRIDGE: " + what + "\n");
        abort();
    }

    /* ---- Numbers that go back ---- */

    /// The caller reads the number for its question only after this.
    void beginQuestion()
    {
        if (isStressed && core && (++questions <= 1000 || questions % 1000 == 0)) giveBack();
    }

    /// A pointer that the collector of Nix clears. It is not in the memory of the collector.
    struct Weak
    {
        uint64_t id;
        void * value, * env, * set;
        void link()
        {
            for (auto at : {&value, &env, &set})
                if (*at) GC_general_register_disappearing_link(at, *at);
        }
        void unlink()
        {
            for (auto at : {&value, &env, &set}) GC_unregister_disappearing_link(at);
        }
    };

    void giveBack()
    {
        counts["scan"]++;
        // The strong tables stay until all links are there, because a link needs memory.
        std::vector<Weak> all;
        for (auto & [id, k] : known) {
            auto set = sets.find(id);
            all.push_back({id, k.value, k.env, set == sets.end() ? nullptr : (void *) set->second});
        }
        for (auto & [id, set] : sets)
            if (!known.contains(id)) all.push_back({id, nullptr, nullptr, (void *) set});
        for (auto & weak : all) weak.link();
        // `clear` leaves the pointers in memory that the collector reads.
        decltype(known)().swap(known);
        decltype(homes)().swap(homes);
        decltype(sets)().swap(sets);
        GC_gcollect();
        for (auto & weak : all) weak.unlink();
        std::vector<uint64_t> dead;
        for (auto & weak : all) {
            if (!weak.value && !weak.env && !weak.set) {
                dead.push_back(weak.id);
                continue;
            }
            if (weak.value || weak.env) known[weak.id] = {(Value *) weak.value, (Env *) weak.env};
            if (weak.set) {
                sets.emplace(weak.id, (const Bindings *) weak.set);
                homes.emplace((const Bindings *) weak.set, weak.id);
            }
        }
        std::vector<ec_failure> errors;
        {
            std::lock_guard l(deadErrors->lock);
            errors.swap(deadErrors->numbers);
        }
        counts["given-back"] += dead.size() + errors.size();
        if (!dead.empty() || !errors.empty()) core->values.release(core->self, dead.data(), dead.size(), errors.data(), errors.size());
    }

    void takeBack(std::span<const uint64_t> values, std::span<const ec_failure> errors)
    {
        counts["taken-back"] += values.size() + errors.size();
        for (auto id : values)
            if (!shown.erase((Value *) id)) wrong(fmt("the number %x comes back, but the core does not have it", id));
        std::vector<std::exception_ptr> ended;
        std::lock_guard l(failuresLock);
        for (auto number : errors) {
            auto i = failures.find(number);
            if (i == failures.end()) wrong(fmt("the error %d comes back a second time", number));
            ended.push_back(i->second);
            failures.erase(i);
        }
    }

    Symbol fromName(uint32_t name)
    {
        if (!name) return {};
        auto [i, isNew] = names.try_emplace(name);
        if (isNew) i->second = state.symbols.create(view(core->values.name(core->self, name)));
        return i->second;
    }

    Value * fromRef(const ec_ref & ref)
    {
        if (ref.side == EC_HOST) return &valueOf(ref.id);
        if (auto v = known[ref.id].value) return v;
        auto v = state.allocValue();
        v->mkThunk(numberEnv(ref.id), exprForce);
        return known[ref.id].value = v;
    }

    Value * primOp(std::string_view name)
    {
        Value * f = nullptr;
        if (auto a = state.getBuiltins().attrs()->get(state.symbols.create(name))) f = a->value;
        else if (auto a = nix::get(state.internalPrimOps, std::string(name))) f = *a;
        if (!f || !f->isPrimOp()) throw Error("the evaluator core needs the unknown builtin '%s'", name);
        return f;
    }

    ExprLambda * lambdaOf(const ec_value & in)
    {
        auto & f = *in.function;
        auto & fun = codes[f.code];
        if (fun) return fun;
        auto body = new ExprCallCore(*this);
        auto arg = fromName(f.argument);
        if (f.has_formals) {
            FormalsBuilder builder{.ellipsis = bool(f.has_ellipsis)};
            for (size_t n = 0; n < f.formal_count; n++)
                builder.formals.push_back({fromPos(f.formals[n].pos), fromName(f.formals[n].name), f.formals[n].has_default ? &exprDefault : nullptr});
            std::ranges::sort(builder.formals, {}, &Formal::name);
            fun = state.mem.exprs.add<ExprLambda>(state.positions, state.mem.exprs.alloc, fromPos(in.pos), arg, builder, body);
        } else
            fun = state.mem.exprs.add<ExprLambda>(fromPos(in.pos), arg ? arg : state.symbols.create("x"), body);
        if (f.name) fun->setName(fromName(f.name));
        body->lambda = fun;
        return fun;
    }

    void fromCore(const ec_value & in, Value & v)
    {
        if (in.self.side == EC_HOST) {
            v = valueOf(in.self.id);
            return;
        }
        switch (in.kind) {
        case EC_NULL: v.mkNull(); break;
        case EC_BOOL: v.mkBool(in.number); break;
        case EC_INT: v.mkInt(in.number); break;
        case EC_FLOAT: v.mkFloat(in.real); break;
        case EC_STRING: {
            NixStringContext context;
            for (size_t n = 0; n < in.count; n++) {
                checkNeeded(view(in.contexts[n]));
                context.insert(NixStringContextElem::parse(view(in.contexts[n])));
            }
            v.mkString(view(in.text), context, state.mem);
            break;
        }
        case EC_PATH: v.mkPath(SourcePath{in.tree == 1 ? ref<SourceAccessor>(state.corepkgsFS) : state.rootFS, CanonPath(view(in.text))}, state.mem); break;
        case EC_LIST: {
            auto list = state.buildList(in.count);
            for (size_t n = 0; n < in.count; n++) list[n] = fromRef(in.items[n]);
            v.mkList(list);
            // The core keeps this number. The next scan gives it back.
            if (in.self.side == EC_CORE && in.count >= EC_LONG_LIST) known.try_emplace(in.self.id);
            break;
        }
        case EC_SET: {
            if (auto i = sets.find(in.self.id); in.self.side == EC_CORE && i != sets.end()) {
                v.mkAttrs(const_cast<Bindings *>(i->second));
                break;
            }
            auto pos = fromPos(in.pos);
            auto out = state.buildBindings(in.count);
            for (size_t n = 0; n < in.count; n++) out.insert(fromName(in.attrs[n].name), fromRef(in.attrs[n].value), fromPos(in.attrs[n].pos));
            v.mkAttrs(out);
            if (in.count) {
                const_cast<Bindings *>(v.attrs())->pos = pos;
                if (in.self.side == EC_CORE) {
                    homes.try_emplace(v.attrs(), in.self.id);
                    sets.try_emplace(in.self.id, v.attrs());
                }
            }
            break;
        }
        case EC_FUNCTION:
            v.mkLambda(numberEnv(in.self.id), lambdaOf(in));
            break;
        case EC_BUILTIN: {
            Value res = *primOp(view(in.text));
            for (size_t n = 0; n < in.count; n++) {
                auto left = state.allocValue();
                *left = res;
                res.mkPrimOpApp(left, fromRef(in.items[n]));
            }
            v = res;
            break;
        }
        default: throw Error("unknown kind %d of a value of the evaluator core", in.kind);
        }
    }

    /* ---- To the core ---- */

    ec_ref toRef(Value * v)
    {
        if (v->isThunk() && v->thunk().expr == exprForce) return {(uint64_t) v->thunk().env->values[0], EC_CORE};
        if (v->isLambda())
            if (dynamic_cast<ExprCallCore *>(v->lambda().fun->body)) return {(uint64_t) v->lambda().env->values[0], EC_CORE};
        if (v->type</*invalidIsThunk=*/true>() == nAttrs)
            if (auto i = homes.find(v->attrs()); i != homes.end()) return {i->second, EC_CORE};
        shown.insert(v);
        return {(uint64_t) v, EC_HOST};
    }

    Value * onHeap(Value * v)
    {
        if (GC_base(v)) return v;
        auto copy = state.allocValue();
        *copy = *v;
        return copy;
    }

    ec_pos toPos(PosIdx pos) { return pos ? EC_HOST_POS | std::bit_cast<uint32_t>(pos) : 0; }

    void toCore(Value & v, ec_value & out)
    {
        texts.clear();
        out = {};
        switch (v.type()) {
        case nNull: out.kind = EC_NULL; break;
        case nBool: out.kind = EC_BOOL; out.number = v.boolean(); break;
        case nInt: out.kind = EC_INT; out.number = v.integer().value; break;
        case nFloat: out.kind = EC_FLOAT; out.real = v.fpoint(); break;
        case nString:
            out.kind = EC_STRING;
            out.text = text(v.string_view());
            contexts.clear();
            if (auto context = v.context())
                for (auto elem : *context) contexts.push_back(text(elem->view()));
            out.count = contexts.size();
            out.contexts = contexts.data();
            break;
        case nPath:
            out.kind = EC_PATH;
            out.tree = v.pathAccessor() == &*state.rootFS ? 0 : v.pathAccessor() == &*ref<SourceAccessor>(state.corepkgsFS) ? 1 : 2;
            out.text = text(v.pathStrView());
            out.self = toRef(onHeap(&v));
            break;
        case nList:
            out.kind = EC_LIST;
            items.clear();
            for (auto item : v.listView()) items.push_back(toRef(item));
            out.count = items.size();
            out.items = items.data();
            break;
        case nAttrs:
            out.kind = EC_SET;
            out.pos = toPos(v.attrs()->pos);
            out.self = toRef(onHeap(&v));
            attrs.clear();
            for (auto & a : *v.attrs()) attrs.push_back({a.name.getId(), 0, toPos(a.pos), toRef(a.value)});
            out.count = attrs.size();
            out.attrs = attrs.data();
            break;
        case nFunction:
            out.kind = v.isLambda() ? EC_FUNCTION : EC_BUILTIN;
            out.self = toRef(onHeap(&v));
            if (v.isLambda()) {
                auto & fun = *v.lambda().fun;
                formals.clear();
                auto from = fun.getFormals();
                if (from) {
                    for (auto & f : from->formals) formals.push_back({f.name.getId(), f.def != nullptr, toPos(f.pos)});
                    std::ranges::sort(formals, {}, [&](const ec_formal & f) { return std::string_view(state.symbols[std::bit_cast<Symbol>(f.name)]); });
                }
                out.pos = toPos(fun.pos);
                function = {.code = (uint64_t) &fun, .name = fun.name.getId(), .argument = fun.arg.getId(), .has_formals = from.has_value(), .has_ellipsis = from && from->ellipsis, .formal_count = formals.size(), .formals = formals.data()};
                out.function = &function;
            } else {
                auto p = v.isPrimOp() ? v.primOp() : v.primOpAppPrimOp();
                out.text = text(p->name);
            }
            break;
        case nExternal: out.kind = EC_EXTERNAL; out.self = toRef(onHeap(&v)); break;
        case nThunk:
        case nFailed: unreachable();
        }
    }

    /* ---- What Nix asks ---- */

    void giveNames()
    {
        std::vector<ec_text> names;
        while (knownSymbols < state.symbols.size()) names.push_back(text(state.symbols[std::bit_cast<Symbol>(uint32_t(++knownSymbols))]));
        if (!names.empty()) core->names(core->self, names.data(), names.size());
    }

    /// False: this file is for the evaluator of Nix.
    bool file(const SourcePath & path, Value & v)
    {
        ec_value out;
        ec_failure number;
        beginQuestion();
        giveNames();
        if (path.accessor == state.rootFS) {
            auto name = path.path.abs();
            number = core->file(core->self, text(name), nullptr, depthOf(state), &out);
        } else {
            named = path;
            auto name = path.to_string();
            auto content = path.readFile();
            auto t = text(content);
            number = core->file(core->self, text(name), &t, depthOf(state), &out);
        }
        if (number == EC_NOT_MINE) return false;
        ask(number);
        fromCore(out, v);
        return true;
    }

    bool isDone(Value & v)
    {
        return v.isThunk() && v.thunk().expr == exprForce && core->values.look(core->self, (uint64_t) v.thunk().env->values[0]) == EC_DONE;
    }

    void look(Value & v)
    {
        if (isDone(v)) state.forceValue(v, noPos);
    }

    void forgetFiles()
    {
        core->forget_files(core->self);
        giveBack();
    }
};

inline void ExprForceCore::eval(EvalState & state, Env & env, Value & v)
{
    ec_value out;
    bridge.beginQuestion();
    bridge.ask(bridge.core->values.force(bridge.core->self, (uint64_t) env.values[0], 0, depthOf(state), &out));
    bridge.fromCore(out, v);
}

inline void ExprCallCore::eval(EvalState & state, Env & env, Value & v)
{
    Value * arg;
    if (lambda->arg || !lambda->getFormals())
        arg = env.values[0];
    else {
        // Nix has checked the names, and the evaluator needs only those that the function takes.
        auto formals = lambda->getFormals();
        auto attrs = state.buildBindings(formals->formals.size());
        for (auto [n, f] : enumerate(formals->formals))
            if (env.values[n]) attrs.insert(f.name, env.values[n]);
        arg = state.allocValue();
        arg->mkAttrs(attrs);
    }
    bridge.beginQuestion();
    auto a = bridge.toRef(bridge.onHeap(arg));
    ec_value out;
    bridge.ask(bridge.core->values.call(bridge.core->self, (uint64_t) env.up->values[0], &a, 0, depthOf(state), &out));
    bridge.fromCore(out, v);
}

} // namespace nix
