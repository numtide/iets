#include "exchange.hh"
#include "peer-expr.hh"

#include "nix/expr/eval-inline.hh"
#include "nix/store/store-api.hh"
#include "nix/util/signals.hh"

namespace nix::eval_core {

namespace {

template<typename T>
struct PeerError final : T, PeerErrorNumber
{
    PeerError(
        T && e,
        std::shared_ptr<const PeerFailure> failure,
        std::shared_ptr<FirstError> first,
        std::optional<std::string> text)
        : T(std::move(e))
        , PeerErrorNumber(std::move(failure), this->unsafeInfo().traces.size())
    {
        this->what_ = std::move(text);
        becomeFirst(std::move(first));
    }

    PeerError(const PeerError & e)
        : T(e)
        , PeerErrorNumber(e.failure, e.knownTraces)
    {
    }

    ~PeerError()
    {
        if (first)
            first->ends(std::move(this->what_), std::move(this->unsafeInfo().traces));
    }

    void becomeFirst(std::shared_ptr<FirstError> first) override
    {
        this->first = std::move(first);
        this->first->text = &this->what_;
        this->first->traces = &this->unsafeInfo().traces;
    }

    [[noreturn]] void throwClone() const override
    {
        throw PeerError(*this);
    }
};

/**
 * The most derived classes come first.
 */
ec_class classOf(const BaseError & e)
{
    auto is = [&]<typename T>(std::type_identity<T>) { return dynamic_cast<const T *>(&e) != nullptr; };
    if (is(std::type_identity<ThrownError>{}))
        return EC_THROWN;
    if (is(std::type_identity<AssertionError>{}))
        return EC_ASSERTION;
    if (is(std::type_identity<Abort>{}))
        return EC_ABORT;
    if (is(std::type_identity<TypeError>{}))
        return EC_TYPE;
    if (is(std::type_identity<UndefinedVarError>{}))
        return EC_UNDEFINED_VARIABLE;
    if (is(std::type_identity<MissingArgumentError>{}))
        return EC_MISSING_ARGUMENT;
    if (is(std::type_identity<InfiniteRecursionError>{}))
        return EC_INFINITE_RECURSION;
    if (is(std::type_identity<InvalidPathError>{}))
        return EC_INVALID_PATH;
    if (is(std::type_identity<EvalError>{}))
        return EC_EVAL;
    if (is(std::type_identity<StackOverflowError>{}))
        return EC_STACK_OVERFLOW;
    if (is(std::type_identity<IFDError>{}))
        return EC_IFD;
    if (is(std::type_identity<RecoverableEvalError>{}))
        return EC_RECOVERABLE;
    if (is(std::type_identity<EvalBaseError>{}))
        return EC_EVAL_BASE;
    if (is(std::type_identity<ParseError>{}))
        return EC_PARSE;
    if (is(std::type_identity<RestrictedPathError>{}))
        return EC_RESTRICTED_PATH;
    if (is(std::type_identity<FileNotFound>{}))
        return EC_FILE_NOT_FOUND;
    if (is(std::type_identity<Interrupted>{}))
        return EC_INTERRUPTED;
    if (is(std::type_identity<UsageError>{}))
        return EC_USAGE;
    return EC_ERROR;
}

[[noreturn]] void throwClass(
    EvalState & state,
    const ec_error & in,
    ErrorInfo && info,
    std::shared_ptr<const PeerFailure> failure,
    std::shared_ptr<FirstError> first,
    std::optional<std::string> text)
{
    auto raise = [&]<typename T> [[noreturn]] (T && e) {
        e.unsafeInfo() = std::move(info);
        throw PeerError<T>(std::move(e), std::move(failure), std::move(first), std::move(text));
    };
    switch (in.error_class) {
    case EC_EVAL_BASE:
        raise(EvalBaseError(state, ""));
    case EC_EVAL:
        raise(EvalError(state, ""));
    case EC_ASSERTION:
        raise(AssertionError(state, ""));
    case EC_THROWN:
        raise(ThrownError(state, ""));
    case EC_ABORT:
        raise(Abort(state, ""));
    case EC_TYPE:
        raise(TypeError(state, ""));
    case EC_UNDEFINED_VARIABLE:
        raise(UndefinedVarError(state, ""));
    case EC_MISSING_ARGUMENT:
        raise(MissingArgumentError(state, ""));
    case EC_INFINITE_RECURSION:
        raise(InfiniteRecursionError(state, nullptr, ""));
    case EC_STACK_OVERFLOW:
        raise(StackOverflowError(state));
    case EC_IFD:
        raise(IFDError(state, ""));
    case EC_RECOVERABLE:
        raise(RecoverableEvalError(state, ""));
    case EC_INVALID_PATH:
        /* Only the message names the path. */
        raise(InvalidPathError(state, StorePath::dummy));
    case EC_PARSE:
        raise(ParseError(""));
    case EC_RESTRICTED_PATH:
        raise(RestrictedPathError(""));
    case EC_FILE_NOT_FOUND:
        raise(FileNotFound(""));
    case EC_INTERRUPTED:
        raise(Interrupted(""));
    case EC_USAGE:
        raise(UsageError(""));
    default:
        raise(Error(""));
    }
}

Value * const * itemsOf(const Value & list)
{
    auto view = list.listView();
    return view.data();
}

} // namespace

void PeerErrorNumber::anchor() {}

const std::shared_ptr<const Pos> Exchange::asker = std::make_shared<const Pos>();

Exchange::Exchange(EvalState & state, ec_side own, ec_side other)
    : state(state)
    , exprForce(state.mem.exprs.add<ExprForcePeer>(*this))
    , own(own)
    , other(other)
{
    state.coreIsDecided = true;
}

ec_values Exchange::functions()
{
    return {
        .force =
            [](void * self, uint64_t value, ec_pos pos, uint32_t depth, ec_value * out) {
                auto & x = of(self);
                return x.answered(depth, [&] {
                    x.beginQuestion();
                    auto & v = x.valueOf(value);
                    x.state.forceValue(v, x.fromPos(pos));
                    x.give(v, *out);
                });
            },
        .call =
            [](void * self, uint64_t function, const ec_ref * argument, ec_pos pos, uint32_t depth, ec_value * out) {
                auto & x = of(self);
                return x.answered(depth, [&] {
                    auto & f = x.valueOf(function);
                    auto & value = *x.fromRef(*argument);
                    x.beginQuestion();
                    auto v = x.state.allocValue();
                    x.state.callFunction(f, value, *v, x.fromPos(pos));
                    x.state.forceValue(*v, noPos);
                    x.give(*v, *out);
                });
            },
        .look = [](void * self, uint64_t value) -> int {
            auto & v = of(self).valueOf(value);
            return v.isBlackhole() ? EC_RUNNING : v.isThunk() || v.isApp() || v.isFailed() ? EC_WAITING : EC_DONE;
        },
        .name = [](void * self, uint32_t name) { return toText(of(self).state.symbols[std::bit_cast<Symbol>(name)]); },
        .error = [](void * self, ec_failure number, ec_error * out) { of(self).giveError(number, *out); },
        .release =
            [](void * self, const uint64_t * numbers, size_t count, const ec_failure * errors, size_t errorCount) {
                of(self).takeBack(items(numbers, count), items(errors, errorCount));
            },
    };
}

std::shared_ptr<const Pos> Exchange::fromErrorPos(ec_pos pos)
{
    if (pos == EC_ASKER)
        return asker;
    auto known = fromPos(pos);
    return known ? std::make_shared<const Pos>(state.positions[known]) : nullptr;
}

ec_failure Exchange::keepFailure(std::exception_ptr e) noexcept
{
    std::lock_guard lock(failuresLock);
    failures.emplace(++lastFailure, Failure{.exception = std::move(e)});
    return lastFailure;
}

Exchange::Failure & Exchange::failure(ec_failure number)
{
    std::lock_guard lock(failuresLock);
    return failures.at(number);
}

void Exchange::giveError(ec_failure number, ec_error & out)
{
    auto & f = failure(number);
    if (f.shown) {
        out = *f.shown;
        return;
    }

    auto keep = [&](std::string s) { return toText(f.texts.emplace_back(std::move(s))); };

    out = {.error_class = EC_ERROR, .status = 1};
    try {
        std::rethrow_exception(f.exception);
    } catch (BaseError & e) {
        /* Not `info()`: it formats the message now, and then later traces are missing in it. */
        auto & info = e.unsafeInfo();
        size_t newTraces = info.traces.size();
        if (auto peerError = dynamic_cast<const PeerErrorNumber *>(&e)) {
            out.origin = peerError->failure->number;
            newTraces -= std::min(newTraces, peerError->knownTraces);
            if (auto i = errorsOfPeer.find(out.origin); i != errorsOfPeer.end()) {
                i->second.passed = number;
                i->second.passedTraces.clear();
                for (auto & trace : info.traces | std::views::take(newTraces))
                    if (auto text = trace.hint.str(); !text.empty())
                        i->second.passedTraces.push_back(std::move(text));
            }
        } else
            f.ownTraces = info.traces;
        out.error_class = classOf(e);
        out.status = info.status;
        out.is_from_expression = info.isFromExpr;
        out.text = keep(info.msg.str());
        out.pos = toErrorPos(info.pos);
        for (auto & trace : info.traces | std::views::take(newTraces))
            f.traces.push_back({
                .text = keep(trace.hint.str()),
                .pos = toErrorPos(trace.pos),
                .always = trace.print == TracePrint::Always,
            });
        for (auto & suggestion : info.suggestions.suggestions) {
            f.suggestions.push_back(keep(suggestion.suggestion));
            f.distances.push_back(suggestion.distance);
        }
    } catch (std::exception & e) {
        out.text = keep(e.what());
    } catch (...) {
        out.text = toText("unknown exception");
    }
    out.trace_count = f.traces.size();
    out.traces = f.traces.data();
    out.suggestion_count = f.suggestions.size();
    out.suggestions = f.suggestions.data();
    out.distances = f.distances.data();
    f.shown = out;
}

std::list<Trace> Exchange::takeTraces(std::span<const ec_trace> traces)
{
    std::list<Trace> res;
    for (auto & trace : traces)
        res.push_back({
            .pos = fromErrorPos(trace.pos),
            .hint = HintFmt(std::string(view(trace.text))),
            .print = trace.always ? TracePrint::Always : TracePrint::Default,
        });
    return res;
}

static void replaceLast(std::list<Trace> & traces, size_t count, std::list<Trace> && last)
{
    traces.erase(std::prev(traces.end(), count), traces.end());
    traces.splice(traces.end(), last);
}

bool Exchange::KnownError::comesBack(const std::list<Trace> & traces) const
{
    auto known = count + passedTraces.size();
    return passed && traces.size() >= known
           && std::equal(
               passedTraces.begin(), passedTraces.end(), std::prev(traces.end(), known), [](auto & text, auto & trace) {
                   return text == trace.hint.str();
               });
}

void Exchange::forgetErrors(std::span<const ec_failure> numbers)
{
    for (auto number : numbers)
        if (auto i = errorsOfPeer.find(number); i != errorsOfPeer.end() && !i->second.passed) {
            auto first = i->second.first;
            std::lock_guard guard(first->lock);
            if (!first->traces && !first->lastText && first->lastTraces.size() == i->second.count)
                errorsOfPeer.erase(i);
        }
}

void Exchange::raiseAgain(
    KnownError & before, const ec_error & in, ErrorInfo & info, const std::shared_ptr<const PeerFailure> & failure)
{
    std::exception_ptr exception;
    {
        std::lock_guard lock(failuresLock);
        auto i = failures.find(std::exchange(before.passed, 0));
        if (i == failures.end())
            return;
        exception = i->second.exception;
    }
    try {
        std::rethrow_exception(exception);
    } catch (BaseError & e) {
        auto & error = dynamic_cast<PeerErrorNumber &>(e);
        if (classOf(e) != in.error_class)
            return;
        auto count = info.traces.size();
        replaceLast(info.traces, before.count + before.passedTraces.size(), std::move(e.unsafeInfo().traces));
        if (!error.first)
            error.becomeFirst(std::make_shared<FirstError>());
        error.failure = failure;
        error.knownTraces = info.traces.size();
        e.unsafeInfo() = std::move(info);
        errorsOfPeer.insert_or_assign(failure->number, KnownError{count, error.first});
        throw;
    }
}

void Exchange::raiseOwn(Failure & failure, ec_failure number, ec_failure copyOf, std::list<Trace> && traces)
{
    traces.insert(traces.end(), failure.ownTraces.begin(), failure.ownTraces.end());
    auto count = traces.size();
    std::pair<size_t, std::exception_ptr> first;
    bool isSame;
    {
        std::lock_guard lock(failuresLock);
        isSame = failure.raised.empty();
        if (auto i = failure.raised.find(copyOf); i != failure.raised.end())
            first = i->second;
    }
    try {
        if (isSame)
            std::rethrow_exception(failure.exception);
        rethrowExceptionCopy(first.second ? first.second : failure.exception);
    } catch (BaseError & e) {
        if (first.second && first.first <= count)
            replaceLast(traces, first.first, std::list(e.unsafeInfo().traces));
        e.unsafeInfo().traces = std::move(traces);
        std::lock_guard lock(failuresLock);
        failure.raised.emplace(number, std::pair(count, std::current_exception()));
        throw;
    }
}

void Exchange::raise(ec_failure number)
{
    auto known = std::make_shared<const PeerFailure>(number, deadErrors);
    ec_error in = {};
    peer->error(peerSelf, number, &in);
    auto traces = takeTraces(items(in.traces, in.trace_count));

    if (in.origin)
        raiseOwn(failure(in.origin), number, in.copy_of, std::move(traces));

    ErrorInfo info{
        .level = lvlError,
        .msg = HintFmt(std::string(view(in.text))),
        .pos = fromErrorPos(in.pos),
        .traces = std::move(traces),
        .isFromExpr = in.is_from_expression != 0,
        .status = in.status,
    };
    for (size_t n = 0; n < in.suggestion_count; n++)
        info.suggestions.suggestions.insert({in.distances[n], std::string(view(in.suggestions[n]))});

    auto count = info.traces.size();
    std::optional<std::string> text;
    if (auto i = errorsOfPeer.find(in.copy_of); i != errorsOfPeer.end() && i->second.count <= count) {
        if (i->second.comesBack(info.traces))
            raiseAgain(i->second, in, info, known);
        auto [firstText, firstTraces] = i->second.first->copy();
        text = std::move(firstText);
        replaceLast(info.traces, i->second.count, std::move(firstTraces));
    }
    auto first = std::make_shared<FirstError>();
    errorsOfPeer.insert_or_assign(number, KnownError{count, first});
    throwClass(state, in, std::move(info), std::move(known), std::move(first), std::move(text));
}

Value * ExprPeerDefault::maybeThunk(EvalState &, Env &)
{
    return nullptr;
}

void ExprForcePeer::eval(EvalState & state, Env & env, Value & v)
{
    exchange.force(env, v);
}

void ExprCallPeer::eval(EvalState & state, Env & env, Value & v)
{
    exchange.call(*env.up, argument(state, env), v);
}

Value & ExprCallPeer::argument(EvalState & state, Env & env)
{
    if (lambda->arg)
        return *env.values[0];
    /* `callFunction` has taken the set apart. */
    auto formals = lambda->getFormals()->formals;
    auto attrs = state.buildBindings(formals.size());
    for (auto [n, formal] : enumerate(formals))
        if (env.values[n])
            attrs.insert(formal.name, env.values[n], formal.pos);
    return state.allocValue()->mkAttrs(attrs);
}

void Exchange::force(Env & env, Value & v)
{
    beginQuestion();
    OpenQuestion question(*this, numberOf(env));
    ec_value answer;
    /* An error inside of a function of Nix can go through code of the core first. */
    auto isTried = state.ignoresAssertions && !nested;
    auto failure = peer->force(peerSelf, question.value, isTried ? EC_TRY : 0, depth(), &answer);
    if (failure == EC_CAUGHT) {
        check(EC_OK);
        auto again = state.allocValue();
        again->mkThunk(&env, exprForce);
        throw IgnoredError(state, *again);
    }
    check(failure);
    take(answer, v);
    /* Two functions are equal if they are the same cell, and `env` has the number of the cell. */
    if (answer.kind == EC_FUNCTION && answer.self.side == other)
        v.mkLambda(&env, v.lambda().fun);
}

void Exchange::call(Env & function, Value & argument, Value & v)
{
    beginQuestion();
    OpenQuestion question(*this, numberOf(function), toRef(onHeap(argument)));
    ec_value answer;
    check(peer->call(peerSelf, question.value, &question.argument, 0, depth(), &answer));
    take(answer, v);
}

Env * Exchange::numberEnv(Cell & cell, uint64_t id)
{
    auto & known = cell.env;
    if (!known) {
        auto & env = state.mem.allocEnv(1);
        env.up = nullptr;
        env.values[0] = reinterpret_cast<Value *>(id);
        known = &env;
    }
    return known;
}

Symbol Exchange::fromName(uint32_t name)
{
    if (!name)
        return {};
    auto [i, isNew] = names.try_emplace(name);
    if (isNew)
        i->second = state.symbols.create(view(peer->name(peerSelf, name)));
    return i->second;
}

Value * Exchange::fromRef(const ec_ref & ref)
{
    if (ref.side == own)
        return &valueOf(ref.id);
    auto & cell = cells[ref.id];
    if (!cell.value) {
        cell.value = state.allocValue();
        cell.value->mkThunk(numberEnv(cell, ref.id), exprForce);
    }
    return cell.value;
}

void Exchange::take(const ec_value & in, Value & v)
{
    if (in.self.side == own) {
        v = valueOf(in.self.id);
        return;
    }
    switch (in.kind) {
    case EC_NULL:
        v.mkNull();
        break;
    case EC_BOOL:
        v.mkBool(in.number);
        break;
    case EC_INT:
        v.mkInt(in.number);
        break;
    case EC_FLOAT:
        v.mkFloat(in.real);
        break;
    case EC_STRING: {
        NixStringContext context;
        for (auto & elem : items(in.contexts, in.count))
            expectObject(*context.insert(NixStringContextElem::parse(view(elem))).first);
        v.mkString(view(in.text), context, state.mem);
        break;
    }
    case EC_PATH:
        v.mkPath(SourcePath{fromTree(in.tree), CanonPath(view(in.text))}, state.mem);
        break;
    case EC_LIST: {
        auto list = state.buildList(in.count);
        for (auto [n, item] : enumerate(items(in.items, in.count))) {
            if (n % 65536 == 65535)
                checkInterrupt();
            list[n] = fromRef(item);
        }
        v.mkList(list);
        if (in.count >= EC_LONG_LIST && in.self.id) {
            cells.try_emplace(in.self.id);
            listNumbers.try_emplace(itemsOf(v), in.self);
        }
        break;
    }
    case EC_SET:
        takeSet(in, v);
        break;
    case EC_FUNCTION:
        takeFunction(in, v);
        break;
    case EC_BUILTIN:
        takeBuiltin(in, v);
        break;
    case EC_EXTERNAL:
        takeExternal(in, v);
        break;
    default:
        throw Error("the evaluator core gave a value of the unknown kind %d", in.kind);
    }
}

void Exchange::takeExternal(const ec_value & in, Value & v)
{
    throw Error("the evaluator core gave a value of a plugin");
}

/** A set of the peer that came without its attributes. */
struct LateSet : LateLayer
{
    struct Known
    {
        Attr attr;
        Known * next;
    };

    /** If Nix asks for more names than this, it probably asks for most of them. */
    static constexpr uint32_t mostKnown = 64;

    Exchange & exchange;
    const uint64_t id;
    Known * known = nullptr;
    uint32_t knownCount = 0;
    const Bindings * attrs = nullptr;

    LateSet(Exchange & exchange, uint64_t id)
        : LateLayer(getOne, getAll)
        , exchange(exchange)
        , id(id)
    {
    }

    static const Attr * getOne(LateLayer & layer, Symbol name)
    {
        auto & set = static_cast<LateSet &>(layer);
        for (auto i = set.known; i && !set.attrs; i = i->next)
            if (i->attr.name == name)
                return &i->attr;
        if (set.attrs || set.knownCount == mostKnown)
            return getAll(set).get(name);

        auto & exchange = set.exchange;
        auto & state = exchange.state;
        /* Perhaps only this function has the set. */
        Exchange::OpenQuestion question(exchange, set.id);
        exchange.beginQuestion();
        ec_attribute answer;
        exchange.check(exchange.askAttribute(set.id, toText(state.symbols[name]), answer));
        if (answer.found != EC_FOUND)
            return nullptr;
        set.knownCount++;
        set.known = new (state.mem.allocBytes(sizeof(Known)))
            Known{Attr(name, exchange.fromRef(answer.value), exchange.fromPos(answer.pos)), set.known};
        return &set.known->attr;
    }

    static const Bindings & getAll(LateLayer & layer)
    {
        auto & set = static_cast<LateSet &>(layer);
        if (!set.attrs) {
            auto & exchange = set.exchange;
            Exchange::OpenQuestion question(exchange, set.id);
            exchange.beginQuestion();
            ec_value answer;
            exchange.check(exchange.peer->force(exchange.peerSelf, set.id, EC_ALL_ATTRS, exchange.depth(), &answer));
            set.attrs = exchange.takeAttrs(answer);
        }
        return *set.attrs;
    }
};

ec_failure Exchange::askAttribute(uint64_t set, ec_text name, ec_attribute & out)
{
    throw Error("the evaluator core gave a set without its attributes");
}

const Bindings * Exchange::takeAttrs(const ec_value & in)
{
    auto isOther = !in.count && in.attrs;
    auto attrs = state.buildBindings(in.count + isOther);
    for (auto & attr : items(in.attrs, in.count))
        attrs.insert(fromName(attr.name), fromRef(attr.value), fromPos(attr.pos));
    auto res = attrs.finish();
    if (in.count)
        const_cast<Bindings *>(res)->pos = fromPos(in.pos);
    return res;
}

const Bindings * Exchange::takeLateSet(const ec_value & in)
{
    auto & mem = state.mem;
    auto layer = new (mem.allocBytes(sizeof(LateSet))) LateSet(*this, in.self.id);
    return LateLayer::cover(mem.allocBytes(sizeof(Bindings)), *layer, in.count, fromPos(in.pos));
}

void Exchange::takeSet(const ec_value & in, Value & v)
{
    if (auto i = sets.find(in.self.id); in.self.id && i != sets.end()) {
        v.mkAttrs(const_cast<Bindings *>(i->second));
        return;
    }
    v.mkAttrs(in.count && !in.attrs ? takeLateSet(in) : takeAttrs(in));
    if (v.attrs() != &Bindings::emptyBindings && in.self.id) {
        sets.try_emplace(in.self.id, v.attrs());
        setNumbers.try_emplace(v.attrs(), in.self);
    }
}

ExprLambda * Exchange::makeLambda(const ec_function & f, ec_pos pos)
{
    auto & exprs = state.mem.exprs;
    auto body = exprs.add<ExprCallPeer>(*this);
    auto argument = fromName(f.argument);
    if (f.has_formals) {
        FormalsBuilder formals{.ellipsis = f.has_ellipsis != 0};
        for (auto & formal : items(f.formals, f.formal_count))
            formals.formals.push_back({
                .pos = fromPos(formal.pos),
                .name = fromName(formal.name),
                .def = formal.has_default ? exprs.add<ExprPeerDefault>() : nullptr,
            });
        std::ranges::sort(formals.formals, {}, &Formal::name);
        body->lambda = exprs.add<ExprLambda>(state.positions, exprs.alloc, fromPos(pos), argument, formals, body);
    } else
        body->lambda = exprs.add<ExprLambda>(fromPos(pos), argument ? argument : state.symbols.create("x"), body);
    if (f.name)
        body->lambda->setName(fromName(f.name));
    if (f.doc_begin)
        body->lambda->setDocComment({fromPos(f.doc_begin), fromPos(f.doc_end)});
    return body->lambda;
}

void Exchange::takeFunction(const ec_value & in, Value & v)
{
    auto & lambda = functionsOfPeer[in.function->code];
    if (!lambda)
        lambda = makeLambda(*in.function, in.pos);
    v.mkLambda(numberEnv(cells[in.self.id], in.self.id), lambda);
}

Value * Exchange::findBuiltin(std::string_view name)
{
    if (auto attr = state.getBuiltins().attrs()->get(state.symbols.create(name)))
        return attr->value;
    if (auto v = get(state.internalPrimOps, name))
        return *v;
    return nullptr;
}

void Exchange::takeBuiltin(const ec_value & in, Value & v)
{
    auto name = view(in.text);
    auto builtin = findBuiltin(name);
    if (!builtin || !builtin->isPrimOp())
        throw Error("the evaluator core gave the unknown builtin '%s'", name);
    v = *builtin;
    for (auto & item : items(in.items, in.count)) {
        auto left = state.allocValue();
        *left = v;
        v.mkPrimOpApp(left, fromRef(item));
    }
    /* This end does not use the number of a builtin, but it has to go back. */
    if (in.self.id)
        cells.try_emplace(in.self.id);
}

std::optional<ec_ref> Exchange::knownNumber(const Value & v)
{
    if (v.isThunk()) {
        if (v.thunk().expr == exprForce)
            return ec_ref{.id = numberOf(*v.thunk().env), .side = other};
    } else if (v.isLambda()) {
        if (dynamic_cast<ExprCallPeer *>(v.lambda().fun->body))
            return ec_ref{.id = numberOf(*v.lambda().env), .side = other};
    } else if (v.type</*invalidIsThunk=*/true>() == nAttrs) {
        if (auto i = setNumbers.find(v.attrs()); i != setNumbers.end())
            return i->second;
    } else if (v.type</*invalidIsThunk=*/true>() == nList && v.listSize() >= EC_LONG_LIST) {
        if (auto i = listNumbers.find(itemsOf(v)); i != listNumbers.end())
            return i->second;
    }
    return std::nullopt;
}

bool Exchange::isFresh(const Value & v)
{
    if (v.type</*invalidIsThunk=*/true>() == nList)
        return v.listSize() && v.listView()[0]->isThunk();
    if (v.type</*invalidIsThunk=*/true>() != nAttrs)
        return v.isThunk();
    auto & set = *v.attrs();
    if (auto layer = LateLayer::under(set); layer && !static_cast<const LateSet *>(layer)->attrs)
        return true;
    return !set.empty() && set.begin()->value->isThunk();
}

ec_ref Exchange::toRef(Value * v)
{
    auto number = knownNumber(*v);
    if (number && !(v->isLambda() && isCopy(*v, *number)))
        return *number;
    given.insert(v);
    return {.id = reinterpret_cast<uint64_t>(v), .side = own};
}

bool Exchange::isCopy(const Value & v, const ec_ref & number)
{
    auto cell = cells.find(number.id);
    return cell == cells.end() || cell->second.value != &v;
}

Value * Exchange::onHeap(Value & v)
{
#if NIX_USE_BOEHMGC
    if (GC_base(&v))
        return &v;
#endif
    return &(*state.allocValue() = v);
}

void Exchange::give(Value & v, ec_value & out)
{
    out = {};
    switch (v.type()) {
    case nNull:
        out.kind = EC_NULL;
        break;
    case nBool:
        out.kind = EC_BOOL;
        out.number = v.boolean();
        break;
    case nInt:
        out.kind = EC_INT;
        out.number = v.integer().value;
        break;
    case nFloat:
        out.kind = EC_FLOAT;
        out.real = v.fpoint();
        break;
    case nString:
        giveString(v, out);
        break;
    case nPath:
        out.kind = EC_PATH;
        out.tree = toTree(*v.pathAccessor());
        out.text = toText(v.pathStrView());
        break;
    case nList:
        giveList(v, out);
        break;
    case nAttrs:
        giveSet(v, out);
        break;
    case nFunction:
        if (v.isLambda())
            giveLambda(*v.lambda().fun, out);
        else
            giveBuiltin(v, out);
        /* The peer calls its own function itself, also if `v` is a copy. */
        if (auto number = knownNumber(v))
            out.self = *number;
        else
            out.self = toRef(onHeap(v));
        break;
    case nExternal:
        out.kind = EC_EXTERNAL;
        out.self = toRef(onHeap(v));
        break;
    case nThunk:
    case nFailed:
        unreachable();
    }
}

void Exchange::giveString(Value & v, ec_value & out)
{
    out.kind = EC_STRING;
    out.text = toText(v.string_view());
    answer.contexts.clear();
    if (auto context = v.context())
        for (auto elem : *context)
            answer.contexts.push_back(toText(elem->view()));
    out.count = answer.contexts.size();
    out.contexts = answer.contexts.data();
}

void Exchange::giveList(Value & v, ec_value & out)
{
    out.kind = EC_LIST;
    out.self = toRef(onHeap(v));
    answer.items.clear();
    for (auto item : v.listView())
        answer.items.push_back(toRef(item));
    out.count = answer.items.size();
    out.items = answer.items.data();
}

void Exchange::giveSet(Value & v, ec_value & out)
{
    out.kind = EC_SET;
    out.self = toRef(onHeap(v));
    auto isEmptyConstant = v.attrs() == &Bindings::emptyBindings;
    if (!isEmptyConstant)
        setNumbers.try_emplace(v.attrs(), out.self);
    out.pos = toPos(v.attrs()->pos);
    answer.attrs.clear();
    for (auto & attr : *v.attrs())
        answer.attrs.push_back({.name = attr.name.getId(), .pos = toPos(attr.pos), .value = toRef(attr.value)});
    out.count = answer.attrs.size();
    static constexpr ec_attr nothing{};
    out.attrs = isEmptyConstant ? nullptr : answer.attrs.empty() ? &nothing : answer.attrs.data();
}

void Exchange::giveLambda(ExprLambda & fun, ec_value & out)
{
    out.kind = EC_FUNCTION;
    out.pos = toPos(fun.pos);
    answer.formals.clear();
    auto formals = fun.getFormals();
    if (formals)
        for (auto & formal : formals->lexicographicOrder(state.symbols))
            answer.formals.push_back({
                .name = formal.name.getId(),
                .has_default = formal.def != nullptr,
                .pos = toPos(formal.pos),
            });
    answer.function = {
        .code = reinterpret_cast<uint64_t>(&fun),
        .name = fun.name.getId(),
        .argument = fun.arg.getId(),
        .has_formals = formals.has_value(),
        .has_ellipsis = formals && formals->ellipsis,
        .formal_count = answer.formals.size(),
        .formals = answer.formals.data(),
        .doc_begin = toPos(fun.docComment.begin),
        .doc_end = toPos(fun.docComment.end),
    };
    out.function = &answer.function;
}

void Exchange::giveBuiltin(Value & v, ec_value & out)
{
    answer.items.clear();
    auto f = &v;
    for (; f->isPrimOpApp(); f = f->primOpApp().left)
        answer.items.push_back(toRef(f->primOpApp().right));
    std::ranges::reverse(answer.items);

    auto primOp = f->primOp();
    auto known = findBuiltin(primOp->name);
    if (known && known->isPrimOp() && known->primOp() == primOp) {
        out.kind = EC_BUILTIN;
        out.text = toText(primOp->name);
        out.count = answer.items.size();
        out.items = answer.items.data();
        return;
    }
    /* A function that a user of the C API made. It has no name in `builtins`, but the peer can call it. */
    out.kind = EC_FUNCTION;
    answer.function = {
        .code = reinterpret_cast<uint64_t>(primOp),
        .name = state.symbols.create(primOp->name).getId(),
    };
    out.function = &answer.function;
}

} // namespace nix::eval_core
