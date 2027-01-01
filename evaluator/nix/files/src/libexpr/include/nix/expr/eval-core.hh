#pragma once
///@file

#include "nix/expr/eval.hh"

#include <memory>
#include <span>

namespace nix {

/**
 * An error whose catcher does not look at it, so it has no text. If somebody uses a failed value again and looks at its
 * error, the core gives the real one. No value of Nix is evaluated again for that: it can print something, or take long.
 */
class IgnoredError final : public CloneableError<IgnoredError, AssertionError>
{
    void anchor() override;

public:
    /** The value of the core that failed, as a thunk. */
    const RootValue thunk;
    /** Where Nix asked for it. */
    std::optional<PosIdx> pos;

    IgnoredError(EvalState & state, Value & thunk)
        : CloneableError(state, "")
        , thunk(allocRootValue(&thunk))
    {
    }

    /** The same object, which lives as long as `e`, or nothing if `e` is another error. */
    static const IgnoredError * from(const std::exception_ptr & e);
};

/**
 * Another evaluator in this process (see `eval_core.h`). Nix gives it the files, and gets ordinary values of the
 * `EvalState`. Everything else, such as `--expr` and lines of the repl, stays in the evaluator of Nix.
 */
class EvalCore
{
    /* VTable anchor to avoid weak linkage of the vtable. */
    virtual void anchor();

public:
    virtual ~EvalCore() = default;

    enum struct Mode {
        /** One thread, in the order of Nix. It is the only mode for a program that says nothing. */
        InOrder,
        /** Several threads. Sometimes this mode cannot go on, and then the program begins again. */
        Parallel,
        /** Only the evaluator of Nix. */
        Off,
    };

    /**
     * While it exists, somebody catches each `AssertionError` of a value and does not look at it. Then the core does not
     * have to find its text.
     */
    class IgnoreAssertions
    {
#if NIX_USE_EVAL_CORE
        EvalState & state;
        const bool before;

    public:
        IgnoreAssertions(EvalState & state, bool ignores = true)
            : state(state)
            , before(std::exchange(state.ignoresAssertions, state.ignoresAssertions || ignores))
        {
        }

        ~IgnoreAssertions()
        {
            state.ignoresAssertions = before;
        }
#else
    public:
        IgnoreAssertions(EvalState &, bool = true) {}
#endif
        IgnoreAssertions(const IgnoreAssertions &) = delete;
    };

#if NIX_USE_EVAL_CORE
    /**
     * How the program begins again, which it can do as long as the user could not see that.
     */
    struct Restart
    {
        virtual ~Restart();
        virtual bool isPossible() = 0;
        /** It returns only if this is not possible. */
        virtual void begin(Mode next, const std::string & why) = 0;
    };

    /**
     * What the program allows. This is for before the evaluation.
     *
     * @param restart nullptr if the program cannot begin again.
     */
    static void configure(Mode mode, std::unique_ptr<Restart> restart);

    /**
     * Evaluates a file with the core, and starts the core for the first one.
     *
     * @return false if this file is for the evaluator of Nix.
     */
    static bool evalFile(EvalState & state, const SourcePath & path, Value & v);

    /**
     * Ends the core now, because this process becomes another program: only then the core keeps its compiled code.
     * Nobody may use a value of the core after that.
     */
    static void endBeforeExec();

    /** nullptr if no core has started. */
    static EvalCore * get(EvalState & state)
    {
        return state.core.get();
    }
#else
    static bool evalFile(EvalState &, const SourcePath &, Value &)
    {
        return false;
    }

    static void endBeforeExec() {}

    static constexpr EvalCore * get(EvalState &)
    {
        return nullptr;
    }
#endif

    /** Files can have changed. */
    virtual void forgetFiles() = 0;

    /** The repl can switch traces on and off. */
    virtual void settingsChanged() = 0;

    /** In read-only mode no store has the derivations of the core, but Nix needs their hashes. */
    virtual void needDerivation(const StorePath & path) = 0;

    /** Returns when the store has all that the core made. */
    virtual void finishWriting() = 0;

    /** For printers, which do not evaluate: if the core has evaluated `v`, take the result. */
    virtual void look(Value & v) = 0;

    struct JSONText
    {
        /** Without white space. "" if only the evaluator of Nix can make the text, also those of all parts. */
        std::string text;
        /** The first string that is not UTF-8, or "". Then `text` is what the JSON library writes before its error. */
        std::string wrong;
    };

    /**
     * `printValueAsJSON` with `strict`.
     *
     * @return nothing if `v` is not a value of the core, although parts of it can be one.
     */
    virtual std::optional<JSONText>
    printAsJSON(Value & v, PosIdx pos, NixStringContext & context, bool copyToStore) = 0;

    /**
     * The text of `PackageInfo::queryMetaJSON`.
     *
     * @return nothing if Nix has to look at one attribute after the other, for example because of an error.
     */
    virtual std::optional<std::string> printMeta(Value & meta) = 0;

    struct Soon
    {
        Value * value;
        /** Each leads from `value` to something that the program needs: see `pathOf`. Without a path, that is `value`. */
        std::span<const std::string> paths = {};
    };

    /** The names of some attributes, one inside of the other. */
    static std::string pathOf(std::span<const std::string_view> names);

    enum struct Need {
        /** The outermost level. */
        Value,
        /** Also the path of the derivation, if it is one. */
        Derivation,
        /** All that `printValueAsJSON` needs. */
        JSON,
        /**
         * The outermost level of many small values, such as packages. Only here can one have several paths. An error of one
         * does not end this, and no later call does: the parts of one of them come first, and then the others go on.
         */
        Small,
    };

    /**
     * The program evaluates all of these after the return, in this order, if none of them fails. So other threads of the core
     * begin with them. Nobody can see what they do before the program itself asks for it. A later call ends this.
     */
    virtual void soon(std::span<const Soon> values, Need need) = 0;

    /**
     * The same for all parts of `v`, in the order of the names. If `v` is no set and no list, or if a printer takes only its
     * `outPath`, this does nothing.
     */
    virtual void partsSoon(Value & v, Need need) = 0;

    /** The same for the attributes of a set, in the order of `attrs`, if there is a core. */
    static void attrsSoon(EvalState & state, const Bindings & attrs, std::span<const std::string> paths, Need need);

    /** The same place in a source that the parser of Nix has read: only this parser keeps the comments of attributes.
     */
    virtual PosIdx placeInNix(PosIdx pos) = 0;

    /** The current exception happened while somebody asked for a value of the core at `pos`. */
    virtual void placeAsker(PosIdx pos) = 0;

protected:
    virtual bool evalFile(const SourcePath & path, Value & v) = 0;
};

} // namespace nix
