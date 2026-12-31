// host.cc    a small Nix with the evaluator behind eval_core.h, for tests. run.sh says how to use it.
//
//   host eval ARG..          nix-instantiate --eval, but the evaluator gets the files
//   host again FILE          many sessions, one after the other, in one process
//   host stop [LOOP]         an interrupt in each kind of loop
//   host dead                too little room for values: Nix goes on without the evaluator
//   host full-tables         the same if the names of sets need all memory
//   host full-native         the same if one call of a builtin needs it
//   host small               much garbage with little memory
//   host short-memory        other processes have the memory, at the start or all the time
//   host ignored             errors that Nix ignores (EC_TRY), with several threads
//   host collections         values that Nix has while the evaluator frees others
//   host away                a helper that waits in a function of the host, perhaps for ever
//   host abort PROGRAM FILE  a thread of the evaluator ends in a function of the host
//   host late PROGRAM FILE   it ends after a wrong answer of the host
//   host fork FILE           children of a process with an evaluator
//   host questions           many small questions: how much memory each one keeps
//   host memory              a flake that no disk has
//   host unwritten           pure and read-only: only what an earlier evaluation wrote is in the store
//   host changes             a source that changes all the time, in a program that cannot begin again
//   host open                starts that cannot work
//   host processor           says whether the evaluator starts on this processor
#include "bridge.hh"
#include "nix/cmd/common-eval-args.hh"
#include "nix/expr/attr-path.hh"
#include "nix/expr/eval-gc.hh"
#include "nix/expr/print-ambiguous.hh"
#include "nix/expr/value-to-json.hh"
#include "nix/expr/value-to-xml.hh"
#include "nix/flake/settings.hh"
#include "nix/main/shared.hh"
#include "nix/store/store-open.hh"
#include "nix/util/current-process.hh"
#include "nix/util/terminal.hh"

#include <chrono>
#include <iostream>
#include <sys/wait.h>
#include <thread>
#ifdef __APPLE__
#include <crt_externs.h>
#include <mach/mach.h>
#endif

using namespace nix;
using Clock = std::chrono::steady_clock;

static bool beginsAgain = false;

/// As Nix does it: the program starts again, in the order of one thread or without the evaluator.
[[noreturn]] void nix::coreStopped(EvalState &, const CoreStopped & e)
{
    if (!beginsAgain) throw e;
    setenv("HOST_CORE", e.why == EC_CAREFUL ? "order" : "off", 1);
    if (auto log = getEnv("_NIX_EVAL_CORE_LOG")) Bridge::append(*log, fmt("again (%s): %s\n", getenv("HOST_CORE"), e.what()));
#ifdef __APPLE__
    restoreProcessContext();
    execv(getSelfExe()->c_str(), *_NSGetArgv());
#else
    auto args = tokenizeString<std::vector<std::string>>(readFile("/proc/self/cmdline"), std::string("\0", 1));
    restoreProcessContext();
    execv("/proc/self/exe", stringsToCharPtrs({args.begin(), args.end()}).data());
#endif
    throw SysError("starting again");
}

static double since(Clock::time_point start) { return std::chrono::duration<double, std::milli>(Clock::now() - start).count(); }

#ifdef __APPLE__
static long residentMB()
{
    mach_task_basic_info info;
    mach_msg_type_number_t count = MACH_TASK_BASIC_INFO_COUNT;
    if (task_info(mach_task_self(), MACH_TASK_BASIC_INFO, reinterpret_cast<task_info_t>(&info), &count) != KERN_SUCCESS)
        throw Error("no size of the memory");
    return info.resident_size >> 20;
}

static size_t threads()
{
    thread_act_array_t all;
    mach_msg_type_number_t count;
    if (task_threads(mach_task_self(), &all, &count) != KERN_SUCCESS) throw Error("no number of threads");
    for (size_t i = 0; i < count; i++) mach_port_deallocate(mach_task_self(), all[i]);
    vm_deallocate(mach_task_self(), reinterpret_cast<vm_address_t>(all), count * sizeof(*all));
    return count;
}

/// In bytes, and `ru_maxrss` of Linux is in KiB.
static size_t mostMemory(const rusage & use) { return use.ru_maxrss; }
#else
static long residentMB()
{
    auto words = tokenizeString<std::vector<std::string>>(readFile("/proc/self/statm"));
    return std::stol(words.at(1)) * getpagesize() >> 20;
}

static size_t threads() { return std::distance(std::filesystem::directory_iterator("/proc/self/task"), {}); }

static size_t mostMemory(const rusage & use) { return use.ru_maxrss * 1024ul; }
#endif

static int problems = 0;

static void check(bool isGood, const std::string & what)
{
    if (isGood) return;
    problems++;
    std::cout << "BAD: " << what << "\n";
}

struct Session
{
    std::shared_ptr<EvalState> state;
    std::optional<Bridge> bridge;

    explicit Session(uint32_t flags = 0)
    {
        state = std::make_shared<EvalState>(LookupPath{}, openStore(), fetchSettings, evalSettings);
        std::string why;
        if (!bridge.emplace(*state).open(why, flags)) throw Error("there is no evaluator: %s", why);
    }

    std::string json(Value & v)
    {
        NixStringContext context;
        std::ostringstream out;
        printValueAsJSON(*state, true, v, noPos, out, context, false);
        return out.str();
    }

    std::string file(const std::string & path)
    {
        auto v = state->allocValue();
        if (!bridge->file(state->rootPath(CanonPath(path)), *v)) throw Error("'%s' is not for the evaluator", path);
        return json(*v);
    }

    /// The value of a text, without its inner values.
    void force(std::string_view expression)
    {
        ec_value out;
        auto t = text(expression);
        bridge->ask(bridge->core->file(bridge->core->self, text("a text"), &t, 0, &out));
    }

    std::string result(std::string_view expression)
    {
        try {
            force(expression);
            return "";
        } catch (Error & e) {
            return e.info().msg.str();
        }
    }
};

static std::string createProgram(const std::string & name, const std::string & program)
{
    auto file = std::filesystem::path(getEnv("TMPDIR").value_or("/tmp")) / fmt("%s-%d.nix", name, getpid());
    writeFile(file, program);
    return file.string();
}

static std::string byNix(EvalState & state, const std::string & path)
{
    Value v;
    state.evalFile(state.rootPath(CanonPath(path)), v);
    NixStringContext context;
    std::ostringstream out;
    printValueAsJSON(state, true, v, noPos, out, context, false);
    return out.str();
}

static std::string byNix(const std::string & path)
{
    EvalState state(LookupPath{}, openStore(), fetchSettings, evalSettings);
    return byNix(state, path);
}

/* ---- Modes ---- */

static void again(const std::string & path)
{
    auto want = byNix(path);
    long first = 0, last = 0;
    size_t before = threads();
    const int count = 20;
    for (int i = 0; i < count; i++) {
        Session session;
        check(session.file(path) == want, fmt("the value of session %d", i));
        session.bridge.reset();
        last = residentMB();
        // The folder still has a thread for a moment after `pthread_join`.
        for (int wait = 0; wait < 100 && threads() != before; wait++) usleep(10000);
        check(threads() == before, fmt("%d threads are left", threads() - before));
        if (i == 1) first = last;
    }
    // The collector of Nix keeps the values of each session.
    check(last < first + 100, fmt("%d MB after 2 sessions, %d MB after %d", first, last, count));
    std::cout << fmt("%d sessions, %d MB after the second one, %d MB after the last one\n", count, first, last);
}

/// Each one runs for a long time in another loop of the evaluator, and then fails, so a part of it runs two times.
static const std::map<std::string, std::string> loops{
    {"calls", "let f = n: if n == 0 then 0 else f (n - 1); in builtins.foldl' (a: i: a + f 1000) 0 (builtins.genList (i: i) 100000)"},
    {"items", "builtins.length (builtins.concatLists (builtins.genList (i: builtins.genList (j: i) 1000) 100000))"},
    {"threads", "builtins.foldl' (a: b: a + b) 0 (map (i: builtins.foldl' (a: b: a + b) i (builtins.genList (x: x) 10000)) (builtins.genList (i: i) 10000))"},
    {"sort", "builtins.length (builtins.sort (a: b: a < b) (builtins.genList (i: i * 7919 / 13) 10000000))"},
    {"equal", "let x = i: builtins.genList (j: { a = j; }) 10000000; in x 1 == x 2"},
    {"deep", "builtins.deepSeq (builtins.genList (i: { a = [ i ]; }) 10000000) 1"},
    {"json", "builtins.stringLength (builtins.toJSON (builtins.genList (i: { a = [ i ]; }) 10000000))"},
    {"closure", "builtins.length (builtins.genericClosure { startSet = [ { key = 0; } ]; operator = x: if x.key > 10000000 then [ ] else [ { key = x.key + 1; } ]; })"},
    {"text", "builtins.stringLength (builtins.foldl' (a: i: a + \"text\") \"\" (builtins.genList (i: i) 200000))"},
    {"replace", "let t = builtins.concatStringsSep \"a\" (builtins.genList toString 10000000); in builtins.stringLength (builtins.replaceStrings [ \"a\" ] [ \"b\" ] t)"},
    {"hash", "builtins.foldl' (a: i: builtins.hashString \"sha512\" a) \"\" (builtins.genList (i: i) 10000000)"},
    {"match", "builtins.length (builtins.filter (i: builtins.match \"(a|b)*c\" \"ababababab${toString i}\" == null) (builtins.genList (i: i) 10000000))"},
    {"caught", "builtins.length (builtins.filter (i: (builtins.tryEval (throw \"x\")).success) (builtins.genList (i: i) 10000000))"},
    {"sets", "builtins.length (builtins.attrNames (builtins.foldl' (a: i: a // { ${toString i} = i; }) { } (builtins.genList (i: i) 1000000)))"},
    {"groups", "builtins.length (builtins.attrNames (builtins.groupBy (i: toString (i / 3)) (builtins.genList (i: i) 10000000)))"},
    {"names", "let s = builtins.listToAttrs (builtins.genList (i: { name = toString i; value = i; }) 1000000); in builtins.length (builtins.concatMap (i: builtins.attrNames s) (builtins.genList (i: i) 1000))"},
    {"known", "let x = builtins.genList (i: { a = i; }) 3000000; in builtins.deepSeq x (builtins.foldl' (a: i: a && x == builtins.map (y: y) x) true (builtins.genList (i: i) 1000))"},
};

static void stop(const std::string & only)
{
    const double most = 5000 * std::stod(getEnv("SLOWER").value_or("1"));
    double worst = 0;
    int hits = 0;
    for (auto & [name, expression] : loops) {
        if (!only.empty() && name != only) continue;
        // No collector runs, so the values of one loop are enough for one session.
        Session session;
        for (int delay : {30, 300, 1500}) {
            std::string failing = "builtins.seq (" + expression + ") (throw \"the end\")", got;
            std::atomic<bool> isReady = false;
            bool isStopped = false;
            Clock::time_point stopped;
            std::thread other([&] {
                std::this_thread::sleep_for(std::chrono::milliseconds(delay));
                if (isReady) return;
                stopped = Clock::now();
                session.bridge->core->stop(session.bridge->core->self);
            });
            try {
                session.force(failing);
            } catch (Interrupted &) {
                got = "interrupted";
            } catch (Error & e) {
                got = e.info().msg.str();
            } catch (CoreStopped & e) {
                got = e.what();
                isStopped = true;
            }
            isReady = true;
            auto end = Clock::now();
            other.join();
            if (got == "interrupted") {
                hits++;
                auto took = std::chrono::duration<double, std::milli>(end - stopped).count();
                worst = std::max(worst, took);
                check(took < most, fmt("'%s' went on for %.0f ms after the interrupt", name, took));
            } else
                check(got == "the end", fmt("'%s' gives '%s'", name, got));
            if (isStopped) break;
            // The interrupt can come after the end of the question. Then it is for the next one.
            session.result("1");
            check(session.result("1") == "", "a question after an interrupt fails");
        }
    }
    check(!only.empty() || hits >= int(loops.size()), fmt("only %d interrupts", hits));
    std::cout << fmt("%d interrupts, the slowest one took %.0f ms\n", hits, worst);
}

static std::map<std::string, uint64_t> countsOf(Session & session)
{
    std::map<std::string, uint64_t> counts;
    session.bridge->core->statistics(session.bridge->core->self, &counts, [](void * to, ec_text name, uint64_t count) {
        (*static_cast<std::map<std::string, uint64_t> *>(to))[std::string(view(name))] = count;
    });
    return counts;
}

/// A program with much garbage, as many bytes of objects as of thunks, ends below a small limit.
static void small(size_t limit)
{
    Bridge::memory.all = limit;
    Bridge::memory.canEnd = true;
    Session session;
    auto value = session.file(createProgram("small", R"(
      let
        inherit (builtins) concatLists foldl' genList length;
        work = i: foldl' (a: k: a + length (concatLists (genList (x: [ x a k i ]) 300)) - 1200) i (genList (k: k) 14000);
      in foldl' (a: i: a + work i) 0 (genList (i: i) 8))"));
    rusage use;
    getrusage(RUSAGE_SELF, &use);
    check(value == "28", "the value is " + value);
    std::cout << fmt("the limit is %d MB, and the process had %d MB\n", limit >> 20, mostMemory(use) >> 20);
}

/// Other processes have nearly all memory at the start, or all the time. In a program that cannot begin again, no question may fail
/// because of that, and the evaluator must not do much more work than with much memory.
static void shortMemory()
{
    constexpr auto MB = uint64_t(1) << 20;
    auto file = createProgram("short-memory", R"(
      let
        inherit (builtins) concatLists foldl' genList length;
        keep = genList (i: { inherit i; j = [ i i i i ]; }) 1000000;
        work = i: foldl' (a: k: a + length (concatLists (genList (x: [ x a k i ]) 300)) - 1200) i (genList (k: k) 8000);
      in foldl' (a: x: a + x.i) 0 keep + foldl' (a: i: a + work i) 0 (genList (i: i) 8) + foldl' (a: x: a + x.i) 0 keep)");
    auto collections = [](Session & session) { return countsOf(session).at("collections"); };
    auto run = [&](std::string_view name) {
        Session session;
        auto start = Clock::now();
        auto value = session.file(file);
        check(value == "999999000028", fmt("%s: the value is %s", name, value));
        for (int i = 0; i < 3; i++) {
            auto next = session.result("builtins.length (builtins.genList (i: i) 1000)");
            check(next.empty(), fmt("%s: a later question gives %s", name, next));
        }
        std::cout << fmt("%s: %.0f ms, %d collections, %d questions for the memory\n", name, since(start), collections(session),
            Bridge::memory.questions.exchange(0));
        return collections(session);
    };
    auto & memory = Bridge::memory;
    auto usual = run("much memory");
    memory.all = 4000 * MB;
    memory.others = 3900 * MB;
    std::atomic<bool> isDone = false;
    std::thread other([&] {
        // Not after some time: a fast computer makes more collections in it.
        while (memory.questions < 10 && !isDone) std::this_thread::sleep_for(std::chrono::milliseconds(1));
        memory.others = 0;
    });
    auto atStart = run("little at the start");
    isDone = true;
    other.join();
    check(memory.least < 100 * MB, "the memory was never short");
    check(atStart <= usual + 12, fmt("%d collections, but %d with much memory", atStart, usual));
    memory.others = memory.all;
    auto never = run("never any");
    check(never > usual, "without memory, the evaluator collects no more than with much of it");
    check(never < 300, fmt("%d collections", never));
}

static void dead(size_t limit, bool isRoom, const std::string & program)
{
    if (isRoom)
        setenv("BRIDGE_BYTES", std::to_string(limit).c_str(), 1);
    else {
        Bridge::memory.all = limit;
        Bridge::memory.canEnd = true;
    }
    Session session;
    uint32_t why = 0;
    std::string what;
    try {
        session.force(program);
    } catch (CoreStopped & e) {
        why = e.why;
        what = e.what();
    }
    // With less memory, one thread can perhaps do it. With less room for the heap, it cannot.
    auto want = !isRoom && getEnv("BRIDGE_THREADS") != "1" ? EC_CAREFUL : EC_DEAD;
    check(why == want, fmt("the class of the error is %d, and not %d", why, uint32_t(want)));
    rusage use;
    getrusage(RUSAGE_SELF, &use);
    // The libraries of Nix are in the memory, too.
    auto most = isRoom ? limit / 4 * 5 + (250u << 20) : limit + (100u << 20);
    check(mostMemory(use) < most, fmt("the limit is %d MB, and the process had %d MB", limit >> 20, mostMemory(use) >> 20));
    Value v;
    session.state->eval(session.state->parseExprFromString("1 + 1", session.state->rootPath(CanonPath::root)), v);
    check(v.integer().value == 2, "Nix cannot go on");
    // Each later question fails in the same way.
    try {
        session.force("1");
        check(false, "a question to a dead evaluator has an answer");
    } catch (CoreStopped & e) {
        check(e.why == want, "a second error has another class");
    }
    auto start = Clock::now();
    session.bridge.reset();
    check(since(start) < 1000, "the end waits");
    std::cout << what << fmt(" with %d MB\n", mostMemory(use) >> 20);
}

/// Nix has values from before and from after each collection, and asks for more of them. In the stress mode, only a program with
/// little garbage has a collection at each safe point.
static void collections(std::string_view mode)
{
    bool isLarge = mode == "collections";
    settings.readOnlyMode = true;
    auto folder = std::filesystem::path(getEnv("TMPDIR").value_or("/tmp")) / fmt("collections-%d", getpid());
    createDirs(folder);
    auto file = folder / "file.nix";
    writeFile(file, fmt("let SIZE = %d; in ", isLarge ? 1000000 : 10) + R"({
      items = builtins.genList (i: { a = i; b = [ "text ${toString i}" (i + 0.5) ./x ]; f = x: { inherit x; y = i; }; }) 400;
      garbage = n: builtins.foldl' (a: i: a + builtins.stringLength (toString (i + n))) 0 (builtins.genList (i: i) SIZE);
      same = f: g: [ (f == g) ([ f ] == [ g ]) ];
      apply = f: x: f x;
      first = x: x.back;
      hold = x: builtins.seq x (if builtins.isAttrs x then builtins.seq x.back { get = x; } else let r = { get = if true then x else 0; }; in builtins.seq r.get r);
      grab = s: builtins.deepSeq s { get = s; };
      small = i: [ (i * 3) [ ] { } ];
      made = f: { get = f 1; };
      once = f: n: let text = "late ${f n}"; long = builtins.concatStringsSep "" (builtins.genList (i: "0123456789") 10000);
        loop = i: x: if i == 0 then throw text else loop (i - 1) { a = x; }; in
        if text != "" && builtins.deepSeq (builtins.genList (i: builtins.hashString "sha256" "${toString i} ${long}") 400) true
        then loop 3000 n else 0;
      failing = f: { x = f 7; };
      again = set: set.x;
      fails = i: throw "error ${toString i}";
      caught = f: n: builtins.foldl' (a: i: if (builtins.tryEval (f i)).success then a else a + 1) 0 (builtins.genList (i: i) n);
    })");
    EvalState nix(LookupPath{}, openStore(), fetchSettings, evalSettings);
    Session session;
    auto & state = *session.state;
    Value ours, theirs;
    session.bridge->file(state.rootPath(CanonPath(file.string())), ours);
    nix.evalFile(nix.rootPath(CanonPath(file.string())), theirs);
    auto part = [](EvalState & state, Value & set, std::string_view name) -> Value & {
        state.forceAttrs(set, noPos, "");
        return *set.attrs()->get(state.symbols.create(name))->value;
    };
    auto applied = [](EvalState & state, Value & f, std::vector<Value *> arguments) {
        auto v = state.allocValue();
        state.callFunction(f, arguments, *v, noPos);
        return v;
    };
    auto json = [](EvalState & state, Value & v) {
        NixStringContext context;
        std::ostringstream out;
        printValueAsJSON(state, true, v, noPos, out, context, false);
        return out.str();
    };
    // A function of Nix that the evaluator calls, and one of the evaluator that comes back to it.
    auto own = [](EvalState & state) {
        auto v = state.allocValue();
        state.eval(state.parseExprFromString("x: { back = x; }", state.rootPath(CanonPath::root)), *v);
        return v;
    };
    auto ownOurs = own(state), ownTheirs = own(nix);
    auto step = [&](EvalState & state, Value & set, Value & own, int i) {
        auto & items = part(state, set, "items");
        state.forceList(items, noPos, "");
        auto & item = *items.listView()[i * 7 % 400];
        auto n = state.allocValue();
        n->mkInt(i);
        auto text = json(state, *applied(state, part(state, set, "garbage"), {n}));
        text += json(state, part(state, item, "b"));
        text += json(state, *applied(state, part(state, item, "f"), {n}));
        auto & f = part(state, item, "f");
        text += json(state, *applied(state, part(state, set, "same"), {&f, &f}));
        // A function of the evaluator goes through Nix and back.
        auto & same = part(state, *applied(state, part(state, set, "apply"), {&own, &f}), "back");
        text += json(state, *applied(state, part(state, set, "same"), {&f, &same}));
        auto back = applied(state, part(state, set, "apply"), {&own, n});
        // The evaluator can give the number of `back` to Nix just before the second of these calls, which has it again.
        for (int i = 0; i < 2; i++) text += json(state, *applied(state, part(state, set, "first"), {back}));
        return text + json(state, *back);
    };
    // The second pass takes the answer of the first one.
    auto namer = state.allocValue();
    state.eval(state.parseExprFromString("i: \"answer ${toString i}\"", state.rootPath(CanonPath::root)), *namer);
    for (int i = 0; i < (mode == "numbers" ? 0 : 6); i++) {
        auto n = state.allocValue();
        n->mkInt(i);
        auto & calls = session.bridge->counts["call"];
        size_t before = calls, passes = countsOf(session)["passes"];
        std::string got = "a value";
        try {
            applied(state, part(state, ours, "once"), {namer, n});
        } catch (ThrownError & e) {
            got = e.info().msg.str();
        }
        check(got == fmt("late answer %d", i) && calls == before + 1, fmt("'%s' after %d calls", got, calls - before));
        if (mode == "answers") check(countsOf(session)["passes"] >= passes + 2, "no second pass");
    }
    if (mode == "answers") return;
    // The evaluator holds these values of Nix while collections move them. They have to come back as the same ones.
    std::vector<std::pair<Value *, Value *>, traceable_allocator<std::pair<Value *, Value *>>> held;
    // They die before the values after them, which then move.
    std::vector<Value *, traceable_allocator<Value *>> before;
    auto hold = [&](int i) {
        auto n = state.allocValue(), f = own(state);
        n->mkInt(i);
        for (int k = 0; k < 20; k++) before.push_back(applied(state, part(state, ours, "small"), {n}));
        for (auto v : {f, applied(state, *f, {n})}) held.push_back({v, applied(state, part(state, ours, "hold"), {v})});
    };
    auto look = [&](int i) {
        for (auto & [want, holder] : held) {
            auto & got = part(state, *holder, "get");
            state.forceValue(got, noPos);
            bool isSame = want->type() == nAttrs ? got.type() == nAttrs && got.attrs() == want->attrs() : got.isLambda() && got.lambda().fun == want->lambda().fun && got.lambda().env == want->lambda().env;
            check(isSame, fmt("after step %d, a value of Nix is another one", i));
            if (want->isLambda()) {
                auto n = state.allocValue();
                n->mkInt(i);
                check(json(state, part(state, *applied(state, part(state, ours, "apply"), {holder->attrs()->begin()->value, n}), "back")) == std::to_string(i), "the call of a value that came back");
            }
        }
        held.clear();
    };
    // The stress mode ends after 10,000 collections.
    for (int i = 0; i < (isLarge ? 60 : 9); i++) {
        hold(i);
        if (i % 3 == 2) look(i);
        auto got = step(state, ours, *ownOurs, i), want = step(nix, theirs, *ownTheirs, i);
        check(got == want, fmt("step %d gives %s, but Nix gives %s", i, got.substr(0, 300), want.substr(0, 300)));
        decltype(before)().swap(before);
        if (!isLarge || i % 4 == 3) session.bridge->giveBack();
    }
    // A function of Nix that never had a cell.
    auto maker = state.allocValue();
    state.eval(state.parseExprFromString("i: x: { back = x + i; }", state.rootPath(CanonPath::root)), *maker);
    std::vector<Value *, traceable_allocator<Value *>> makers;
    for (int i = 0; i < 20; i++) {
        makers.push_back(applied(state, part(state, ours, "made"), {maker}));
        state.forceValue(part(state, *makers.back(), "get"), noPos);
        auto n = state.allocValue();
        n->mkInt(i);
        for (auto holder : makers)
            check(json(state, part(state, *applied(state, part(state, ours, "apply"), {holder->attrs()->begin()->value, n}), "back")) == std::to_string(i + 1), "the call of a function that a function made");
    }
    // A small value of Nix becomes one of the evaluator, which has the same word in other places.
    auto late = state.allocValue();
    state.eval(state.parseExprFromString("i: { a = i * 3; b = builtins.filter (x: x != i) [ i ]; c = removeAttrs { x = i; } [ \"x\" ]; }", state.rootPath(CanonPath::root)), *late);
    std::vector<Value *, traceable_allocator<Value *>> grabbed;
    for (int i = 0; i < 20; i++) {
        auto n = state.allocValue();
        n->mkInt(i);
        grabbed.push_back(applied(state, part(state, ours, "grab"), {applied(state, *late, {n})}));
        applied(state, part(state, ours, "garbage"), {n});
        session.bridge->giveBack();
        check(json(state, *applied(state, part(state, ours, "small"), {n})) == fmt("[%d,[],{}]", i * 3), "values that Nix had too");
    }
    // An error of Nix that a thunk of the evaluator has.
    auto thrower = state.allocValue();
    state.eval(state.parseExprFromString("i: throw \"error ${toString i}\"", state.rootPath(CanonPath::root)), *thrower);
    auto failing = applied(state, part(state, ours, "failing"), {thrower});
    for (int i = 0; i < 4; i++) {
        std::string got = "a value";
        try {
            applied(state, part(state, ours, "again"), {failing});
        } catch (ThrownError & e) {
            got = e.info().msg.str();
        }
        check(got == "error 7", fmt("round %d of an error of Nix: %s", i, got));
        auto n = state.allocValue();
        n->mkInt(i);
        applied(state, part(state, ours, "garbage"), {n});
        session.bridge->giveBack();
    }
    // The errors of each side that the other one has caught.
    auto caught = [&](Value & set, int count) {
        auto n = state.allocValue();
        n->mkInt(count);
        check(json(state, *applied(state, part(state, set, "caught"), {thrower, n})) == std::to_string(count), "the number of caught errors");
        for (int i = 0; i < count; i++) {
            n = state.allocValue();
            n->mkInt(i);
            try {
                applied(state, part(state, set, "fails"), {n});
                check(false, "a call without its error");
            } catch (ThrownError & e) {
                if (e.info().msg.str() != fmt("error %d", i)) check(false, "another error");
            }
        }
    };
    caught(ours, isLarge ? 20000 : 200);
    if (isLarge)
        for (int i = 0; i < 20000; i++) state.forceValue(part(state, *applied(state, part(state, ours, "made"), {maker}), "get"), noPos);
    session.bridge->giveBack();
    check(session.bridge->shown.size() < 5000, fmt("the evaluator keeps %d values of Nix", session.bridge->shown.size()));
    check(session.bridge->failures.size() < 5000, fmt("the evaluator keeps %d errors of Nix", session.bridge->failures.size()));
    check(session.bridge->deadErrors->numbers.empty(), "errors that nobody gave back");
    auto counts = countsOf(session);
    if (isLarge) check(counts["collections"] >= 3, "too few collections");
    check(counts["numbers"] < 2000, fmt("Nix keeps %d numbers", counts["numbers"]));
    if (isLarge) check(session.bridge->counts["given-back"] > 20000 && session.bridge->counts["taken-back"] > 10000, fmt("only %d and %d numbers went back", session.bridge->counts["given-back"].load(), session.bridge->counts["taken-back"].load()));
    // A number that nobody gave to Nix.
    ec_value out;
    auto number = session.bridge->core->values.force(session.bridge->core->self, uint64_t(1) << 63 | 1u << 20, 0, 1, &out);
    ec_error error;
    session.bridge->core->values.error(session.bridge->core->self, number, &error);
    check(error.error_class == EC_DEAD, fmt("a wrong number gives an error of class %d", error.error_class));
    std::cout << fmt("%d collections, %d numbers, %d MB\n", counts["collections"], counts["numbers"], residentMB());
    std::filesystem::remove_all(folder);
}

/// The main thread has to collect, to fail, to stop and to end while a helper reads a file for a very long time.
static void away()
{
    settings.readOnlyMode = true;
    auto folder = std::filesystem::path(getEnv("TMPDIR").value_or("/tmp")) / fmt("away-%d", getpid());
    createDirs(folder);
    writeFile(folder / "slow", "a slow text");
    // The main thread has the first item of a list, and a helper soon comes to the last one.
    std::string start = "let garbage = n: builtins.foldl' (a: i: a + builtins.stringLength (toString (i + n))) 0 (builtins.genList (i: i) 1000000);"
        " long = count: builtins.foldl' (a: i: a + garbage i) 0 (builtins.genList (i: i) count);"
        " small = builtins.genList (i: builtins.foldl' (a: b: a + b) i (builtins.genList (x: x) 100)) 200;"
        " slow = builtins.readFile " + (folder / "slow").string() + "; in ";
    std::map<std::string, std::string> programs{
        {"needs", start + "builtins.toJSON ([ (long 40) ] ++ small ++ [ slow ])"},
        {"fails", start + "builtins.deepSeq ([ (long 2) ] ++ small ++ [ (throw \"the end\") slow ]) 1"},
        {"stops", start + "builtins.deepSeq ([ (long 100000) ] ++ small ++ [ slow ]) 1"},
        {"caught", start + "[ (builtins.tryEval (builtins.deepSeq ([ (long 2) ] ++ small ++ [ (throw \"x\") slow ]) 1)) (long 20) ]"},
        {"ends", start + "builtins.tryEval (builtins.deepSeq ([ (long 2) ] ++ small ++ [ (throw \"x\") slow ]) 1)"},
    };
    for (auto & [name, program] : programs) {
        auto file = folder / (name + ".nix");
        writeFile(file, program);
        auto want = name == "fails" || name == "stops" ? "" : byNix(file.string());
        // Its thread never ends.
        auto & session = *new Session;
        session.bridge->waits = "/slow";
        auto start = Clock::now();
        std::string got;
        std::thread other;
        if (name == "stops")
            other = std::thread([&] {
                std::this_thread::sleep_for(std::chrono::duration<double>(4 * std::stod(getEnv("SLOWER").value_or("1"))));
                session.bridge->core->stop(session.bridge->core->self);
            });
        try {
            got = session.file(file.string());
        } catch (Interrupted &) {
            got = "interrupted";
        } catch (Error & e) {
            got = e.info().msg.str();
        } catch (CoreStopped & e) {
            got = fmt("stopped: %s", e.what());
        }
        if (other.joinable()) other.join();
        if (name == "fails") want = "the end";
        if (name == "stops") want = "interrupted";
        check(got == want, fmt("%s gives '%s', but Nix gives '%s'", name, got.substr(0, 300), want.substr(0, 300)));
        int reads = session.bridge->waiting;
        check(reads == (name == "needs" ? 2 : 1), fmt("%s: %d reads of the slow file", name, reads));
        auto collections = countsOf(session)["collections"];
        check(collections >= (name == "fails" || name == "ends" ? 0 : 2), fmt("%s: %d collections", name, collections));
        check(session.result("1") == "", "a question after it fails");
        auto took = since(start);
        auto end = Clock::now();
        session.bridge->core->end(session.bridge->core->self);
        check(took < 30000 && since(end) < 3000, fmt("%s takes %.0f ms, and the end %.0f ms", name, took, since(end)));
        std::cout << fmt("%s: %d collections, %.0f ms, the end %.0f ms\n", name, collections, took, since(end));
    }
    std::filesystem::remove_all(folder);
}

/// A thread of the evaluator ends in a function of the host.
static void abortInside(const char * how, const std::string & program, const std::string & file)
{
    setenv(how, file.c_str(), 1);
    Session session;
    uint32_t why = 0;
    try {
        session.force(program);
    } catch (CoreStopped & e) {
        why = e.why;
    }
    check(why == EC_DEAD, fmt("the class of the error is %d", why));
    auto start = Clock::now();
    session.bridge.reset();
    check(since(start) < 1000, "the end waits");
    std::cout << "the evaluator ends\n";
}

static void children(const std::string & path)
{
    Session session;
    auto want = session.file(path);
    for (int i = 0; i < 20; i++) {
        pid_t child = fork();
        if (!child) {
            Value v;
            session.state->eval(session.state->parseExprFromString("1 + 1", session.state->rootPath(CanonPath::root)), v);
            _exit(v.integer().value == 2 ? 0 : 1);
        }
        int status = 0;
        waitpid(child, &status, 0);
        check(status == 0, fmt("the status of a child is %d", status));
    }
    session.bridge->forgetFiles();
    check(session.file(path) == want, "the evaluator gives another value after its children");
    std::cout << "20 children\n";
}

/// The evaluator gives its memory back 50 ms after its end. A process can end before that, meanwhile and after it.
static void ends(const std::string & path)
{
    const int count = 60;
    for (int i = 0; i < count; i++) {
        pid_t child = fork();
        if (!child) {
            Session session;
            session.file(path);
            session.bridge.reset();
            usleep(40000 + i * 500);
            exit(0);
        }
        int status = 0;
        waitpid(child, &status, 0);
        check(status == 0, fmt("the status of a process that ends %d us after its evaluator is %d", 40000 + i * 500, status));
    }
    std::cout << count << " processes\n";
}

/// Nix goes on after an error of one package. Then the helpers must work again: without them, a comparison whose order is not known
/// needs a new start. After 32 errors there are no helpers, and nothing may become full.
static void afterError()
{
    Session session;
    const std::string work = "work = i: builtins.foldl' (a: b: a + b) i (builtins.genList (x: x) 200);";
    for (int i = 0; i < 2000; i++) {
        auto error = session.result(fmt("let %s in builtins.deepSeq (builtins.genList work 200) (throw \"error %d\")", work, i));
        check(error == fmt("error %d", i), "the error: " + error);
        if (i >= 32) continue;
        auto set = fmt("{ first%1% = work 1; second%1% = work 2; third%1% = work 3; }", i);
        error = session.result(fmt("let %s in assert %s == %s; 1", work, set, set));
        check(error == "", "the comparison: " + error);
    }
    std::cout << "2000 errors, and 32 comparisons\n";
}

struct Lines : Logger
{
    std::vector<std::string> all;
    void log(Verbosity, std::string_view line) noexcept override { all.emplace_back(line); }
    void logEI(const ErrorInfo &) noexcept override {}
};

/// The files of a folder in one session, each one as the only file in Nix. Some end in an error, and the session goes on. After so many
/// files, or if the evaluator gives its work back, a new session comes. The order of messages does not count.
static void session(const std::string & folder, int most)
{
    settings.readOnlyMode = true;
    int files = 0, errors = 0, again = 0, different = 0;
    std::optional<Session> now;
    // The earlier files decide the order of the names, and so which one of two undefined variables an error names.
    std::shared_ptr<EvalState> nix;
    auto answer = [](auto && value) {
        Lines lines;
        auto usual = std::exchange(logger, &lines);
        Finally goBack([&] { logger = usual; });
        auto withLines = [&](std::string text) {
            std::sort(lines.all.begin(), lines.all.end());
            for (auto & line : lines.all) text += "\n" + line;
            return text;
        };
        try {
            return withLines(value());
        } catch (Error & e) {
            // Programs ask for the class: `nix search` ignores each EvalError.
            return withLines(fmt("error: %d %s", Bridge::classOf(e), e.info().msg.str()));
        } catch (CoreStopped &) {
            throw;
        } catch (std::exception & e) {
            return withLines(fmt("error: none %s", e.what()));
        }
    };
    std::vector<std::filesystem::path> paths;
    for (auto & entry : std::filesystem::directory_iterator(folder)) paths.push_back(entry.path());
    std::sort(paths.begin(), paths.end());
    for (auto & path : paths) {
        if (files++ % most == 0) now.reset();
        if (!now) {
            now.emplace();
            nix = std::make_shared<EvalState>(LookupPath{}, openStore(), fetchSettings, evalSettings);
        }
        auto want = answer([&] { return byNix(*nix, path); });
        std::string got;
        try {
            got = answer([&] { return now->file(path); });
        } catch (CoreStopped & e) {
            again++;
            now.reset();
            continue;
        }
        errors += got.starts_with("error: ");
        if (got == want) continue;
        different++;
        std::cout << fmt("BAD: %s\n  Nix: %s\n  now: %s\n", path.string(), want.substr(0, 300), got.substr(0, 300));
    }
    check(different == 0 && again * 10 < files, "the answers");
    std::cout << fmt("%d files, %d errors, %d different, %d times back\n", files, errors, different, again);
}

/// The class, the text and the places of an error.
static std::string errorOf(Session & session, ec_failure failure)
{
    auto core = session.bridge->core;
    ec_error error;
    core->values.error(core->self, failure, &error);
    auto res = fmt("%d %s %d", error.error_class, view(error.text), uint32_t(error.pos));
    for (size_t i = 0; i < error.trace_count; i++) res += fmt(", %s %d", view(error.traces[i].text), uint32_t(error.traces[i].pos));
    return res;
}

/// The error of the first attribute. Each text is another file.
static std::string errorOf(Session & session, std::string_view expression, ec_pos pos)
{
    auto core = session.bridge->core;
    ec_value set, out;
    auto t = text(expression);
    session.bridge->ask(core->file(core->self, text("a text"), &t, 0, &set));
    return errorOf(session, core->values.force(core->self, set.attrs[0].value.id, pos, 1, &out));
}

/// The evaluator does not use this place yet, so it has to be as none.
static void placeOfThunk()
{
    Session session(EC_SHOW_TRACE);
    for (std::string expression : {"builtins.mapAttrs (n: _: throw n) { a = 1; }", "{ a = builtins.head [ ]; }", "rec { a = a; }"}) {
        auto want = errorOf(session, expression, 0), got = errorOf(session, expression, EC_THUNK_POS);
        check(got == want, fmt("%s: with EC_THUNK_POS '%s', and without a place '%s'", expression, got, want));
    }
}

static ec_value valueOf(Session & session, std::string_view expression)
{
    ec_value value;
    auto t = text(expression);
    session.bridge->ask(session.bridge->core->file(session.bridge->core->self, text("a text"), &t, 0, &value));
    return value;
}

static int64_t numberOf(Session & session, const ec_ref & value)
{
    ec_value out;
    session.bridge->ask(session.bridge->core->values.force(session.bridge->core->self, value.id, 0, 0, &out));
    return out.number;
}

/// The size, the place and the attributes of a set: names, places and numbers. With EC_LATE_SETS, `attribute` has to say the same.
static std::string attrsOf(Session & session, std::string_view expression, bool isLate)
{
    auto core = session.bridge->core;
    auto set = valueOf(session, expression);
    auto res = fmt("%d at %d:", set.count, set.pos);
    check(!set.attrs == isLate, fmt("%s: it comes without attributes", expression));
    if (isLate) {
        ec_value all;
        session.bridge->ask(core->values.force(core->self, set.self.id, EC_ALL_ATTRS, 0, &all));
        check(all.self.id == set.self.id && all.count == set.count && all.pos == set.pos, fmt("%s: the same set", expression));
        set = all;
    }
    for (auto & attr : std::vector(set.attrs, set.attrs + set.count)) {
        auto name = view(core->values.name(core->self, attr.name));
        auto number = numberOf(session, attr.value);
        res += fmt(" %s %d %d,", name, attr.pos, number);
        ec_attribute one;
        session.bridge->ask(core->attribute(core->self, set.self.id, text(name), 0, 0, &one));
        check(one.found == EC_FOUND && one.pos == attr.pos && numberOf(session, one.value) == number, fmt("%s: %s", expression, name));
    }
    return res;
}

static uint32_t foundIn(Session & session, const ec_ref & value, std::string_view name)
{
    ec_attribute attribute;
    session.bridge->ask(session.bridge->core->attribute(session.bridge->core->self, value.id, text(name), 0, 0, &attribute));
    return attribute.found;
}

static void attributes()
{
    std::string small = "rec { drvPath = 1; b = 2; c = b + 1; d = 4; e = 5; f = 6; g = 7; h = 8; }", nine = small + " // { i = 9; }";
    std::map<std::string, bool> sets{
        {small, false},
        {nine, true},
        {"removeAttrs (" + nine + ") [ \"drvPath\" ] // { j = 1; }", false},
        {"builtins.listToAttrs (builtins.genList (i: { name = \"n${toString i}\"; value = i; }) 2001)", true},
    };
    std::map<std::string, std::string> want;
    {
        Session session;
        for (auto & [expression, _] : sets) want[expression] = attrsOf(session, expression, false);
    }
    Session session(EC_LATE_SETS);
    for (auto & [expression, isLate] : sets) check(attrsOf(session, expression, isLate) == want[expression], expression);
    auto set = valueOf(session, nine + " // { list = [ 1 ]; error = throw \"no\"; }").self;
    check(foundIn(session, set, "nobody has this") == EC_ABSENT && foundIn(session, set, "") == EC_ABSENT, "an absent name");
    check(foundIn(session, valueOf(session, "[ 1 ]").self, "a") == EC_NO_SET, "a list has no attributes");
    ec_attribute error, other;
    auto core = session.bridge->core;
    session.bridge->ask(core->attribute(core->self, set.id, text("error"), 0, 0, &error));
    check(core->attribute(core->self, error.value.id, text("a"), 0, 0, &other) != EC_OK, "an attribute of an error");
}

/// The evaluator reads a long value only if somebody needs it. A printer has to see a literal, and no thunk.
static void literals()
{
    Session session;
    auto core = session.bridge->core;
    std::string words(200, 'w');
    for (auto & [expression, isLiteral] : std::map<std::string, bool>{
             {"\"" + words + "\"", true},
             {"''\n  " + words + "\n''", true},
             {"https://example.org/" + words, true},
             {"\"" + words + "${\"x\"}\"", false},
             {"{ a = \"" + words + "\"; }", false},
             {"\"" + words + "\" + \"x\"", false},
         }) {
        auto id = valueOf(session, "rec { a = " + expression + "; }").attrs[0].value.id;
        ec_value value;
        check(core->values.look(core->self, id) == EC_LATE, fmt("%s: is late", expression));
        session.bridge->ask(core->values.force(core->self, id, EC_PEEK, 0, &value));
        check(isLiteral ? value.kind == EC_STRING && value.text.size >= words.size() : !value.kind, fmt("%s: is a literal", expression));
        check(core->values.look(core->self, id) == EC_LATE, fmt("%s: nobody has evaluated it", expression));
    }
    auto names = valueOf(session, "rec { a = 1 + 1; b = a; }");
    auto a = names.attrs[0].value.id, b = names.attrs[1].value.id;
    for (auto isThere : {false, true}) {
        ec_value value;
        check(core->values.look(core->self, b) == EC_LATE, "another name for a value is late");
        session.bridge->ask(core->values.force(core->self, b, EC_PEEK, 0, &value));
        check(isThere ? value.kind == EC_INT && value.number == 2 : !value.kind, "another name has a value when the first one has it");
        session.bridge->ask(core->values.force(core->self, a, 0, 0, &value));
    }
}

static std::pair<std::vector<uint64_t>, std::vector<ec_soon>> soonOf(const ec_value & list)
{
    std::vector<uint64_t> ids;
    std::vector<ec_soon> next;
    for (size_t i = 0; i < list.count; i++) {
        ids.push_back(list.items[i].id);
        next.push_back({list.items[i].id, 0, nullptr});
    }
    return {ids, next};
}

/// Nix evaluates `x` one time. A second pass for another error does not change this, also if `u` has a value later.
static void sameError()
{
    Session session;
    auto [ids, next] = soonOf(valueOf(session, R"(let work = i: builtins.foldl' (a: b: a + b) i (builtins.genList (x: x) 200);
        u = { w = 1; }; x = "${{ v = u; }}"; bad = text: builtins.deepSeq (builtins.genList work 2000) (throw text);
        in [ x (bad "one") u (bad "two") x ])"));
    auto core = session.bridge->core;
    std::vector<std::string> errors;
    for (auto id : ids) {
        ec_value out;
        auto failure = core->values.force(core->self, id, 0, 1, &out);
        errors.push_back(failure ? errorOf(session, failure) : "");
    }
    check(countsOf(session)["passes"] >= ids.size() + 2, "no second pass");
    check(errors[0].contains("«thunk»") && errors[4] == errors[0], fmt("the error is another one later: %s, %s", errors[0], errors[4]));
}

/// Nix tells which values come next (`soon`), and ignores the errors of `throw` and `assert` (EC_TRY). Another error ends the command.
/// Each answer has to be that of one thread that knows neither.
static void ignored()
{
    constexpr int count = 400;
    const std::vector<std::string> ends{
        "1 + { a = i; }", "abort \"stop ${toString i}\"", "{ }.missing", "let x = x; in x", "1 / (i - i)", "wrong", "({ a }: a) { }",
        "builtins.deepSeq [ (if work i == 0 then 1 else 1 + { }) (throw \"second\") ] 1",
        "[ (if work i == 0 then 1 else 1 + { }) (throw \"right\") ] == [ 1 2 ]",
        "builtins.seq (work (i * 9)) (if (builtins.tryEval (throw \"x\")).success then 1 else 1 + { })",
        "builtins.addErrorContext \"at ${toString i}\" (1 + { })", "builtins.foldl' (a: b: a + b) (work i) [ 1 2 { } ]",
    };
    auto programOf = [&](int round) {
        return R"(let
          work = i: builtins.foldl' (a: b: a + b) i (builtins.genList (x: x) 400);
          shared = throw "a shared value"; wrong = 1 + { };
          kinds = [
            (i: i) (i: { a = i; }) (i: "text ${toString i}") (i: throw "no ${toString i}") (i: assert work i == 0; i)
            (i: (builtins.tryEval (throw "x")).value) (i: builtins.addErrorContext "at ${toString i}" (throw "with context")) (i: shared)
            (i: [ i (throw "inside") ]) (i: builtins.deepSeq [ (if work i == 0 then 1 else throw "first") (1 + { }) ] 1)
            (i: [ (if work i == 0 then 1 else throw "left") (1 + { }) ] == [ 1 2 ])
            (i: if (builtins.tryEval (throw "y")).success then i else throw "after a caught one")
          ];
        in builtins.genList (i: if i == )" + fmt("%d then %s else ", 40 + round * 137 % (count - 60), ends[round % ends.size()])
            + fmt("builtins.seq (work i) (builtins.elemAt kinds (i - i / 12 * 12) i)) %d", count);
    };
    auto isOpen = [](const std::string & answer) {
        // The class comes first.
        return answer.starts_with(fmt("error %d ", EC_THROWN)) || answer.starts_with(fmt("error %d ", EC_ASSERTION));
    };
    int caught = 0, again = 0, different = 0, asked = 0;
    auto answersOf = [&](Session & session, int round, bool isNew) {
        std::vector<std::string> answers;
        auto core = session.bridge->core;
        auto [ids, next] = soonOf(valueOf(session, programOf(round)));
        if (isNew) core->soon(core->self, next.data(), next.size(), EC_NEED_SMALL, 1);
        for (auto id : ids) {
            ec_value out;
            auto failure = core->values.force(core->self, id, isNew ? EC_TRY : 0, 1, &out);
            auto isCaught = failure == EC_CAUGHT;
            caught += isCaught;
            auto answer = isCaught ? "caught"
                : failure          ? "error " + errorOf(session, failure)
                                   : fmt("%d %d %d %s", out.kind, out.kind == EC_INT ? out.number : 0, out.count, out.kind == EC_STRING ? view(out.text) : "");
            if (failure && !isCaught && isNew && isOpen(answer)) answer = "caught";
            answers.push_back(answer);
            if (answer.starts_with("error ") && !isOpen(answer)) break;
        }
        return answers;
    };
    constexpr int rounds = 48;
    for (int round = 0; round < rounds; round++) {
        auto threads = getEnv("BRIDGE_THREADS").value_or("8");
        setenv("BRIDGE_THREADS", "1", 1);
        std::vector<std::string> want, got;
        {
            Session session;
            want = answersOf(session, round, false);
        }
        setenv("BRIDGE_THREADS", threads.c_str(), 1);
        Session session;
        got = answersOf(session, round, true);
        asked += countsOf(session)["soon"];
        if (got.back().starts_with("error ") && std::stoi(got.back().substr(6)) >= EC_CAREFUL) {
            if (again++ < 3) std::cout << fmt("round %d starts again after %d values: %s\n", round, got.size() - 1, got.back());
            got.pop_back();
        } else if (got.size() != want.size()) {
            different++;
            std::cout << fmt("BAD: round %d ends after %d values, and with one thread after %d\n", round, got.size(), want.size());
        }
        for (size_t i = 0; i < std::min(got.size(), want.size()); i++) {
            if (got[i] == want[i] || got[i] == "caught" && isOpen(want[i])) continue;
            if (different++ < 5) std::cout << fmt("BAD: value %d in round %d\n  one thread: %s\n  now: %s\n", i, round, want[i], got[i]);
        }
    }
    // A helper perhaps knows the value with the line of `trace`, but Nix ignores the error of this value. The line must come, one time.
    Session session;
    auto [ids, next] = soonOf(valueOf(session, R"(let work = i: builtins.foldl' (a: b: a + b) i (builtins.genList (x: x) 2000);
        in builtins.genList (i: builtins.seq (work i) (if i != 399 then throw "no ${toString i}" else builtins.seq (builtins.tryEval (throw "x")) (builtins.trace { a = i; } (throw "last")))) 400)"));
    auto core = session.bridge->core;
    core->soon(core->self, next.data(), next.size(), EC_NEED_SMALL, 1);
    std::string last;
    Lines lines;
    auto usual = std::exchange(logger, &lines);
    for (auto id : ids) {
        ec_value out;
        auto failure = core->values.force(core->self, id, EC_TRY, 1, &out);
        last = failure == EC_CAUGHT ? "caught" : "error " + errorOf(session, failure);
    }
    logger = usual;
    check(last == "caught" && lines.all == std::vector<std::string>{"trace: { a = 399; }"},
        fmt("a line of `trace` with a set: %s, %d lines", last, lines.all.size()));
    check(!different, fmt("%d answers are different", different));
    check(caught > rounds * count / 5 && asked > 0, fmt("%d errors are caught, and the evaluator got %d values before their questions", caught, asked));
    check(again <= rounds / 6, fmt("%d of %d rounds have to start again", again, rounds));
    std::cout << fmt("%d rounds with %d values, %d errors are caught, %d rounds have to start again\n", rounds, count, caught, again);
}

/// The text of `json`, its contexts and the size of its largest part. Or the class and the message of the error.
static std::string jsonOf(Session & session, std::string_view expression, uint32_t flags)
{
    struct { std::string text, contexts, wrong; size_t most = 0; } to;
    auto core = session.bridge->core;
    auto value = valueOf(session, expression);
    auto failure = core->json(
        core->self, value.self.id, flags, 0, 0, &to,
        [](void * p, ec_text part) {
            auto & res = *static_cast<decltype(to) *>(p);
            res.text += view(part);
            res.most = std::max(res.most, part.size);
        },
        [](void * p, ec_text context) { static_cast<decltype(to) *>(p)->contexts += fmt(" %s", view(context)); },
        [](void * p, ec_text wrong) { static_cast<decltype(to) *>(p)->wrong = view(wrong); });
    if (!failure && !to.wrong.empty()) return fmt("%s and then %d bytes that are wrong", to.text, to.wrong.size());
    if (!failure) return fmt("%s%s %d", to.text.size() > 200 ? to.text.substr(0, 20) + "..." : to.text, to.contexts, to.most);
    check(to.text.empty() && to.contexts.empty(), "nothing before an error");
    if (failure == EC_NOT_MINE) return "not mine";
    ec_error error;
    core->values.error(core->self, failure, &error);
    return fmt("error %d %s", error.error_class, view(error.text));
}

static void json()
{
    Session session;
    auto folder = createTempDir();
    AutoDelete remove(folder);
    writeFile(folder / "file", "text");
    auto path = (folder / "file").string(), copy = std::string("${") + path + "}";
    auto inStore = valueOf(session, "\"" + copy + "\"");
    std::string stored(view(inStore.text)), context = stored.substr(stored.rfind('/') + 1);
    for (auto & [expression, want] : std::map<std::string, std::string>{
             {"{ b = [ 1 (-2) 1.5 true null \"a\\n\" ]; a = { }; }", "{\"a\":{},\"b\":[1,-2,1.5,true,null,\"a\\n\"]} 39"},
             {"{ outPath = 1 + 1; b = throw \"no\"; }", "2 1"},
             {"{ __toString = self: \"text ${self.a}\"; a = \"b\"; }", "\"text b\" 8"},
             {"[ " + path + " ]", fmt("[\"%s\"] %d", path, path.size() + 4)},
             {"[ \"" + copy + "\" ]", fmt("[\"%s\"] %s %d", stored, context, stored.size() + 4)},
             {"builtins.genList (i: \"0123456789abcdef\") 200000", fmt("[\"0123456789abcdef\",... %d", 1 << 20)},
             {"[ 1 \"ab\xff\" (builtins.trace \"after it\" \"\xff\") ]", "[1,\" and then 3 bytes that are wrong"},
             {"{ a = 1; \"\xff\" = 1; }", "{\"a\":1,\" and then 1 bytes that are wrong"},
             {"[ 1 (x: x) ]", fmt("error %d cannot convert a function to JSON", int(EC_TYPE))},
             {"[ (throw \"no\") ]", fmt("error %d no", int(EC_THROWN))},
         })
        /* The second question finds all values. */
        for (int i = 0; i < 2; i++) {
            auto got = filterANSIEscapes(jsonOf(session, expression, 0), true);
            check(got == want, fmt("%s: '%s' and not '%s'", expression, got, want));
        }
    auto got = jsonOf(session, "[ " + path + " ]", EC_JSON_COPY), want = fmt("[\"%s\"] %s %d", stored, context, stored.size() + 4);
    check(got == want, fmt("a copy: '%s' and not '%s'", got, want));
}

static void questions()
{
    placeOfThunk();
    attributes();
    literals();
    json();
    Session session;
    session.force("map (i: i) [ 1 2 3 ]");
    for (std::string expression : {"1 + 1", "throw \"x\"", "builtins.length (builtins.genList (i: { a = i; }) 1000)", "let", "abc"}) {
        const int count = std::stoi(getEnv("COUNT").value_or("20000"));
        auto want = session.result(expression);
        long before = residentMB();
        auto start = Clock::now();
        for (int i = 0; i < count; i++) check(session.result(expression) == want, "another answer");
        std::cout << fmt("%-60s %5.1f us and %5.1f KB for each question\n", expression, since(start) * 1000 / count, (residentMB() - before) * 1024.0 / count);
    }
}

static void memory()
{
    evalSettings.pureEval = true;
    Session session;
    auto tree = make_ref<MemorySourceAccessor>();
    tree->addFile(CanonPath("/flake.nix"), R"({ outputs = { self }: {
      a = import ./b.nix; b = builtins.readFile ./c; d = builtins.attrNames (builtins.readDir ./.); e = self.outPath;
      f = (derivation { name = "x"; system = "y"; builder = "z"; src = ./c; }).drvPath; g = import (self + "/b.nix"); h = import ./link.nix; }; })");
    tree->addFile(CanonPath("/b.nix"), "6 * 7");
    tree->addFile(CanonPath("/c"), "a text");
    using File = MemorySourceAccessor::File;
    tree->open(CanonPath("/link.nix"), File{File::Symlink{"b.nix"}});
    auto & state = *session.state;
    auto at = state.store->storeDir + "/" + std::string(32, 'a') + "-source";
    state.storeFS->mount(CanonPath(at), tree);
    state.allowPath(state.store->parseStorePath(at));
    auto outputs = [&](Value & flake) {
        auto self = state.buildBindings(1);
        self.alloc(state.s.outPath).mkString(at, {NixStringContextElem{NixStringContextElem::Opaque{state.store->parseStorePath(at)}}}, state.mem);
        auto vSelf = state.allocValue(), arg = state.allocValue(), v = state.allocValue();
        vSelf->mkAttrs(self);
        auto args = state.buildBindings(1);
        args.insert(state.symbols.create("self"), vSelf);
        arg->mkAttrs(args);
        state.forceAttrs(flake, noPos, "");
        state.callFunction(*flake.attrs()->get(state.symbols.create("outputs"))->value, *arg, *v, noPos);
        return session.json(*v);
    };
    Value ours, theirs;
    auto file = state.rootPath(CanonPath(at + "/flake.nix"));
    check(!pathExists(at), "a disk has the tree");
    check(session.bridge->file(file, ours), "the file is not for the evaluator");
    auto got = outputs(ours);
    state.evalFile(file, theirs);
    auto want = outputs(theirs);
    check(got == want, fmt("%s, but Nix gives %s", got, want));
    std::cout << got << "\n";
}

/// Each store path in the answers must be there, and the closure of each derivation.
static void changes()
{
    auto folder = std::filesystem::path(getEnv("TMPDIR").value_or("/tmp")) / fmt("changes-%d", getpid());
    auto log = folder / "src" / "log";
    createDirs(log.parent_path());
    writeFile(log, "a");
    writeFile(folder / "tree.nix", "[ \"${./src}\" \"${./src}\" ]");
    writeFile(folder / "flat.nix", "[ (builtins.path { path = ./src/log; recursive = false; }) ]");
    writeFile(folder / "filtered.nix", "[ (builtins.path { path = ./src; name = \"f\"; filter = p: t: baseNameOf p != \"x\"; }) ]");
    writeFile(
        folder / "many.nix",
        "builtins.genList (i: (derivation { name = \"d\"; system = \"s\"; builder = \"/b\";"
        " src = builtins.path { path = ./src; name = \"s${toString i}\"; }; }).drvPath) 500");
    Session session;
    session.bridge->grows = log.string();
    for (std::string name : {"tree.nix", "flat.nix", "filtered.nix", "many.nix"}) {
        auto paths = nlohmann::json::parse(session.file((folder / name).string()));
        for (std::string path : paths) {
            auto & store = *session.state->store;
            StorePathSet closure;
            store.computeFSClosure(store.parseStorePath(path), closure);
            check(closure.size() == (name == "many.nix" ? 2 : 1), fmt("%s of %s has %d paths", path, name, closure.size()));
        }
        if (name == "tree.nix") check(paths[0] == paths[1], "one source has two paths");
        std::cout << name << " " << paths.size() << "\n";
    }
    std::filesystem::remove_all(folder);
}

/// Nix opens a pipe one time for its error, and this ends the wait of the writer. A second open would wait for ever.
static void pipes()
{
    auto folder = std::filesystem::path(getEnv("TMPDIR").value_or("/tmp")) / fmt("pipes-%d", getpid());
    createDirs(folder);
    auto pipe = folder / "pipe";
    if (mkfifo(pipe.c_str(), 0600)) throw SysError("no pipe");
    int number = 0;
    for (std::string read : {"builtins.readFile ./pipe", "builtins.hashFile \"sha256\" ./pipe", "import ./pipe", "builtins.path { path = ./pipe; recursive = false; }"}) {
        auto file = folder / fmt("%d.nix", number++);
        // Each number is work for a helper, so the first evaluation is not in the order of Nix.
        writeFile(file, fmt("let xs = map (i: builtins.foldl' (a: b: a + b) i (builtins.genList (x: x) 1000)) (builtins.genList (i: i) 1000); in builtins.deepSeq xs (%s)", read));
        Session session;
        std::thread writer([&] { close(open(pipe.c_str(), O_WRONLY)); });
        std::string got = "no error";
        try {
            session.file(file.string());
        } catch (Error & e) {
            got = e.info().msg.str();
        }
        writer.join();
        check(got.find("is not a regular file") != std::string::npos, fmt("%s: %s", read, got));
        size_t reads = session.bridge->counts["read"];
        check(reads == 2, fmt("%s: Nix reads %d files, and not the program and the pipe", read, reads));
        std::cout << read << "\n";
    }
    std::filesystem::remove_all(folder);
}

/// `x` needs the .drv files of two derivations, and `y` only the one that the store has.
static void unwritten()
{
    auto tree = make_ref<MemorySourceAccessor>();
    std::string d = "i: derivation { name = \"d${toString i}\"; system = \"s\"; builder = \"/b\"; }";
    std::string needs = "is: (derivation { name = \"x\"; system = \"s\"; builder = \"/b\"; a = map (i: (import ./d.nix i).drvPath) is; }).drvPath";
    tree->addFile(CanonPath("/d.nix"), std::move(d));
    tree->addFile(CanonPath("/needs.nix"), std::move(needs));
    tree->addFile(CanonPath("/first.nix"), "(import ./d.nix 5).drvPath");
    tree->addFile(CanonPath("/x.nix"), "import ./needs.nix [ 5 3 ]");
    tree->addFile(CanonPath("/y.nix"), "import ./needs.nix [ 5 ]");
    auto folder = [&](EvalState & state) {
        auto at = state.store->storeDir + "/" + std::string(32, 'b') + "-source";
        state.storeFS->mount(CanonPath(at), tree);
        state.allowPath(state.store->parseStorePath(at));
        return at;
    };
    auto byNix = [&](const std::string & name) {
        EvalState state(LookupPath{}, openStore(), fetchSettings, evalSettings);
        Value v;
        state.evalFile(state.rootPath(CanonPath(folder(state) + "/" + name)), v);
        NixStringContext context;
        return std::string(state.forceString(v, context, noPos, ""));
    };
    auto tried = [](auto && run) {
        try {
            return run();
        } catch (Error & e) {
            return e.info().msg.str();
        }
    };
    evalSettings.pureEval = true;
    byNix("first.nix");
    settings.readOnlyMode = true;
    Session session;
    auto at = folder(*session.state);
    for (std::string name : {"x.nix", "y.nix"}) {
        auto got = tried([&] { return session.file(at + "/" + name); }), want = tried([&] { return byNix(name); });
        check(got.find(want) != got.npos, fmt("%s gives %s, but Nix %s", name, got, want));
        std::cout << got << "\n";
    }
}

static void processor()
{
    EvalState state(LookupPath{}, openStore(), fetchSettings, evalSettings);
    std::string why;
    std::cout << (Bridge(state).open(why) ? "good" : why) << "\n";
}

static void starts()
{
    Session session;
    EvalState other(LookupPath{}, openStore(), fetchSettings, evalSettings);
    std::string why;
    auto start = Clock::now();
    check(!Bridge(other).open(why), "a second evaluator starts");
    check(since(start) < 1000, "the second start waits");
    std::cout << "a second evaluator: " << why << "\n";
    session.bridge.reset();

    ec_host host{.version = EC_VERSION + 1, .size = sizeof(ec_host)};
    ec_options options{.version = EC_VERSION, .size = sizeof(ec_options)};
    char reason[256] = "";
    check(!eval_core_open(&host, &options, reason, sizeof reason), "it takes a host with another version");
    std::cout << "another version: " << reason << "\n";
    host = {.version = EC_VERSION, .size = sizeof(ec_host)};
    options.size--;
    check(!eval_core_open(&host, &options, reason, sizeof reason), "it takes options with another size");
    std::cout << "another size: " << reason << "\n";
    Session last;
    check(last.result("1") == "", "no evaluator starts after these errors");
}

/* ---- nix-instantiate --eval ---- */

struct Request
{
    Strings files, attrPaths;
    bool readsStdin = false, parses = false, strict = false, hasPlaces = true, writes = false;
    enum { Plain, Raw, XML, JSON } format = Plain;
};

/// The printer of Nix does not know which values the evaluator has. So Nix gets them before.
static void lookInside(Bridge & bridge, Value & v, std::set<const void *> & seen)
{
    bridge.look(v);
    if (v.type() == nAttrs && seen.insert(v.attrs()).second)
        for (auto & a : *v.attrs()) lookInside(bridge, *a.value, seen);
    else if (v.type() == nList && seen.insert(&v).second)
        for (auto item : v.listView()) lookInside(bridge, *item, seen);
}

static void print(EvalState & state, Bridge * bridge, const Request & request, const Bindings & autoArgs, Value & root)
{
    for (auto & path : request.attrPaths) {
        auto & v = *findAlongAttrPath(state, path, autoArgs, root).first;
        state.forceValue(v, v.determinePos(noPos));
        Value result;
        if (autoArgs.empty()) result = v;
        else state.autoCallFunction(autoArgs, v, result);
        NixStringContext context;
        switch (request.format) {
        case Request::Raw: std::cout << *state.coerceToString(noPos, result, context, "while generating the nix-instantiate output"); break;
        case Request::XML: printValueAsXML(state, request.strict, request.hasPlaces, result, std::cout, context, noPos); break;
        case Request::JSON: printValueAsJSON(state, request.strict, result, v.determinePos(noPos), std::cout, context); std::cout << std::endl; break;
        case Request::Plain:
            std::set<const void *> seen;
            if (request.strict) state.forceValueDeep(result);
            else if (bridge) lookInside(*bridge, result, seen);
            seen.clear();
            printAmbiguous(state, result, std::cout, &seen, &context);
            std::cout << std::endl;
        }
    }
}

static void evaluateFile(EvalState & state, Bridge * bridge, const SourcePath & path, Value & v)
{
    try {
        if (!bridge || !bridge->file(path, v)) state.evalFile(path, v);
    } catch (Error & e) {
        // nix-instantiate evaluates its files without this trace of an import.
        auto & traces = e.unsafeInfo().traces;
        if (!traces.empty() && filterANSIEscapes(traces.front().hint.str(), true) == fmt("while evaluating the file '%s':", path.to_string())) {
            traces.pop_front();
            e.recalcWhat();
        }
        throw;
    }
}

static void evaluate(Strings args)
{
    struct Args : LegacyArgs, MixEvalArgs { using LegacyArgs::LegacyArgs; };
    Request request;
    Args parser("nix-instantiate", [&](Strings::iterator & arg, const Strings::iterator & end) {
        if (*arg == "-") request.readsStdin = true;
        else if (*arg == "--eval") ;
        else if (*arg == "--read-write-mode") request.writes = true;
        else if (*arg == "--parse") request.parses = true;
        else if (*arg == "-A" || *arg == "--attr") request.attrPaths.push_back(getArg(*arg, arg, end));
        else if (*arg == "--raw") request.format = Request::Raw;
        else if (*arg == "--xml") request.format = Request::XML;
        else if (*arg == "--json") request.format = Request::JSON;
        else if (*arg == "--no-location") request.hasPlaces = false;
        else if (*arg == "--strict") request.strict = true;
        else if (arg->starts_with("-")) return false;
        else request.files.push_back(*arg);
        return true;
    });
    parser.parseCmdline(args);
    if (!request.writes) settings.readOnlyMode = true;
    if (request.attrPaths.empty()) request.attrPaths = {""};
    auto state = std::make_shared<EvalState>(parser.lookupPath, openStore(), fetchSettings, evalSettings);
    if (request.parses) {
        auto e = request.readsStdin ? state->parseStdin() : state->parseExprFromFile(lookupFileArg(*state, request.files.front()));
        e->show(state->symbols, std::cout);
        std::cout << "\n";
        return;
    }
    auto & autoArgs = *parser.getAutoArgs(*state);
    std::optional<Bridge> bridge;
    auto kind = getEnv("HOST_CORE").value_or("");
    if (std::string why; kind != "off" && !bridge.emplace(*state).open(why, kind == "order" ? EC_IN_ORDER : 0)) throw Error("there is no evaluator: %s", why);
    auto theBridge = bridge ? &*bridge : nullptr;
    for (auto & file : request.files) {
        auto path = resolveExprPath(lookupFileArg(*state, file));
        Value root;
        evaluateFile(*state, theBridge, path, root);
        print(*state, theBridge, request, autoArgs, root);
    }
}

int main(int argc, char ** argv)
{
    Strings args(argv + 1, argv + argc);
    if (args.empty()) return 2;
    auto mode = args.front();
    args.pop_front();
    int status = handleExceptions("nix-instantiate", [&] {
        initNix();
        initGC();
        flakeSettings.configureEvalSettings(evalSettings);
        if (mode == "eval") {
            beginsAgain = true;
            evaluate(args);
        } else if (mode == "again") again(args.front());
        else if (mode == "stop") stop(args.empty() ? "" : args.front());
        else if (mode == "dead")
            dead(300000000, true, "builtins.foldl' (a: b: a + b.i) 0 (builtins.genList (i: { inherit i; j = [ i i i i i i i i ]; }) 20000000)");
        else if (mode == "full-tables")
            dead(1500000000, false, "(builtins.foldl' (a: i: { s = a.s // { \"k${toString i}\" = i; }; n = a.n + builtins.length (builtins.attrValues a.s); before = a; })"
                 " { s = { }; n = 0; } (builtins.genList (i: i) 25000)).n");
        else if (mode == "full-native")
            dead(400000000, false, "builtins.length (builtins.attrNames (builtins.listToAttrs"
                 " (builtins.genList (i: { name = \"n${toString i}\"; value = i; }) 3000000)))");
        else if (mode == "collections" || mode == "numbers" || mode == "answers") collections(mode);
        else if (mode == "away") away();
        else if (mode == "fork") children(args.front());
        else if (mode == "ends") ends(args.front());
        else if (mode == "questions") questions();
        else if (mode == "after-error") afterError(), sameError();
        else if (mode == "abort") abortInside("BRIDGE_ABORTS", args.front(), args.back());
        else if (mode == "late") abortInside("BRIDGE_IS_LATE", args.front(), args.back());
        else if (mode == "session") session(args.front(), std::stoi(args.back()));
        else if (mode == "ignored") ignored();
        else if (mode == "small") small(500000000);
        else if (mode == "short-memory") shortMemory();
        else if (mode == "memory") memory();
        else if (mode == "unwritten") unwritten();
        else if (mode == "changes") changes();
        else if (mode == "pipes") pipes();
        else if (mode == "open") starts();
        else if (mode == "processor") processor();
        else throw UsageError("unknown mode '%s'", mode);
    });
    return status ? status : problems != 0;
}
