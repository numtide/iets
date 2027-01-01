#include "texts.hh"

#include "nix/util/compression.hh"

#include <algorithm>

namespace nix::eval_core {

constexpr size_t blockSize = 64 << 10;
/** With fewer blocks, a thread is not worth it. */
constexpr size_t fewestBlocks = 1024;
constexpr size_t mostOpen = 1024;

Texts::~Texts()
{
    {
        std::lock_guard lock(mutex);
        stop = true;
    }
    work.notify_all();
    if (thread.joinable())
        thread.join();
}

Texts::Place Texts::add(std::string_view text)
{
    std::lock_guard lock(mutex);
    if (blocks.empty() || blocks.back().size() + text.size() > blockSize) {
        blocks.emplace_back().reserve(std::max(blockSize, text.size()));
        if (blocks.size() > fewestBlocks) {
            start();
            work.notify_one();
        }
    }
    auto & block = blocks.back();
    Place place{blocks.size() - 1, block.size(), text.size()};
    block.append(text);
    return place;
}

void Texts::start()
{
    if (hasStarted)
        return;
    hasStarted = true;
    try {
        thread = std::thread([this] { run(); });
    } catch (std::system_error &) {
        /* The system gives no more threads. The texts then stay as they are. */
    }
}

std::string Texts::get(const Place & place)
{
    std::lock_guard lock(mutex);
    if (place.block >= compressed)
        return blocks[place.block].substr(place.start, place.size);
    auto block = std::ranges::find(open, place.block, &Open::first);
    if (block == open.end()) {
        if (open.size() == mostOpen)
            open.pop_front();
        block = open.insert(open.end(), {place.block, decompress(CompressionAlgo::zstd, blocks[place.block])});
    }
    return block->second.substr(place.start, place.size);
}

void Texts::run()
{
    std::unique_lock lock(mutex);
    for (;;) {
        work.wait(lock, [&] { return stop || compressed + 1 < blocks.size(); });
        if (stop)
            return;
        /* Nobody changes this block now. */
        auto & block = blocks[compressed];
        lock.unlock();
        std::string small;
        try {
            small = compress(CompressionAlgo::zstd, block, false, 1);
            small.shrink_to_fit();
        } catch (...) {
            /* The texts then stay as they are. */
            return;
        }
        lock.lock();
        block = std::move(small);
        compressed++;
    }
}

} // namespace nix::eval_core
