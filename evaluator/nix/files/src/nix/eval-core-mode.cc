#include "eval-core-mode.hh"

#include "nix/expr/eval-core.hh"

#if NIX_USE_EVAL_CORE

#  include "nix/cmd/legacy.hh"
#  include "nix/main/loggers.hh"
#  include "nix/main/shared.hh"
#  include "nix/util/current-process.hh"
#  include "nix/util/environment-variables.hh"
#  include "nix/util/file-descriptor.hh"
#  include "nix/util/file-system.hh"
#  include "nix/util/logging.hh"
#  include "nix/util/strings.hh"

#  include <iostream>
#  include <unordered_set>

#  include <fcntl.h>
#  include <sys/mman.h>
#  include <unistd.h>
#  ifdef __APPLE__
#    include <crt_externs.h>
#    include <sys/sysctl.h>
#  endif

namespace nix {

namespace {

/** From this program to the same program after it began again: the mode, and a file with `Seen::output` and `Seen::messages`. */
constexpr std::string_view modeVariable = "_NIX_EVAL_CORE_MODE";

/**
 * The text on the standard output, as its size and a hash that does not depend on the parts in which it came. Only the main
 * thread writes there.
 */
class Output
{
    uint64_t hash = 0;
    std::array<char, 4096> rest;
    size_t restSize = 0;

    static uint64_t mix(uint64_t hash, std::string_view block)
    {
        return (std::rotl(hash, 23) ^ std::hash<std::string_view>{}(block)) * 0x9E3779B97F4A7C15;
    }

public:
    struct Mark
    {
        uint64_t size, hash;
        bool operator==(const Mark &) const = default;
    };

    uint64_t size = 0;

    /** Nix prints a value one character after the other. */
    void add(char c)
    {
        size++;
        rest[restSize++] = c;
        if (restSize == rest.size()) {
            hash = mix(hash, {rest.data(), rest.size()});
            restSize = 0;
        }
    }

    void add(std::string_view text)
    {
        for (; !text.empty() && (restSize || text.size() < rest.size()); text.remove_prefix(1))
            add(text.front());
        for (; text.size() >= rest.size(); text.remove_prefix(rest.size())) {
            size += rest.size();
            hash = mix(hash, text.substr(0, rest.size()));
        }
        if (!text.empty())
            add(text);
    }

    Mark mark() const
    {
        return {.size = size, .hash = mix(hash, {rest.data(), restSize})};
    }
};

/** What the user has seen of this program. */
struct Seen
{
    using Message = std::size_t;

    std::vector<Message> messages;
    /** Messages from before the program began again. Each one appears here until the program shows it again. */
    std::unordered_multiset<Message> before;
    Output output;
    /** The output from before the program began again. */
    Output::Mark outputBefore = {};
    /** A question. This cannot happen a second time. */
    std::atomic<bool> isMore = false;

    bool isOutputNew() const
    {
        return output.size >= outputBefore.size;
    }

    /** @return the part of the next output that the user has not seen. */
    std::string_view newPart(std::string_view text)
    {
        auto old = text.substr(0, outputBefore.size - std::min(output.size, outputBefore.size));
        if (old.empty()) {
            output.add(text);
            return text;
        }
        output.add(old);
        if (output.size == outputBefore.size && output.mark() != outputBefore)
            endWithOtherOutput();
        text.remove_prefix(old.size());
        output.add(text);
        return text;
    }

    Output::Mark shownOutput() const
    {
        return isOutputNew() ? output.mark() : outputBefore;
    }

    /** An exception in a function of a stream does not reach its caller. */
    [[noreturn]] static void endWithOtherOutput()
    {
        writeToStderr(
            "error: this evaluation had to begin again, and its output is not the same as before\n"
            "Set the environment variable 'NIX_EVAL_CORE=off' to evaluate without the evaluator core.\n");
        _exit(1);
    }

    /** @return whether this message is on the terminal already. */
    bool isRepeated(std::string_view text)
    {
        std::lock_guard lock(mutex);
        auto message = std::hash<std::string_view>{}(text);
        if (auto i = before.find(message); i != before.end()) {
            before.erase(i);
            return true;
        }
        messages.push_back(message);
        return false;
    }

private:
    std::mutex mutex;
};

/** A raw pointer, as `logger`: the last messages come at the very end. */
Seen & seen = *new Seen;

/**
 * Hides messages that the user has seen.
 */
class NewMessages final : public Logger
{
    const std::unique_ptr<Logger> to;

public:
    NewMessages(std::unique_ptr<Logger> to)
        : to(std::move(to))
    {
    }

    void stop() override
    {
        to->stop();
    }

    void pause() override
    {
        to->pause();
    }

    void resume() override
    {
        to->resume();
    }

    bool isVerbose() override
    {
        return to->isVerbose();
    }

    void log(Verbosity lvl, std::string_view s) noexcept override
    {
        if (lvl > verbosity || !seen.isRepeated(s))
            to->log(lvl, s);
    }

    void logEI(const ErrorInfo & ei) noexcept override
    {
        if (ei.level > verbosity || !seen.isRepeated(ei.msg.str()))
            to->logEI(ei);
    }

    void warn(const std::string & msg) noexcept override
    {
        if (lvlWarn > verbosity || !seen.isRepeated(msg))
            to->warn(msg);
    }

    void startActivity(
        ActivityId act,
        Verbosity lvl,
        ActivityType type,
        const std::string & s,
        std::span<const Field> fields,
        ActivityId parent) noexcept override
    {
        auto isHidden = !s.empty() && lvl <= verbosity && seen.isRepeated(s);
        to->startActivity(act, lvl, type, isHidden ? "" : s, fields, parent);
    }

    void stopActivity(ActivityId act) noexcept override
    {
        to->stopActivity(act);
    }

    void result(ActivityId act, ResultType type, std::span<const Field> fields) noexcept override
    {
        to->result(act, type, fields);
    }

    void result(ActivityId act, ResultType type, const nlohmann::json & json) noexcept override
    {
        to->result(act, type, json);
    }

    void writeToStdout(std::string_view s) override
    {
        auto line = std::string(s) + '\n';
        auto part = seen.newPart(line);
        if (part.size() == line.size())
            to->writeToStdout(s);
        else if (!part.empty())
            to->writeToStdout(part.substr(0, part.size() - 1));
    }

    std::optional<char> ask(std::string_view s) override
    {
        auto answer = to->ask(s);
        if (answer)
            seen.isMore = true;
        return answer;
    }

    void setPrintBuildLogs(bool printBuildLogs) override
    {
        to->setPrintBuildLogs(printBuildLogs);
    }
};

/**
 * Hides output that the user has seen. It has no buffer, so the output appears at the same time as without it.
 */
class NewOutput final : public std::streambuf
{
    std::streambuf * const original = std::cout.rdbuf(this);

    int_type overflow(int_type c) override
    {
        if (traits_type::eq_int_type(c, traits_type::eof()))
            return traits_type::not_eof(c);
        auto character = traits_type::to_char_type(c);
        if (seen.isOutputNew()) [[likely]] {
            seen.output.add(character);
            return original->sputc(character);
        }
        return seen.newPart({&character, 1}).empty() ? c : original->sputc(character);
    }

    std::streamsize xsputn(const char * data, std::streamsize size) override
    {
        if (size == 1)
            return traits_type::eq_int_type(overflow(traits_type::to_int_type(*data)), traits_type::eof()) ? 0 : 1;
        auto part = seen.newPart({data, size_t(size)});
        /* If the disk has no room for all of it, macOS writes nothing. So a part is as large as those of the C library. */
#  ifdef __APPLE__
        constexpr size_t most = 4096;
#  else
        constexpr size_t most = std::numeric_limits<std::streamsize>::max();
#  endif
        for (std::streamsize written; !part.empty(); part.remove_prefix(written))
            if (written = original->sputn(part.data(), std::min(part.size(), most)); written <= 0)
                break;
        return size - part.size();
    }

    int sync() override
    {
        return original->pubsync();
    }
};

/**
 * How this process began. Later, Nix changes the variables, and there can be too many open files to read this.
 */
struct Start
{
    std::string program;
    std::vector<std::string> args, env;

    /** @throws Error if the system does not tell it. */
    static Start read();
};

#  ifdef __APPLE__

Start Start::read()
{
    std::error_code noProgram;
    auto program = std::filesystem::canonical(getSelfExe().value_or(""), noProgram);
    int name[] = {CTL_KERN, KERN_PROCARGS2, getpid()};
    size_t size = 0;
    if (noProgram || sysctl(name, 3, nullptr, &size, nullptr, 0) != 0)
        throw Error("the arguments of this process are not known");
    std::string text(size, '\0');
    if (sysctl(name, 3, text.data(), &size, nullptr, 0) != 0)
        throw Error("the arguments of this process are not known");
    text.resize(size);

    /* The number of arguments, the path of the program, zeros, the arguments, the variables, and an empty string. */
    int count = 0;
    std::memcpy(&count, text.data(), std::min(size, sizeof(count)));
    auto at = text.find_first_not_of('\0', std::min(text.find('\0', sizeof(count)), size));
    Start start{.program = program};
    /* Empty arguments at the start look as the zeros before them. */
    for (auto arg = *_NSGetArgv(); *arg && !**arg; arg++)
        start.args.emplace_back();
    while (at < size) {
        auto end = std::min(text.find('\0', at), size);
        auto isArgument = start.args.size() < size_t(count);
        if (end == at && !isArgument)
            break;
        (isArgument ? start.args : start.env).push_back(text.substr(at, end - at));
        at = end + 1;
    }
    if (count <= 0 || start.args.size() != size_t(count))
        throw Error("the arguments of this process are not known");
    return start;
}

#  else

Start Start::read()
{
    auto strings = [](const std::filesystem::path & file) {
        using namespace std::string_literals;
        auto text = readFile(file);
        if (text.ends_with('\0'))
            text.pop_back();
        return splitString<std::vector<std::string>>(text, "\0"s);
    };
    return {
        .program = "/proc/self/exe",
        .args = strings("/proc/self/cmdline"),
        .env = strings("/proc/self/environ"),
    };
}

#  endif

/**
 * Input that a second process cannot read again, and output that it would write twice.
 */
bool isUsedUp(const std::string & arg)
{
    return arg == "-" || arg == "--write-to" || arg.ends_with("stdin") || arg.starts_with("/dev/")
           || arg.starts_with("/proc/self/");
}

struct Restart final : EvalCore::Restart
{
    const Start start = Start::read();

    bool isPossible() override
    {
        return !seen.isMore;
    }

    void begin(EvalCore::Mode next, const std::string & why) override;
};

/**
 * A file for the next program, in memory: `TMPDIR` can be a folder that does not exist. macOS has no such file that
 * `read` can read. If the system does not give one, the user sees the messages two times, and after some output the
 * program cannot begin again.
 */
AutoCloseFD fileWithSeen()
{
#  ifdef __APPLE__
    char name[] = "/tmp/nix-seen-XXXXXX";
    AutoCloseFD file{mkstemp(name)};
    if (file)
        unlink(name);
#  else
    AutoCloseFD file{memfd_create("nix-seen", 0)};
#  endif
    auto output = seen.shownOutput();
    std::string_view messages{
        reinterpret_cast<const char *>(seen.messages.data()), seen.messages.size() * sizeof(Seen::Message)};
    try {
        if (file) {
            writeFull(file.get(), {reinterpret_cast<const char *>(&output), sizeof(output)});
            writeFull(file.get(), messages);
        }
        return file && lseek(file.get(), 0, SEEK_SET) == 0 ? std::move(file) : AutoCloseFD{};
    } catch (SysError &) {
        return {};
    }
}

void Restart::begin(EvalCore::Mode next, const std::string & why)
{
    if (!isPossible())
        return;

    RunPager::endNow();
    std::cout.flush();
    auto file = fileWithSeen();
    if (!file && seen.shownOutput().size)
        return;
    auto prefix = fmt("%s=", modeVariable);
    std::vector<std::string> newEnv;
    for (auto & entry : start.env)
        if (!entry.starts_with(prefix))
            newEnv.push_back(entry);
    newEnv.push_back(fmt("%s%s %d", prefix, next == EvalCore::Mode::Off ? "off" : "in-order", file.get()));

    debug("beginning again, because the evaluator core cannot go on: %s", why);
    logger->stop();
    restoreProcessContext();
    execve(
        start.program.c_str(),
        stringsToCharPtrs({start.args.begin(), start.args.end()}).data(),
        stringsToCharPtrs({newEnv.begin(), newEnv.end()}).data());
}

std::optional<EvalCore::Mode> modeFromBefore;

/**
 * @return the mode for this program if `begin` has started it.
 */
std::optional<EvalCore::Mode> takeModeFromBefore()
{
    auto words = tokenizeString<std::vector<std::string>>(getEnv(std::string(modeVariable)).value_or(""));
    /* Not for the programs that this one starts. */
    unsetEnv(modeVariable.data());
    auto number = words.size() == 2 ? string2Int<int>(words[1]) : std::nullopt;
    if (!number)
        return std::nullopt;
    auto mode = words[0] == "off" ? EvalCore::Mode::Off : EvalCore::Mode::InOrder;
    if (*number == INVALID_DESCRIPTOR)
        return mode;
    if (*number <= STDERR_FILENO || fcntl(*number, F_GETFD) == -1)
        return std::nullopt;

    AutoCloseFD file{*number};
    auto text = readFile(file.get());
    if (text.size() < sizeof(seen.outputBefore))
        return std::nullopt;
    std::memcpy(&seen.outputBefore, text.data(), sizeof(seen.outputBefore));
    auto messages = std::string_view(text).substr(sizeof(seen.outputBefore));
    seen.messages.resize(messages.size() / sizeof(Seen::Message));
    std::memcpy(seen.messages.data(), messages.data(), seen.messages.size() * sizeof(Seen::Message));
    seen.before.insert(seen.messages.begin(), seen.messages.end());
    return mode;
}

} // namespace

void allowParallelEvalCore(std::string_view programName, const Strings & args)
{
    static const std::set<std::string_view> evaluators{
        "nix-build", "nix-env", "nix-instantiate", "nix-prefetch-url", "nix-shell"};
    /* A program with another name is `nix`: see `mainWrapped`. */
    auto isNix = !RegisterLegacyCommand::commands().contains(std::string(programName));
    EvalCore::configure(EvalCore::Mode::InOrder, nullptr);
    if ((!isNix && !evaluators.contains(programName)) || std::ranges::any_of(args, isUsedUp))
        return;
    std::unique_ptr<Restart> restart;
    try {
        restart = std::make_unique<Restart>();
    } catch (Error &) {
        /* For example, there is no `/proc`. */
        return;
    }
    new NewOutput;
    wrapLogger([](std::unique_ptr<Logger> to) { return std::make_unique<NewMessages>(std::move(to)); });
    modeFromBefore = takeModeFromBefore();
    if (seen.outputBefore.size)
        std::atexit([] {
            if (!seen.isOutputNew())
                Seen::endWithOtherOutput();
        });
    EvalCore::configure(modeFromBefore.value_or(EvalCore::Mode::Parallel), std::move(restart));
}

void forbidParallelEvalCore()
{
    EvalCore::configure(modeFromBefore.value_or(EvalCore::Mode::InOrder), nullptr);
}

} // namespace nix

#else

void nix::allowParallelEvalCore(std::string_view, const Strings &) {}

void nix::forbidParallelEvalCore() {}

#endif
