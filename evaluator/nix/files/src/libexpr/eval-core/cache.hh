#pragma once
///@file

#include "eval_core.h"

#include "nix/util/file-descriptor.hh"

#include <filesystem>
#include <map>
#include <mutex>
#include <optional>
#include <string>

#include <unistd.h>

namespace nix::eval_core {

/**
 * The folder for `recall` and `keep` of `ec_host`: compiled code that the next command can use. `eval-core` in the
 * cache folder of Nix, with one file for each key.
 *
 * The evaluation is the same without it, so nothing here throws, and nobody hears of a failure.
 */
class CodeCache
{
public:
    /** @return why there is no folder, or nothing if it is good. */
    std::optional<std::string> open();

    bool isOpen() const
    {
        return bool(folder);
    }

    /** Any thread. */
    size_t recall(const unsigned char * key, uint64_t offset, void * to, size_t size);

    /**
     * A copy of this process writes the file, so the command does not wait for it. The threads that `write` needs are
     * those of `ec_host::keep`.
     */
    void keep(const unsigned char * key, void * from, int (*write)(void * from, void * to, ec_put put));

    /**
     * Deletes what this process has used. A file with wrong code can end the evaluator, and would do so in each command.
     */
    void forget();

private:
    const pid_t owner = getpid();
    AutoCloseFD folder;
    std::mutex mutex;
    /** By name. A file stays open, so its bytes stay the same if another process writes a new one. */
    std::map<std::string, AutoCloseFD> files;

    int find(const std::string & name);
};

} // namespace nix::eval_core
