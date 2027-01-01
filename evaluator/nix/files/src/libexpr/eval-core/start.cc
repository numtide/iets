#include "start.hh"

#include "nix/expr/eval-profiler-settings.hh"
#include "nix/expr/eval-settings.hh"
#include "nix/util/config-global.hh"
#include "nix/util/environment-variables.hh"
#include "nix/util/file-system.hh"
#include "nix/util/logging.hh"

#ifdef __linux__
#  include "nix/util/cgroup.hh"
#endif

#ifdef __APPLE__
#  include <libproc.h>
#  include <mach/mach.h>
#  include <sys/sysctl.h>
#  include <unistd.h>
#endif

#include <fcntl.h>
#include <sys/resource.h>

namespace nix {

static EvalCore::Mode currentMode = EvalCore::Mode::InOrder;
static std::unique_ptr<EvalCore::Restart> currentRestart;
static bool isConfigured = false;

EvalCore::Restart::~Restart() = default;

void EvalCore::configure(Mode mode, std::unique_ptr<Restart> restart)
{
    currentMode = mode;
    currentRestart = std::move(restart);
    isConfigured = true;
}

} // namespace nix

namespace nix::eval_core {

EvalCore::Mode mode()
{
    return currentMode;
}

EvalCore::Restart * restart()
{
    return currentRestart.get();
}

#ifdef __APPLE__
constexpr std::string_view defaultCaseHack = "true";
#else
constexpr std::string_view defaultCaseHack = "false";
#endif

bool isLibrary()
{
    return !isConfigured;
}

/** Such a limit counts addresses, and the core has many of them that it never uses. */
static bool hasAddressLimit()
{
    auto isLimited = [](auto what) {
        rlimit limit;
        return getrlimit(what, &limit) == 0 && limit.rlim_cur != RLIM_INFINITY;
    };
    return isLimited(RLIMIT_AS) || isLimited(RLIMIT_DATA);
}

std::optional<std::string> reasonToStayOff(EvalState & state)
{
    auto isSet = [](const char * variable) { return getEnv(variable).value_or("0") != "0"; };
    auto & settings = state.settings;

    if (getEnv("NIX_EVAL_CORE") == "off")
        return "NIX_EVAL_CORE=off";
    if (mode() == EvalCore::Mode::Off)
        return "it could not go on before";
    if (!restart() && hasAddressLimit())
        return "there is a limit for addresses, and this program cannot begin again";
    if (settings.enableNativeCode)
        return "a program that an expression starts must not run two times";
    if (state.debugRepl)
        return "the debugger needs the frames of Nix";
    if (settings.evalProfilerMode != EvalProfilerMode::disabled || settings.traceFunctionCalls)
        return "a profiler looks into the evaluator of Nix";
    if (isSet("NIX_COUNT_CALLS") || isSet("NIX_SHOW_STATS"))
        return "the statistics are those of the evaluator of Nix";
    if (verbosity >= lvlTalkative)
        return "the messages for each file and derivation come from the evaluator of Nix";
    for (auto * lint : {&settings.lintUrlLiterals, &settings.lintShortPathLiterals, &settings.lintAbsolutePathLiterals})
        if (*lint != Diagnose::Ignore)
            return "a lint setting is on";
    std::map<std::string, AbstractConfig::SettingInfo> changed;
    globalConfig.getSettings(changed, true);
    if (auto hack = changed.find("use-case-hack"); hack != changed.end() && hack->second.value != defaultCaseHack)
        return "the core gives the names in an archive as this system does by default";
    return std::nullopt;
}

std::optional<std::string> reasonToKeepNothing(EvalState & state)
{
    if (!state.settings.useEvalCache)
        return "eval-cache = false";
    return std::nullopt;
}

#ifdef __linux__

static std::optional<uint64_t> readNumber(const std::filesystem::path & file)
{
    /* An exception would take more time than the rest. */
    return pathExists(file) ? string2Int<uint64_t>(trim(readFile(file))) : std::nullopt;
}

/** @return the number after `name`, which is at the start of a line. */
static std::optional<uint64_t> numberAfter(std::string_view text, std::string_view name)
{
    auto at = text.starts_with(name) ? 0 : text.find(fmt("\n%s", name));
    if (at == text.npos)
        return std::nullopt;
    auto rest = text.substr(at + (at ? 1 : 0) + name.size());
    rest.remove_prefix(std::min(rest.find_first_not_of(' '), rest.size()));
    return string2Int<uint64_t>(rest.substr(0, rest.find_first_not_of("0123456789")));
}

/** What the kernel takes back before it ends a process of this group. */
static uint64_t reclaimable(const std::filesystem::path & group)
{
    auto text = readFile(group / "memory.stat");
    auto number = [&](std::string_view name) { return numberAfter(text, name).value_or(0); };
    auto files = number("inactive_file ") + number("active_file ");
    return files - std::min(files, number("file_mapped ")) + number("slab_reclaimable ");
}

std::optional<FreeMemory> freeMemory()
try {
    auto known = readFile("/proc/meminfo");
    auto available = numberAfter(known, "MemAvailable:"), total = numberAfter(known, "MemTotal:");
    if (!available || !total)
        return std::nullopt;
    FreeMemory memory{.free = *available * 1024, .most = *total * 1024};
    static const auto root = linux::getCgroupFS();
    if (root)
        for (auto group = linux::getCurrentCgroup();; group.pop()) {
            auto folder = *root / group.rel();
            /* The root of the computer has no such file. */
            if (auto most = readNumber(folder / "memory.max"))
                if (auto used = readNumber(folder / "memory.current")) {
                    auto free = *most - std::min(*most, *used);
                    if (free < memory.free)
                        free += std::min(*used, reclaimable(folder));
                    if (free < memory.free)
                        memory = {.free = free, .most = *most};
                }
            if (group.isRoot())
                break;
        }
    return memory;
} catch (...) {
    return std::nullopt;
}

#elif defined(__APPLE__)

std::optional<FreeMemory> freeMemory()
{
    FreeMemory memory{};
    size_t size = sizeof(memory.most);
    vm_statistics64_data_t pages;
    mach_msg_type_number_t count = HOST_VM_INFO64_COUNT;
    auto host = mach_host_self();
    auto status = host_statistics64(host, HOST_VM_INFO64, reinterpret_cast<host_info64_t>(&pages), &count);
    mach_port_deallocate(mach_task_self(), host);
    rusage_info_v4 usage;
    if (status != KERN_SUCCESS || sysctlbyname("hw.memsize", &memory.most, &size, nullptr, 0) != 0
        || proc_pid_rusage(getpid(), RUSAGE_INFO_V4, reinterpret_cast<rusage_info_t *>(&usage)) != 0)
        return std::nullopt;
    /* The pages of this process can be inactive, too. */
    auto rest = [&](uint64_t bytes) { return bytes - std::min(bytes, usage.ri_phys_footprint); };
    auto free = (uint64_t(pages.free_count) + pages.inactive_count) * vm_kernel_page_size;
    /* macOS keeps few pages free, and it compresses those of other programs. So each process can have a quarter of all. */
    memory.free = std::max(std::min(free, rest(memory.most)), rest(memory.most / 4));
    return memory;
}

#else

std::optional<FreeMemory> freeMemory()
{
    return std::nullopt;
}

#endif

uint64_t mostBytes()
{
    auto wanted = getEnv("_NIX_EVAL_CORE_BYTES");
    return wanted ? string2Int<uint64_t>(*wanted).value_or(0) : 0;
}

uint32_t threadCount()
{
    auto wanted = getEnv("_NIX_EVAL_CORE_THREADS");
    return wanted ? string2Int<uint32_t>(*wanted).value_or(0) : 0;
}

static const std::optional<std::string> & logFile()
{
    static const auto file = getEnv("_NIX_EVAL_CORE_LOG");
    return file;
}

bool hasLog()
{
    return logFile().has_value();
}

void logLine(std::string_view line)
{
    auto & file = logFile();
    if (!file)
        return;
    AutoCloseFD fd = open(file->c_str(), O_WRONLY | O_CREAT | O_APPEND | O_CLOEXEC, 0644);
    if (fd)
        writeFull(fd.get(), fmt("%s\n", line), /*allowInterrupts=*/false);
}

} // namespace nix::eval_core
