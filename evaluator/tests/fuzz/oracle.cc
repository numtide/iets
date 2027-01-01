// oracle FILE GROUP SECONDS    evaluates the programs of FILE with the libraries of Nix
//
// The programs end with a zero byte, and the first byte of each one is the format: s = --strict, l = without it, j = --json,
// x = --xml, n and y = the last two without --strict. GROUP programs share one evaluator, in a process of their own.
//
// Standard output has a record for each program: a line "= N" for a value or "! N CLASS LENGTH" for an error, then the value,
// or the message (LENGTH bytes) and the report with all traces. A record ends with a zero byte. Standard error has the
// lines of the evaluation, and it gets a zero byte after each program, too.

#include "nix/expr/eval.hh"
#include "nix/expr/eval-gc.hh"
#include "nix/expr/eval-settings.hh"
#include "nix/expr/print-ambiguous.hh"
#include "nix/expr/value-to-json.hh"
#include "nix/expr/value-to-xml.hh"
#include "nix/fetchers/fetch-settings.hh"
#include "nix/flake/settings.hh"
#include "nix/store/globals.hh"
#include "nix/store/store-open.hh"
#include "nix/util/logging.hh"
#include "nix/util/terminal.hh"

#include <fstream>
#include <iostream>
#include <sstream>
#include <sys/resource.h>
#include <sys/wait.h>
#include <unistd.h>

using namespace nix;

struct Programs
{
    std::vector<std::string> texts;
    std::shared_ptr<EvalState> state;
    SourcePath here;
};

static const char * className(const std::exception & e)
{
#define CASE(type, name) \
    if (dynamic_cast<const type *>(&e)) \
        return name;
    CASE(ThrownError, "Throw")
    CASE(AssertionError, "Assert")
    CASE(Abort, "Abort")
    CASE(TypeError, "Type")
    CASE(UndefinedVarError, "Undefined")
    CASE(MissingArgumentError, "MissingArg")
    CASE(InfiniteRecursionError, "Recursion")
    CASE(StackOverflowError, "Recursion")
    CASE(ParseError, "Syntax")
    CASE(InvalidPathError, "InvalidPath")
    CASE(EvalBaseError, "Eval")
#undef CASE
    return "Plain";
}

static void evaluate(Programs & programs, const std::string & program, std::ostream & out)
{
    EvalState & state = *programs.state;
    Value v;
    NixStringContext context;
    char format = program[0];
    state.eval(state.parseExprFromString(program.substr(1), programs.here), v);
    state.forceValue(v, v.determinePos(noPos));
    if (format == 'x' || format == 'y')
        printValueAsXML(state, format == 'x', false, v, out, context, noPos);
    else if (format == 'j' || format == 'n')
        printValueAsJSON(state, format == 'j', v, v.determinePos(noPos), out, context);
    else {
        if (format == 's')
            state.forceValueDeep(v);
        std::set<const void *> seen;
        printAmbiguous(state, v, out, &seen, &context);
    }
}

// Whether the next program can use the same evaluator. Ours starts again after a file with an error, and only the order of the
// names in a set can show this. So both start again then.
static bool answer(Programs & programs, size_t number)
{
    std::string kind;
    std::ostringstream out;
    try {
        evaluate(programs, programs.texts[number], out);
        std::cout << "= " << number << "\n" << out.str();
    } catch (BaseError & e) {
        auto message = filterANSIEscapes(e.info().msg.str(), true);
        kind = className(e);
        std::ostringstream report;
        showErrorInfo(report, e.info(), true);
        std::cout << "! " << number << " " << kind << " " << message.size() << "\n"
                  << message << filterANSIEscapes(report.str(), true);
    } catch (std::bad_alloc &) {
        std::cout << "? " << number << " slow";
    } catch (std::exception & e) {
        std::string message = e.what();
        std::cout << "! " << number << " Eval " << message.size() << "\n" << message;
    }
    std::cout << '\0' << std::flush;
    std::cerr << '\0' << std::flush;
    return kind != "Syntax" && kind != "Undefined";
}

static void limit(int resource, rlim_t value)
{
    rlimit both{value, value};
    setrlimit(resource, &both);
}

// The exit code of a child that wants no more programs.
constexpr int LAST = 3;

// The programs that a child did not reach go to the next one.
static size_t runGroup(Programs & programs, size_t start, size_t end, int seconds)
{
    int pipes[2];
    if (pipe(pipes))
        throw SysError("pipe");
    pid_t pid = fork();
    if (pid == 0) {
        limit(RLIMIT_CPU, seconds);
        limit(RLIMIT_DATA, 200ul << 30);
        for (size_t i = start; i < end; i++) {
            bool isKept = answer(programs, i);
            if (write(pipes[1], "x", 1) != 1)
                _exit(1);
            if (!isKept)
                _exit(LAST);
        }
        _exit(0);
    }
    close(pipes[1]);
    size_t done = start;
    char bytes[64];
    for (ssize_t n; (n = read(pipes[0], bytes, sizeof bytes)) > 0;)
        done += n;
    close(pipes[0]);
    int status;
    waitpid(pid, &status, 0);
    if (done < end && !(WIFEXITED(status) && WEXITSTATUS(status) == LAST)) {
        int signal = WIFSIGNALED(status) ? WTERMSIG(status) : 0;
        std::cout << "? " << done << " " << (signal == SIGKILL || signal == SIGXCPU ? "slow" : "crash") << '\0' << std::flush;
        std::cerr << '\0' << std::flush;
        done++;
    }
    return done;
}

int main(int argc, char ** argv)
{
    if (argc != 4) {
        std::cerr << "usage: oracle FILE GROUP SECONDS\n";
        return 2;
    }
    initLibStore(false);
    initGC();
    settings.readOnlyMode = true;
    // Without this, an error has no lines about the calls of functions.
    loggerSettings.showTrace = true;
    experimentalFeatureSettings.set("experimental-features", "flakes");

    fetchers::Settings fetchSettings;
    EvalSettings evalSettings{settings.readOnlyMode};
    evalSettings.enableImportFromDerivation = false;
    evalSettings.nixPath = Strings{};
    const char * depth = getenv("DEPTH");
    evalSettings.maxCallDepth = depth ? std::stoul(depth) : 1000;
    flake::Settings flakeSettings;
    flakeSettings.configureEvalSettings(evalSettings);
    auto store = openStore("dummy://");
    auto state = std::allocate_shared<EvalState>(
        traceable_allocator<EvalState>(), LookupPath{}, store, fetchSettings, evalSettings, nullptr);
    Programs programs{{}, state, state->rootPath(std::filesystem::current_path().string())};

    std::ifstream file(argv[1], std::ios::binary);
    for (std::string text; std::getline(file, text, '\0');)
        programs.texts.push_back(text);
    size_t group = std::stoul(argv[2]);
    int seconds = std::stoi(argv[3]);
    for (size_t at = 0; at < programs.texts.size();)
        at = runGroup(programs, at, std::min(programs.texts.size(), (at / group + 1) * group), seconds);
}
