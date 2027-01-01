#pragma once
///@file

#include "nix/expr/eval-core.hh"
#include "nix/expr/eval.hh"
#include "nix/expr/eval-gc.hh"
#include "nix/expr/value.hh"
#include "nix/util/error.hh"
#include "nix/util/signals.hh"
#include "eval_core.h"

#include <boost/unordered/unordered_flat_map.hpp>
#include <boost/unordered/unordered_flat_set.hpp>

#include <atomic>
#include <deque>
#include <exception>
#include <mutex>
#include <unordered_map>

#include <unistd.h>

namespace nix::eval_core {

inline ec_text toText(std::string_view s)
{
    return {s.data(), s.size()};
}

inline std::string_view view(ec_text t)
{
    return {t.data, t.size};
}

template<typename T>
std::span<const T> items(const T * data, size_t count)
{
    return {data, count};
}

struct ExprForcePeer;
struct LateSet;

/**
 * The errors of the peer that nothing here has any more. An exception can end in any thread, also in a finalizer of the
 * garbage collector, and after the end of its `Exchange`.
 */
struct DeadErrors
{
    std::atomic<size_t> dead = 0, alive = 0;

    void add(ec_failure number)
    {
        std::lock_guard guard(lock);
        numbers.push_back(number);
        dead = numbers.size();
        alive--;
    }

    std::vector<ec_failure> take()
    {
        std::lock_guard guard(lock);
        dead = 0;
        return std::exchange(numbers, {});
    }

private:
    std::mutex lock;
    std::vector<ec_failure> numbers;
};

/** The number of an error of the peer. All copies of the exception have the same one. */
struct PeerFailure
{
    const ec_failure number;
    const std::shared_ptr<DeadErrors> dead;

    PeerFailure(ec_failure number, std::shared_ptr<DeadErrors> dead)
        : number(number)
        , dead(std::move(dead))
    {
        this->dead->alive++;
    }

    PeerFailure(const PeerFailure &) = delete;

    ~PeerFailure()
    {
        dead->add(number);
    }
};

/**
 * Nix keeps an exception with the value that failed, and throws copies of it. A copy has its text, if somebody has
 * asked for it, and its traces. The peer knows neither, but it says of which error another one is a copy. An exception
 * can end in any thread.
 */
struct FirstError
{
    std::mutex lock;
    /** Of the exception, as long as it lives. */
    const std::optional<std::string> * text = nullptr;
    const std::list<Trace> * traces = nullptr;
    std::optional<std::string> lastText;
    std::list<Trace> lastTraces;

    void ends(std::optional<std::string> && text, std::list<Trace> && traces)
    {
        std::lock_guard guard(lock);
        lastText = std::move(text);
        lastTraces = std::move(traces);
        this->text = nullptr;
        this->traces = nullptr;
    }

    std::pair<std::optional<std::string>, std::list<Trace>> copy()
    {
        std::lock_guard guard(lock);
        return {text ? *text : lastText, traces ? *traces : lastTraces};
    }
};

/**
 * An error of the peer as an exception of Nix. If it goes back to the peer, only its number and the traces that Nix
 * added go with it.
 */
struct PeerErrorNumber
{
private:
    virtual void anchor();

public:
    std::shared_ptr<const PeerFailure> failure;
    /** The traces that the peer knows already. */
    size_t knownTraces;
    /** Nothing in a copy, until the peer has had it. */
    std::shared_ptr<FirstError> first;

    PeerErrorNumber(std::shared_ptr<const PeerFailure> failure, size_t knownTraces)
        : failure(std::move(failure))
        , knownTraces(knownTraces)
    {
    }

    /** `first` says from now on what a copy of this exception starts with. */
    virtual void becomeFirst(std::shared_ptr<FirstError> first) = 0;

    virtual ~PeerErrorNumber() = default;
};

/**
 * One end of `eval_core.h`: gives the values and errors of an `EvalState` to a peer, and takes those of the peer.
 *
 * Nix is one end. The other end is an evaluator, or in tests a second `EvalState`.
 */
class Exchange
{
public:
    EvalState & state;

    /**
     * A value of the peer as a value of this `EvalState`. Its outermost level is not evaluated.
     */
    Value * fromRef(const ec_ref & ref);

    /**
     * The number of a value for the peer. `v` must be in memory of the garbage collector.
     */
    ec_ref toRef(Value * v);

    /**
     * Copies the outermost level of an answer.
     */
    void take(const ec_value & in, Value & v);

    /**
     * Shows the outermost level of an evaluated value. The answer stays until the next one.
     */
    void give(Value & v, ec_value & out);

    /**
     * Asks for a value and copies it.
     */
    void force(Env & env, Value & v);
    void call(Env & function, Value & argument, Value & v);

    /**
     * Gives numbers back, if there are many. Each question of both ends begins with this. The pointers to `Env`s and
     * values on the stack count, but no number does. So the caller reads a number of the peer from its `Env` only after
     * this, and makes a value of each number that it got before this.
     */
    void beginQuestion()
    {
        /* The core forgets a `stop` from before its first question. */
        checkInterrupt();
        /* The other reasons need more time than most questions have. */
        if (cells.size() >= nextCells || isHeapLarge() || ++questions % 16 == 0)
            lookAtNumbers();
    }

    /**
     * The builtin of this `EvalState` with a name as in `builtins`, or one that only Nix itself can name.
     */
    Value * findBuiltin(std::string_view name);

    /**
     * Runs a function that the peer called. An exception becomes the number of an error.
     */
    template<typename F>
    ec_failure guarded(F && f) noexcept
    {
        try {
            f();
            return EC_OK;
        } catch (...) {
            return keepFailure(std::current_exception());
        }
    }

    /**
     * The same, for a function that evaluates.
     */
    template<typename F>
    ec_failure answered(uint32_t depth, F && f) noexcept
    {
        auto before = std::exchange(state.callDepth, depth);
        nested++;
        auto failure = guarded(f);
        nested--;
        state.callDepth = before;
        return failure;
    }

    /**
     * What this end offers as `ec_values`. The `self` of the table is a pointer to `Exchange`, not to a class that
     * inherits from it.
     */
    ec_values functions();

    static Exchange & of(void * self)
    {
        return *static_cast<Exchange *>(self);
    }

    /** Throws an error of the peer. */
    [[noreturn]] void raise(ec_failure number);

    /** The class of an error of this end, or EC_ERROR if the peer has not read it. */
    uint32_t classOfOwn(ec_failure number)
    {
        auto & shown = failure(number).shown;
        return shown ? shown->error_class : uint32_t(EC_ERROR);
    }

    /** `EC_ASKER` in an error, until `EvalState::forceValue` tells the place. */
    static const std::shared_ptr<const Pos> asker;

protected:
    /** So many questions of the peer wait for the present one. */
    size_t nested = 0;

    Exchange(EvalState & state, ec_side own, ec_side other);
    virtual ~Exchange() = default;

    /** Called after each answer of the peer. Throws if it is an error. */
    virtual void check(ec_failure number)
    {
        if (number)
            raise(number);
    }

    virtual PosIdx fromPos(ec_pos pos) = 0;
    virtual ec_pos toPos(PosIdx pos) = 0;
    /** Places in errors have no `PosIdx`. */
    virtual std::shared_ptr<const Pos> fromErrorPos(ec_pos pos);
    virtual ec_pos toErrorPos(const std::shared_ptr<const Pos> & pos) = 0;

    virtual ref<SourceAccessor> fromTree(uint32_t tree) = 0;
    virtual uint32_t toTree(SourceAccessor & accessor) = 0;

    /** A string with this context comes from the peer. */
    virtual void expectObject(const NixStringContextElem & elem) {}

    virtual void takeExternal(const ec_value & in, Value & v);

    /** One attribute of a set that came without them. */
    virtual ec_failure askAttribute(uint64_t set, ec_text name, ec_attribute & out);

    /** Shows an error of this end. The answer stays until the end. */
    void giveError(ec_failure number, ec_error & out);

    uint32_t depth() const
    {
        return state.callDepth;
    }

    std::list<Trace> takeTraces(std::span<const ec_trace> traces);

    /** Gives the numbers back that nothing here has any more. */
    void giveBack();

    void giveErrorsBack();

    /** How often `giveBack` looked for them. */
    size_t scans = 0;

    /**
     * A question to the peer without an answer. The peer can begin its answer again, so it needs these numbers until
     * then, also if nothing here has their values any more.
     */
    struct OpenQuestion
    {
        Exchange & exchange;
        const OpenQuestion * const outer;
        const uint64_t value;
        const ec_ref argument;

        OpenQuestion(Exchange & exchange, uint64_t value, ec_ref argument = {})
            : exchange(exchange)
            , outer(std::exchange(exchange.openQuestion, this))
            , value(value)
            , argument(argument)
        {
        }

        OpenQuestion(const OpenQuestion &) = delete;

        ~OpenQuestion()
        {
            exchange.openQuestion = outer;
        }
    };

    const OpenQuestion * openQuestion = nullptr;

    std::optional<ec_ref> knownNumber(const Value & v);

    /** Whether nobody here has used a part of this value of the peer. */
    bool isFresh(const Value & v);

    /** `v`, or a copy of it in memory of the garbage collector. */
    Value * onHeap(Value & v);

    void setCore(std::unique_ptr<EvalCore> core)
    {
        state.core = std::move(core);
    }

    const ec_values * peer = nullptr;
    void * peerSelf = nullptr;
    /** nullptr if the peer is not an evaluator. */
    const ec_core * core = nullptr;
    const pid_t process = getpid();

    /** The expression of all values of the peer that are not evaluated. */
    ExprForcePeer * const exprForce;

private:
    friend struct ExprForcePeer;
    friend struct ExprCallPeer;
    friend struct LateSet;

    template<typename K, typename V>
    using RootMap =
        boost::unordered_flat_map<K, V, boost::hash<K>, std::equal_to<K>, gc_root_allocator<std::pair<const K, V>>>;

    struct Failure
    {
        std::exception_ptr exception;
        /** When the peer got it. If it comes back, it is the same exception for Nix, and gets more traces. */
        std::list<Trace> ownTraces;
        /** The ones that came back from the peer, by its numbers, and how many traces each one had. The first is no
         * copy. */
        std::unordered_map<ec_failure, std::pair<size_t, std::exception_ptr>> raised;
        /** Everything below belongs to the answer of `error`. */
        std::optional<ec_error> shown;
        std::deque<std::string> texts;
        std::vector<ec_trace> traces;
        std::vector<ec_text> suggestions;
        std::vector<int32_t> distances;
    };

    const uint32_t own, other;

    struct Cell
    {
        /** One value of the peer is one value here, because Nix compares functions by address. */
        Value * value = nullptr;
        /** The only one with this number. */
        Env * env = nullptr;
    };

    RootMap<uint64_t, Cell> cells;
    /** One set of the peer is one set here: `nix-env` finds a package that has two names by the address of its set. */
    RootMap<uint64_t, const Bindings *> sets;
    RootMap<const Bindings *, ec_ref> setNumbers;
    /** The items of long lists. Each of these numbers is in `cells`, too. */
    RootMap<Value * const *, ec_ref> listNumbers;
    boost::unordered_flat_map<uint64_t, ExprLambda *> functionsOfPeer;
    boost::unordered_flat_map<uint32_t, Symbol> names;

    /** The values whose address the peer has. */
    boost::unordered_flat_set<Value *, boost::hash<Value *>, std::equal_to<Value *>, gc_root_allocator<Value *>> given;

    /** For tests: numbers go back as often as possible. */
    static const bool isStressed;

    /** For `shouldGiveBack`. */
    size_t questions = 0;
    static constexpr size_t mostCells = 40'000, mostGiven = 100'000, mostErrors = 5'000;
    size_t nextCells = isStressed ? 0 : mostCells, nextGiven = mostGiven, nextErrors = mostErrors;
    /**
     * Inside of a question the peer cannot look at once which values it still has. Its answer comes with `release`, and
     * only then a collection here is good.
     */
    enum class Request { None, Asked, Answered } request = Request::None;

    bool isHeapLarge()
    {
#if NIX_USE_BOEHMGC
        return GC_get_heap_size() > nextHeapSize;
#else
        return false;
#endif
    }

#if NIX_USE_BOEHMGC
    const size_t firstHeapSize = GC_get_heap_size();
    size_t nextHeapSize = firstHeapSize;
#endif

    std::mutex failuresLock;
    std::unordered_map<ec_failure, Failure> failures;
    ec_failure lastFailure = 0;

    const std::shared_ptr<DeadErrors> deadErrors = std::make_shared<DeadErrors>();

    /** What the last answer points to. */
    struct
    {
        std::vector<ec_text> contexts;
        std::vector<ec_ref> items;
        std::vector<ec_attr> attrs;
        std::vector<ec_formal> formals;
        ec_function function;
    } answer;

    ec_failure keepFailure(std::exception_ptr e) noexcept;
    Failure & failure(ec_failure number);

    struct KnownError
    {
        /** How many traces came from the peer. */
        size_t count;
        std::shared_ptr<FirstError> first;
        /** An exception of this error that went back to the peer, and the traces that were new for the peer. */
        ec_failure passed = 0;
        std::vector<std::string> passedTraces = {};

        bool comesBack(const std::list<Trace> & traces) const;
    };

    std::unordered_map<ec_failure, KnownError> errorsOfPeer;

    void forgetErrors(std::span<const ec_failure> numbers);

    /** Throws an exception that went through the peer. For Nix it is the same one. */
    void raiseAgain(
        KnownError & before, const ec_error & in, ErrorInfo & info, const std::shared_ptr<const PeerFailure> & failure);

    /** Throws an error of this end that comes back from the peer. */
    [[noreturn]] void raiseOwn(Failure & failure, ec_failure number, ec_failure copyOf, std::list<Trace> && traces);

    Symbol fromName(uint32_t name);
    Env * numberEnv(Cell & cell, uint64_t id);
    /** The value of this end with a number that the peer has. */
    Value & valueOf(uint64_t id);
    void lookAtNumbers();
    bool shouldGiveBack();
    /** Whether the peer has to look which values of this end it still has. */
    bool needsMemory();
    void takeBack(std::span<const uint64_t> numbers, std::span<const ec_failure> errors);
    /** Whether a function of the peer is not the cell that has this number. */
    bool isCopy(const Value & v, const ec_ref & number);

    void takeSet(const ec_value & in, Value & v);
    const Bindings * takeAttrs(const ec_value & in);
    const Bindings * takeLateSet(const ec_value & in);
    void takeFunction(const ec_value & in, Value & v);
    void takeBuiltin(const ec_value & in, Value & v);
    ExprLambda * makeLambda(const ec_function & f, ec_pos pos);

    void giveString(Value & v, ec_value & out);
    void giveList(Value & v, ec_value & out);
    void giveSet(Value & v, ec_value & out);
    void giveLambda(ExprLambda & fun, ec_value & out);
    void giveBuiltin(Value & v, ec_value & out);
};

} // namespace nix::eval_core
