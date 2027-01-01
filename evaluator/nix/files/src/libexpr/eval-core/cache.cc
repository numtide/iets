#include "cache.hh"

#include "nix/util/environment-variables.hh"
#include "nix/util/file-system.hh"
#include "nix/util/signals.hh"
#include "nix/util/users.hh"

#include <algorithm>
#include <array>
#include <cstring>
#include <vector>

#include <dirent.h>
#include <fcntl.h>
#include <signal.h>
#include <sys/file.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <unistd.h>

namespace nix::eval_core {

/** All files together. */
constexpr off_t mostBytes = 256 << 20;
constexpr time_t day = 24 * 60 * 60;
/** A file that nobody has used for so long. */
constexpr time_t mostAge = 14 * day;
/** No writer needs so long, in seconds. */
constexpr unsigned longestWrite = 60;
/** The name of a file has this start, so nothing else in the folder goes away. */
constexpr std::string_view filePrefix = "code-", newPrefix = "new-";

struct CacheHome
{
    /** What must be there already: a builder has a home that nobody may make. */
    std::filesystem::path base;
    std::filesystem::path path;
};

/**
 * `getCacheDir`, but without its warning about `$HOME`: a command without the core does not have it.
 */
static CacheHome cacheHome()
{
    if (auto dir = getEnvNonEmpty("NIX_CACHE_HOME"))
        return {std::filesystem::path(*dir).parent_path(), *dir};
    if (auto dir = getEnvNonEmpty("XDG_CACHE_HOME"))
        return {std::filesystem::path(*dir).parent_path(), std::filesystem::path(*dir) / "nix"};
    auto home = getEnv("HOME");
    struct stat st;
    if (!home || (stat(home->c_str(), &st) == 0 ? st.st_uid != geteuid() : errno != ENOENT))
        home = getHomeOf(geteuid()).string();
    return {*home, std::filesystem::path(*home) / ".cache" / "nix"};
}

/** Root makes nothing in a folder of another user, who could not change it later. */
static bool isForeign(std::filesystem::path path)
{
    struct stat st;
    while (stat(path.c_str(), &st) != 0 && path != path.parent_path())
        path = path.parent_path();
    return geteuid() == 0 && st.st_uid != 0;
}

/** What others can read, for example after a copy of the folder, is only for the owner after this. */
static bool isOwn(int fd, mode_t type)
{
    struct stat st;
    if (fstat(fd, &st) != 0 || (st.st_mode & S_IFMT) != type || st.st_uid != geteuid()
        || st.st_mode & (S_IWGRP | S_IWOTH))
        return false;
    if (st.st_mode & (S_IRWXG | S_IRWXO))
        fchmod(fd, st.st_mode & S_IRWXU);
    return true;
}

std::optional<std::string> CodeCache::open()
try {
    auto [base, path] = cacheHome();
    if (!path.is_absolute())
        return "its path is relative";
    if (!pathExists(base))
        return "nobody has made " + base.string();
    if (isForeign(path))
        return "its place belongs to another user";
    path /= "eval-core";
    constexpr int flags = O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC;
    AutoCloseFD fd = ::open(path.c_str(), flags);
    if (!fd && errno == ENOENT) {
        createDirs(path.parent_path());
        mkdir(path.c_str(), 0700);
        fd = ::open(path.c_str(), flags);
    }
    if (!fd)
        return strerror(errno);
    if (!isOwn(fd.get(), S_IFDIR))
        return "other users can write to it";
    folder = std::move(fd);
    return std::nullopt;
} catch (std::exception & e) {
    return e.what();
}

static std::string nameOf(const unsigned char * key)
{
    std::string name(filePrefix);
    for (int i = 0; i < 32; i++) {
        name += "0123456789abcdef"[key[i] >> 4];
        name += "0123456789abcdef"[key[i] & 15];
    }
    return name;
}

int CodeCache::find(const std::string & name)
{
    std::lock_guard lock(mutex);
    auto [file, isNew] = files.try_emplace(name);
    auto & fd = file->second;
    if (!isNew)
        return fd.get();
    fd = openat(folder.get(), name.c_str(), O_RDONLY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC);
    if (fd && !isOwn(fd.get(), S_IFREG))
        fd.close();
    struct stat st;
    if (fd && fstat(fd.get(), &st) == 0 && st.st_mtime + day < time(nullptr))
        futimens(fd.get(), nullptr);
    return fd.get();
}

void CodeCache::forget()
{
    std::lock_guard lock(mutex);
    if (owner == getpid())
        for (auto & [name, fd] : files)
            if (fd)
                unlinkat(folder.get(), name.c_str(), 0);
}

size_t CodeCache::recall(const unsigned char * key, uint64_t offset, void * to, size_t size)
try {
    int fd = find(nameOf(key));
    size_t done = 0;
    while (fd != -1 && done < size) {
        auto n = pread(fd, static_cast<char *>(to) + done, size - done, offset + done);
        if (n > 0)
            done += n;
        else if (n == 0 || errno != EINTR)
            break;
    }
    return done;
} catch (...) {
    return 0;
}

namespace {

/** The copy of the process has this one. Only system calls and the memory of this thread are good there. */
struct NewFile
{
    int fd = -1;
    bool isGood = true;
    std::vector<char> waiting;

    void write(const char * at, size_t size)
    {
        while (isGood && size) {
            auto n = ::write(fd, at, size);
            if (n > 0) {
                at += n;
                size -= n;
            } else if (n == 0 || errno != EINTR)
                isGood = false;
        }
    }

    void flush()
    {
        write(waiting.data(), waiting.size());
        waiting.clear();
    }

    void add(std::string_view part)
    {
        constexpr size_t most = 1 << 18;
        if (waiting.size() + part.size() > most)
            flush();
        if (part.size() > most)
            write(part.data(), part.size());
        else
            waiting.insert(waiting.end(), part.begin(), part.end());
    }
};

/** Deletes files that nobody uses, and the oldest ones until the others and `added` bytes have room. */
void clean(int folder, const std::string & kept, off_t added)
{
    struct Old
    {
        time_t used;
        off_t size;
        std::string name;
    };

    std::vector<Old> olds;
    int fd = openat(folder, ".", O_RDONLY | O_DIRECTORY | O_CLOEXEC);
    auto dir = fd == -1 ? nullptr : fdopendir(fd);
    if (!dir)
        return;
    auto now = time(nullptr);
    while (auto entry = readdir(dir)) {
        std::string name = entry->d_name;
        struct stat st;
        if (name == kept || fstatat(folder, name.c_str(), &st, AT_SYMLINK_NOFOLLOW) != 0)
            continue;
        /* This process has the lock, so the writer of such a file did not end well. */
        if (name.starts_with(newPrefix))
            unlinkat(folder, name.c_str(), 0);
        else if (name.starts_with(filePrefix))
            olds.push_back({st.st_mtime, st.st_size, name});
    }
    closedir(dir);
    std::ranges::sort(olds, std::greater{}, &Old::used);
    for (auto & old : olds) {
        added += old.size;
        if (added > mostBytes || old.used + mostAge < now)
            unlinkat(folder, old.name.c_str(), 0);
    }
}

void writeFile(int folder, const std::string & name, void * from, int (*write)(void *, void *, ec_put))
{
    /* A second writer has nearly the same bytes. `folder` is open in the command too, which would keep the lock. */
    int lock = openat(folder, ".", O_RDONLY | O_DIRECTORY | O_CLOEXEC);
    if (lock == -1 || flock(lock, LOCK_EX | LOCK_NB) != 0)
        return;
    auto newName = std::string(newPrefix) + name;
    unlinkat(folder, newName.c_str(), 0);
    NewFile file;
    bool hasName = true;
#ifdef O_TMPFILE
    /* The command is over for its user, who can delete the folder now. So this one has a name only for a moment. */
    file.fd = openat(folder, ".", O_TMPFILE | O_WRONLY | O_CLOEXEC, 0600);
    hasName = file.fd == -1;
#endif
    if (hasName)
        file.fd = openat(folder, newName.c_str(), O_WRONLY | O_CREAT | O_EXCL | O_NOFOLLOW | O_CLOEXEC, 0600);
    if (file.fd == -1)
        return;
    int failure =
        write(from, &file, [](void * to, ec_text part) { static_cast<NewFile *>(to)->add({part.data, part.size}); });
    file.flush();
    struct stat st;
    bool isGood = failure == 0 && file.isGood && fstat(file.fd, &st) == 0;
    if (isGood && !hasName) {
        auto self = "/proc/self/fd/" + std::to_string(file.fd);
        hasName = isGood = linkat(AT_FDCWD, self.c_str(), folder, newName.c_str(), AT_SYMLINK_FOLLOW) == 0;
    }
    if (isGood && renameat(folder, newName.c_str(), folder, name.c_str()) == 0)
        clean(folder, name, st.st_size);
    else if (hasName)
        unlinkat(folder, newName.c_str(), 0);
}

} // namespace

void CodeCache::keep(const unsigned char * key, void * from, int (*write)(void * from, void * to, ec_put put))
try {
    auto name = nameOf(key);
    int old = find(name);
    {
        std::lock_guard forCopy(mutex);
        /* The writer has another parent, because this process can become a program that waits for each child. `vfork`
           makes the process between them without a second copy of the memory. On macOS, such a process cannot
           `fork`. */
#ifdef __APPLE__
        pid_t between = fork();
#else
        pid_t between = vfork();
#endif
        if (between != 0) {
            while (between > 0 && waitpid(between, nullptr, 0) == -1 && errno == EINTR)
                ;
            return;
        }
        if (fork() != 0)
            _exit(0);
    }
    try {
        for (int signal : {SIGINT, SIGTERM, SIGHUP, SIGPIPE, SIGXFSZ, SIGALRM})
            ::signal(signal, SIG_DFL);
        sigset_t none;
        sigemptyset(&none);
        sigprocmask(SIG_SETMASK, &none, nullptr);
        alarm(longestWrite);
        setsid();
        /* Somebody can wait for the end of a pipe. */
        int null = ::open("/dev/null", O_RDWR | O_CLOEXEC);
        for (int fd : {0, 1, 2})
            if (null == -1 || dup2(null, fd) == -1)
                close(fd);
        std::array kept{folder.get(), old};
        unix::closeExtraFDs(kept);
        if (chdir("/") == 0)
            writeFile(folder.get(), name, from, write);
    } catch (...) {
    }
    _exit(0);
} catch (...) {
}

} // namespace nix::eval_core
