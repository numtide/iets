#pragma once
///@file

#include <condition_variable>
#include <cstddef>
#include <deque>
#include <mutex>
#include <string>
#include <string_view>
#include <thread>
#include <utility>

namespace nix::eval_core {

/**
 * Texts that nearly nobody reads again. A thread compresses them if there are many: the derivations of all of Nixpkgs have
 * 1 GB. Any thread can use this.
 */
class Texts
{
public:
    struct Place
    {
        size_t block, start, size;
    };

    ~Texts();

    Place add(std::string_view text);

    std::string get(const Place & place);

private:
    std::mutex mutex;
    std::condition_variable work;
    /** The last one still gets texts. */
    std::deque<std::string> blocks;
    /** So many blocks are compressed. */
    size_t compressed = 0;
    using Open = std::pair<size_t, std::string>;
    /** Blocks that somebody needed, without compression. */
    std::deque<Open> open;
    bool stop = false;
    bool hasStarted = false;
    std::thread thread;

    void start();
    void run();
};

} // namespace nix::eval_core
