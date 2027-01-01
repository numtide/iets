/**
 * @file
 *
 * Which values of the other end this end still has. The other end cannot free a value before it knows that.
 *
 * The number of a value is only in an `Env`, and in the tables of `Exchange` that lead from the number to what is here.
 * So a collection of the garbage finds all numbers that nothing has any more, if the tables do not count for it.
 */

#include "exchange.hh"

#include "nix/util/environment-variables.hh"

#if NIX_USE_BOEHMGC
#  include <gc/gc_mark.h>
#endif

#include <unistd.h>

namespace nix::eval_core {

const bool Exchange::isStressed = getEnv("_NIX_EVAL_CORE_STRESS").value_or("0") != "0";

#if NIX_USE_BOEHMGC

namespace {

/** What this end has for one number. The collector does not look for pointers here. */
struct Weak
{
    uint64_t id;
    void * value;
    void * env;
    void * set;

    template<typename F>
    void forEach(F && f)
    {
        for (auto pointer : {&value, &env, &set})
            if (*pointer)
                f(*pointer);
    }
};

/** The items of one list. Several lists can have the same number. */
struct WeakList
{
    uint64_t id;
    void * items;
};

/**
 * While it exists, each collection removes the pointers to what is dead. These are the disappearing links of the
 * collector, but they take no memory of it.
 */
struct Scan
{
    static std::vector<Weak> * all;
    static std::vector<WeakList> * lists;
    static GC_on_collection_event_proc before;

    Scan(std::vector<Weak> & weak, std::vector<WeakList> & weakLists)
    {
        all = &weak;
        lists = &weakLists;
        before = GC_get_on_collection_event();
        GC_set_on_collection_event(onEvent);
    }

    ~Scan()
    {
        GC_set_on_collection_event(before);
        all = nullptr;
        lists = nullptr;
    }

    /** The collector has its lock. After this event it can free the blocks. */
    static void onEvent(GC_EventType event)
    {
        if (before)
            before(event);
        if (event != GC_EVENT_MARK_END)
            return;
        auto look = [](void *& pointer) {
            if (!GC_is_marked(pointer))
                pointer = nullptr;
        };
        for (auto & weak : *all)
            weak.forEach(look);
        for (auto & list : *lists)
            if (list.items)
                look(list.items);
    }
};

std::vector<Weak> * Scan::all = nullptr;
std::vector<WeakList> * Scan::lists = nullptr;
GC_on_collection_event_proc Scan::before = nullptr;

/**
 * Such a value is here as a whole, and nobody compares it by its address. A printer does that for a list with items: the second
 * one of the same list is `«repeated»`. A set has its own number.
 */
bool isCopied(const Value & v)
{
    auto type = v.type</*invalidIsThunk=*/true>();
    return type == nNull || type == nBool || type == nInt || type == nString || type == nPath || type == nAttrs
           || (type == nList && !v.listSize());
}

} // namespace

#endif

void Exchange::lookAtNumbers()
{
    if (shouldGiveBack())
        giveBack();
    else if (deadErrors->dead >= 1000)
        giveErrorsBack();
}

bool Exchange::shouldGiveBack()
{
    /* The core can ask before it is there. */
    if (!peer || !peer->release)
        return false;
    if (isStressed) {
        /* A test with very many questions would take hours. */
        questions++;
        return questions <= 1000 || questions % 1000 == 0;
    }
    return cells.size() >= nextCells || deadErrors->alive >= nextErrors || request == Request::Answered || needsMemory()
           || (core && core->wishes && core->wishes(core->self) & EC_WISH_RELEASE);
}

bool Exchange::needsMemory()
{
    return isHeapLarge() || given.size() >= nextGiven;
}

void Exchange::giveBack()
{
#if NIX_USE_BOEHMGC
    if (GC_is_disabled() || getpid() != process)
        return;
    /* The peer can have only a small value for something that is large here. */
    if (needsMemory()) {
        request = Request::Asked;
        nextGiven = given.size() / 4 * 5 + mostGiven;
        peer->release(peerSelf, nullptr, 0, nullptr, 0);
    }
    std::vector<Weak> weak;
    weak.reserve(cells.size() + sets.size());
    for (auto & [id, cell] : cells) {
        auto set = sets.find(id);
        weak.push_back({id, cell.value, cell.env, set == sets.end() ? nullptr : const_cast<Bindings *>(set->second)});
    }
    for (auto & [id, set] : sets)
        if (!cells.contains(id))
            weak.push_back({id, nullptr, nullptr, const_cast<Bindings *>(set)});
    std::vector<WeakList> weakLists;
    for (auto & [items, number] : listNumbers)
        weakLists.push_back({number.id, const_cast<Value **>(items)});
    {
        Scan scan(weak, weakLists);
        cells.clear();
        sets.clear();
        listNumbers.clear();
        erase_if(setNumbers, [&](auto & entry) { return entry.second.side == other; });
        GC_gcollect();
    }
    /* What is alive for another reason than its value. */
    boost::unordered_flat_set<uint64_t> kept;
    for (auto question = openQuestion; question; question = question->outer) {
        kept.insert(question->value);
        if (question->argument.side == other)
            kept.insert(question->argument.id);
    }
    for (auto & [id, items] : weakLists)
        if (items) {
            kept.insert(id);
            listNumbers.emplace(static_cast<Value **>(items), ec_ref{.id = id, .side = other});
        }
    std::vector<uint64_t> dead;
    for (auto & [id, value, env, set] : weak) {
        auto v = static_cast<Value *>(value);
        auto isKept = kept.contains(id);
        if (!env && !set && !isKept && (!v || isCopied(*v))) {
            dead.push_back(id);
            continue;
        }
        if (v || env || isKept)
            cells.emplace(id, Cell{.value = v, .env = static_cast<Env *>(env)});
        if (set) {
            sets.emplace(id, static_cast<Bindings *>(set));
            setNumbers.emplace(static_cast<Bindings *>(set), ec_ref{.id = id, .side = other});
        }
    }
    if (request == Request::Answered)
        request = Request::None;
    scans++;
    /* A scan has its price, and a program that keeps its values gets nothing for it. */
    auto isPoor = dead.size() < weak.size() / 8;
    nextCells = cells.size() + mostCells + std::max(cells.size() + sets.size(), size_t(isPoor ? 1'000'000 : 0));
    if (isStressed)
        nextCells = 0;
    nextErrors = 2 * deadErrors->alive + mostErrors;
    /* The heap keeps its free blocks. Without its own size here, `isHeapLarge` can be true again at once. */
    nextHeapSize = std::max({firstHeapSize, GC_get_heap_size(), (GC_get_heap_size() - GC_get_free_bytes()) / 4 * 5});
    auto errors = deadErrors->take();
    forgetErrors(errors);
    if (!dead.empty() || !errors.empty())
        peer->release(peerSelf, dead.data(), dead.size(), errors.data(), errors.size());
#endif
}

void Exchange::giveErrorsBack()
{
    auto errors = deadErrors->take();
    forgetErrors(errors);
    if (peer->release)
        peer->release(peerSelf, nullptr, 0, errors.data(), errors.size());
}

void Exchange::takeBack(std::span<const uint64_t> numbers, std::span<const ec_failure> errors)
{
    /* The end of an exception can need the lock again. */
    std::vector<decltype(failures)::node_type> ended;
    {
        std::lock_guard lock(failuresLock);
        for (auto number : errors)
            ended.push_back(failures.extract(number));
    }
    for (auto id : numbers) {
        auto & v = valueOf(id);
        if (v.type</*invalidIsThunk=*/true>() == nAttrs)
            if (auto i = setNumbers.find(v.attrs());
                i != setNumbers.end() && i->second.side == own && i->second.id == id)
                setNumbers.erase(i);
        given.erase(&v);
    }
    if (numbers.empty())
        return;
    nextGiven = 2 * given.size() + mostGiven;
    if (request == Request::Asked)
        request = Request::Answered;
}

Value & Exchange::valueOf(uint64_t id)
{
    auto v = reinterpret_cast<Value *>(id);
    if (isStressed && !given.contains(v))
        panic("the evaluator core uses a value that it does not have");
    return *v;
}

} // namespace nix::eval_core
