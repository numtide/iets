#pragma once
///@file

#include "texts.hh"

#include "nix/expr/eval.hh"
#include "nix/fetchers/fetch-to-store.hh"
#include "nix/store/derivation/masked.hh"

#include <boost/unordered/unordered_flat_map.hpp>
#include <boost/unordered/unordered_node_map.hpp>

#include <array>
#include <condition_variable>
#include <deque>
#include <mutex>
#include <thread>

namespace nix::eval_core {

/**
 * A set of store paths in one piece of memory. A large evaluation has millions of references.
 */
class References
{
    /** The base names in their order. Each has a newline at its end. */
    std::string names;

public:
    /** @param baseNames of store paths. */
    void set(std::vector<std::string_view> baseNames);

    bool empty() const
    {
        return names.empty();
    }

    template<typename F>
    void forEach(F && use) const
    {
        for (std::string_view rest = names; !rest.empty();) {
            auto end = rest.find('\n');
            use(StorePath(rest.substr(0, end)));
            rest.remove_prefix(end + 1);
        }
    }

    StorePathSet toSet() const;
};

/**
 * What stands for a derivation in the hashes of others, see `ec_masked_kind`.
 */
struct MaskedInput
{
    enum struct Kind : char { Unknown, Derivation, Output } kind = Kind::Unknown;
    std::array<char, 32> hash;
};

/**
 * A store object that the core computed.
 */
struct Object
{
    enum struct Kind { Derivation, Text, Tree, Flat };

    Kind kind;
    StorePath path;
    /** Of a derivation or a text. */
    std::string text;
    References references;
    /** Of a derivation. */
    MaskedInput masked;
    /** Of a tree or a flat file. */
    CanonPath source;
    /** What stays of the source, as "/a/b", or nothing if it has no filter. */
    std::optional<StringSet> kept;
    /** Of a source that the core has read: the bytes of its archive or of the file, and their hash. */
    uint64_t sourceSize = 0;
    std::optional<Hash> sourceHash;
    /** The store can have it at another path: see `addAtOnce`. */
    bool canChange = false;
    /** An older evaluation made it, and has its own error already. */
    bool isOld = false;

    bool isText() const
    {
        return kind == Kind::Derivation || kind == Kind::Text;
    }
};

/**
 * Any thread. The hash of a source without a filter, if the cache of Nix has it.
 */
std::optional<Hash> knownHash(EvalState & state, const CanonPath & source, Object::Kind kind);

/**
 * Writes the objects of the core into the store, in their order, while the evaluation goes on.
 */
class Writer
{
public:
    Writer(EvalState & state);

    ~Writer();

    /** Starts the thread. Without this, the first object does it. */
    void start();

    /** Any thread. */
    void add(Object object);

    /**
     * Any thread. As `add`, but the store has the object at the end. Returns its path, which is another one if the
     * source has changed.
     */
    StorePath addAtOnce(Object object);

    /** Any thread. Keeps an object that the evaluation perhaps does not need. */
    void keep(Object object);

    /** Any thread. An object of `keep`, which the caller then gives to `add`. */
    std::optional<Object> takeKept(const StorePath & path);

    /** Any thread. The next `finish` throws the current exception. */
    void fail();

    /**
     * Waits until the store has all objects of the evaluation. Throws the error of the first one that it did not get.
     * Later calls do not throw this error again: see `expect`.
     */
    void finish();

    /**
     * Any thread. An expression uses this path. If the store did not get the object before, this tries again, and
     * throws the error. An object whose source has changed keeps its error.
     */
    void expect(const StorePath & path)
    {
        if (hasLost())
            expectLost(path);
    }

    bool hasLost() const
    {
        return isAnyLost;
    }

    /**
     * Any thread. As `finish`, but it keeps the error for the next `finish`.
     *
     * @return whether there is one.
     */
    bool wait();

    /**
     * While this object exists, the thread writes only if somebody waits for it. With a daemon, two users of the store
     * at the same time make two connections, and then each warning of the daemon comes two times.
     */
    class Pause
    {
        Writer & writer;

    public:
        Pause(Writer & writer);
        ~Pause();
        Pause(const Pause &) = delete;
    };

    /**
     * Any thread. Runs `use`, which must not wait for the evaluation. With a daemon, nothing is written meanwhile.
     */
    template<typename F>
    void withStore(F && use)
    {
        if (!hasOneUser)
            return use();
        Pause pause(*this);
        std::unique_lock lock(mutex);
        idle.wait(lock, [&] { return !isWriting; });
        use();
    }

    /**
     * In read-only mode, `use` gets the references of an object that a store would have.
     *
     * @return whether there is such an object.
     */
    template<typename F>
    bool withUnwritten(const StorePath & path, F && use)
    {
        auto & part = partOf(path);
        std::lock_guard lock(part.mutex);
        auto i = part.unwritten.find(path);
        if (i == part.unwritten.end())
            return false;
        i->second.references.forEach(use);
        return true;
    }

    /** The text of such an object. */
    std::optional<std::string> unwrittenText(const StorePath & path);

    size_t count() const
    {
        return added;
    }

private:
    EvalState & state;
    const bool hasOneUser;
    const size_t mostAtOnce;

    std::mutex mutex;
    std::condition_variable work, idle;
    std::deque<Object> queue;
    bool isWriting = false, stop = false;
    /** Of the evaluation that runs. While it is set, the thread writes nothing. */
    std::exception_ptr error;
    /** The error is an interrupt, and nobody has to see it. */
    bool isInterrupt = false;

    /** An object that the store did not get, or that refers to one. */
    struct Lost
    {
        Object object;
        std::exception_ptr error;
        bool canTryAgain;
    };

    std::map<StorePath, Lost> lost;
    std::atomic<bool> isAnyLost = false;
    /** So many objects come next that failed as a group. */
    size_t oneByOne = 0;
    std::atomic<size_t> pauses = 0;
    size_t waiting = 0;
    std::atomic<size_t> added = 0;
    std::thread thread;

    struct Unwritten
    {
        size_t number;
        Object::Kind kind;
        References references;
        Texts::Place text;
        /** What a derivation or a text does not have. */
        std::unique_ptr<Object> source;
    };

    /** Of the objects that no thread writes now. All threads add to them, so there is no lock for all. */
    struct Part
    {
        std::mutex mutex;
        /** The objects of read-only mode. If the mode ends, the store gets them. */
        boost::unordered_node_map<StorePath, Unwritten> unwritten;
        boost::unordered_node_map<StorePath, Object> kept;
        /** Of all derivations, by the hash part of their paths. Nix checks a new derivation with those of its inputs.
         */
        boost::unordered_flat_map<
            std::array<char, StorePath::HashLen>,
            MaskedInput,
            boost::hash<std::array<char, StorePath::HashLen>>>
            masked;
    };

    std::array<Part, 64> parts;
    Texts texts;
    std::atomic<bool> isAnyUnwritten = false;
    /** What `addAtOnce` returns. */
    std::map<StorePath, StorePath> changed;

    Part & partOf(const StorePath & path);
    void enqueueUnwritten();
    void enqueue(Object object);
    void waitLocked(std::unique_lock<std::mutex> & lock);
    bool hasWorkLocked() const;
    void lose(Object object, std::exception_ptr why, bool canTryAgain);
    const Lost * lostReference(const Object & object) const;
    bool bringBack(const StorePath & path);
    void expectLost(const StorePath & path);
    std::vector<Object> nextLocked(bool & isAlone);
    void run();
    void show(const Object & object, FetchMode mode);
    void write(const Object & object);
    void writeMissing(const Object & object);
    void writeGroup(const std::vector<Object> & objects);
    void checkPath(const Object & object, const StorePath & path);
    std::optional<derivation::masked::MaskedHash> maskedHash(const StorePath & path);
    StorePath writeText(const Object & object);
    StorePath writeSource(const Object & object);
};

} // namespace nix::eval_core
