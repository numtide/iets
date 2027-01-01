#include "cache.hh"
#include "exchange.hh"
#include "peer-expr.hh"
#include "start.hh"
#include "writer.hh"

#include "nix/expr/eval-settings.hh"
#include "nix/fetchers/filtering-source-accessor.hh"
#include "nix/store/derivation/aterm.hh"
#include "nix/store/derivation/masked.hh"
#include "nix/store/derivations.hh"
#include "nix/store/local-fs-store.hh"
#include "nix/store/store-api.hh"
#include "nix/util/experimental-features.hh"
#include "nix/util/logging.hh"
#include "nix/util/memory-source-accessor.hh"
#include "nix/util/mounted-source-accessor.hh"
#include "nix/util/signals.hh"
#include "nix/util/terminal.hh"
#include "nix/util/users.hh"

#include <boost/unordered/concurrent_flat_map.hpp>

#include <deque>

#include <unistd.h>

namespace nix::eval_core {

namespace {

/** The trees that both sides can name. All other trees belong to Nix. */
enum : uint32_t { rootTree, corepkgsTree };

/**
 * The end of Nix. All functions of `ec_host` are here.
 */
class Bridge final : public EvalCore, public Exchange
{
public:
    Bridge(EvalState & state)
        : Exchange(state, EC_HOST, EC_CORE)
        , writer(state)
    {
    }

    ~Bridge() override;

    /** @return why there is no core, or nothing if it runs. */
    std::optional<std::string> open();
    void end();

    bool evalFile(const SourcePath & path, Value & v) override;
    void forgetFiles() override;
    void settingsChanged() override;
    void needDerivation(const StorePath & path) override;
    void finishWriting() override;
    void look(Value & v) override;
    std::optional<JSONText>
    printAsJSON(Value & v, PosIdx pos, NixStringContext & context, bool copyToStore) override;
    std::optional<std::string> printMeta(Value & meta) override;
    void soon(std::span<const Soon> values, Need need) override;
    void partsSoon(Value & v, Need need) override;
    void placeAsker(PosIdx pos) override;
    PosIdx placeInNix(PosIdx pos) override;

protected:
    void check(ec_failure number) override;
    PosIdx fromPos(ec_pos pos) override;
    ec_pos toPos(PosIdx pos) override;
    std::shared_ptr<const Pos> fromErrorPos(ec_pos pos) override;
    ec_pos toErrorPos(const std::shared_ptr<const Pos> & pos) override;
    ref<SourceAccessor> fromTree(uint32_t tree) override;
    uint32_t toTree(SourceAccessor & accessor) override;
    void expectObject(const NixStringContextElem & elem) override;
    ec_failure askAttribute(uint64_t set, ec_text name, ec_attribute & out) override;

private:
    ec_host host;
    Writer writer;
    CodeCache cache;
    std::unique_ptr<InterruptCallback> onInterrupt;
    bool isInOrder = true;
    /** The core cannot answer any more, but its values exist. */
    bool isDead = false;

    boost::unordered_flat_map<uint32_t, PosTable::Origin> origins;
    /** The files of the core that the parser of Nix has read, too, and their first places there. */
    std::map<uint32_t, PosIdx> parsedByNix;
    /** Files that are not in the file system of the evaluation. The core knows only their names. */
    std::map<std::string, SourcePath, std::less<>> textFiles;
    std::vector<ref<SourceAccessor>> otherTrees;
    /** Their numbers count down from the last one that a `PosIdx` can have. */
    std::vector<std::shared_ptr<const Pos>> errorPlaces;
    /** Many errors have the same places. */
    std::map<Pos, uint32_t> knownErrorPlaces;

    struct
    {
        size_t files = 0, refused = 0, questions = 0;
        std::atomic<size_t> types = 0, reads = 0, lists = 0;
    } counts;

    static Bridge & of(void * self)
    {
        return static_cast<Bridge &>(Exchange::of(self));
    }

    void setFunctions();
    void setMembersForAnyThread();
    void setMembersForAskingThread();

    uint32_t flags();
    std::vector<ec_builtin> describeBuiltins();

    void shareNames();
    std::string_view baseNameOf(std::string_view path);
    Object fromObject(const ec_object & in);
    void accept(Object object);
    StorePath acceptChanging(Object object);
    void need(const StorePath & path);
    void waitForObject(const CanonPath & path);
    void message(const ec_message & message);
    void references(StorePath path, uint32_t & isValid, fun<void(const StorePath &)> put);
    std::optional<std::string> locate(const CanonPath & folder);
    void builtin(std::string_view name, PosIdx pos, std::span<const ec_ref> arguments, ec_value & out);
    std::string realise(std::string_view text, std::span<const ec_text> contexts);

    /** As `look`, but @return true for a value that only an answer of the core can show. */
    bool isLate(Value & v);
    void tryAgain(Mode next, const std::string & why);
    [[noreturn]] void cannotGoOn(const ec_error & why);
};

/** The one that has a core. */
Bridge * running = nullptr;

uint32_t typeOf(const SourceAccessor::Stat & stat)
{
    switch (stat.type) {
    case SourceAccessor::tRegular:
        return stat.isExecutable ? EC_EXECUTABLE : EC_REGULAR;
    case SourceAccessor::tDirectory:
        return EC_FOLDER;
    case SourceAccessor::tSymlink:
        return EC_LINK;
    case SourceAccessor::tChar:
    case SourceAccessor::tBlock:
    case SourceAccessor::tSocket:
    case SourceAccessor::tFifo:
    case SourceAccessor::tUnknown:
        return EC_SPECIAL;
    }
    unreachable();
}

void Bridge::setMembersForAnyThread()
{
    host.type = [](void * self, ec_text path, uint32_t * out) {
        auto & b = of(self);
        b.counts.types++;
        return b.guarded([&] {
            CanonPath file(view(path));
            b.waitForObject(file);
            auto stat = b.state.rootFS->maybeLstat(file);
            *out = stat ? typeOf(*stat) : EC_MISSING;
        });
    };
    host.read = [](void * self, ec_text path, uint64_t most, uint64_t * size, void * to, ec_put put) {
        auto & b = of(self);
        b.counts.reads++;
        return b.guarded([&] {
            CanonPath file(view(path));
            b.waitForObject(file);
            auto & files = *b.state.rootFS;
            if (most == EC_LINK_TEXT) {
                auto target = files.readLink(file);
                *size = target.size();
                put(to, toText(target));
                return;
            }
            auto stat = files.maybeLstat(file);
            if (stat && stat->fileSize && *stat->fileSize > most) {
                *size = *stat->fileSize;
                return;
            }
            LambdaSink sink([&](std::string_view part) {
                if (*size <= most)
                    put(to, toText(part));
            });
            files.readFile(file, sink, [&](uint64_t bytes) { *size = bytes; });
        });
    };
    host.list = [](void * self, ec_text path, void * to, ec_put_entry put) {
        auto & b = of(self);
        b.counts.lists++;
        return b.guarded([&] {
            CanonPath folder(view(path));
            if (folder.abs() == b.state.store->storeDir)
                b.writer.wait();
            else
                b.waitForObject(folder);
            for (auto & [name, type] : b.state.rootFS->readDirectory(folder))
                put(to, toText(name), type ? typeOf({.type = *type}) : EC_UNKNOWN);
        });
    };
    host.locate = [](void * self, ec_text folder, void * to, ec_put put) {
        auto & b = of(self);
        return b.guarded([&] {
            if (auto real = b.locate(CanonPath(view(folder)))) {
                put(to, toText(*real));
                if (b.state.rootFS.dynamic_pointer_cast<AllowListSourceAccessor>())
                    put(to, {});
            }
        });
    };
    host.memory = [](void *, ec_memory * out) {
        auto [free, most] = freeMemory().value_or(FreeMemory{.free = ~0ull, .most = ~0ull});
        *out = {.free = free, .most = most, .can_end = restart() && restart()->isPossible()};
    };
    host.references = [](void * self, ec_text path, uint32_t * isValid, void * to, ec_put put) {
        auto & b = of(self);
        return b.guarded([&] {
            auto & store = *b.state.store;
            b.references(store.parseStorePath(view(path)), *isValid, [&](const StorePath & reference) {
                put(to, toText(store.printStorePath(reference)));
            });
        });
    };
    host.add = [](void * self, const ec_object * in, void * to, ec_put put) {
        auto & b = of(self);
        try {
            auto object = b.fromObject(*in);
            auto path = object.path;
            /* If a source changes before the writer reads it, a new start helps. */
            auto isSure = object.isText() || (restart() && restart()->isPossible());
            if (in->is_early && isSure)
                b.writer.keep(std::move(object));
            else if (in->is_early)
                put(to, {});
            else if (isSure)
                b.accept(std::move(object));
            else if (auto now = b.acceptChanging(std::move(object)); now != path)
                put(to, toText(b.state.store->printStorePath(now)));
        } catch (...) {
            b.writer.fail();
        }
        return EC_OK;
    };
    if (cache.isOpen())
        host.recall = [](void * self, const unsigned char * key, uint64_t offset, void * to, size_t size) {
            return of(self).cache.recall(key, offset, to, size);
        };
    host.known = [](void * self, ec_text source, uint32_t kind, unsigned char * hash) {
        try {
            auto known = knownHash(of(self).state, CanonPath(view(source)), Object::Kind(kind - 1));
            if (known)
                std::copy_n(known->hash, known->hashSize, hash);
            return int(known.has_value());
        } catch (...) {
            /* `Writer::show` gives the same error. */
            return 0;
        }
    };
    host.need = [](void * self, ec_text path) {
        auto & b = of(self);
        try {
            b.need(StorePath(b.baseNameOf(view(path))));
        } catch (...) {
            b.writer.fail();
        }
    };
}

/**
 * For Nix, the store has a derivation as soon as an expression knows its path.
 */
void Bridge::waitForObject(const CanonPath & path)
{
    if (!state.store->isInStore(path.abs()))
        return;
    auto object = path.abs().substr(0, path.abs().find('/', state.store->storeDir.size() + 1));
    auto isThere = [&] {
        try {
            return state.rootFS->maybeLstat(CanonPath(object)).has_value();
        } catch (RestrictedPathError &) {
            return true;
        } catch (InvalidPath &) {
            return false;
        }
    };
    if (isDerivation(path.abs()) || !isThere())
        writer.wait();
    if (!writer.hasLost())
        return;
    if (auto storePath = state.store->maybeParseStorePath(object))
        writer.expect(*storePath);
}

void Bridge::expectObject(const NixStringContextElem & elem)
{
    std::visit(
        overloaded{
            [&](const NixStringContextElem::Opaque & o) { writer.expect(o.path); },
            [&](const NixStringContextElem::DrvDeep & d) { writer.expect(d.drvPath); },
            [&](const NixStringContextElem::Built & b) { writer.expect(b.drvPath->getBaseStorePath()); },
        },
        elem.raw);
}

ec_failure Bridge::askAttribute(uint64_t set, ec_text name, ec_attribute & out)
{
    if (!core)
        throw Error("the evaluator core has ended");
    return core->attribute(core->self, set, name, 0, depth(), &out);
}

std::optional<std::string> Bridge::locate(const CanonPath & folder)
{
    auto allowed = state.rootFS.dynamic_pointer_cast<AllowListSourceAccessor>();
    if (state.settings.pureEval || (state.settings.restrictEval && !allowed)
        || (allowed && !allowed->isAllowedBelow(folder)))
        return std::nullopt;
    auto store = state.store.dynamic_pointer_cast<LocalFSStore>();
    auto path = state.store->maybeParseStorePath(folder.abs());
    if (!store || !path || state.storeFS->getMount(folder))
        return std::nullopt;
    auto real = store->toRealPath(*path);
    if (!pathExists(real))
        return std::nullopt;
    return real.string();
}

void Bridge::references(StorePath path, uint32_t & isValid, fun<void(const StorePath &)> put)
{
    isValid = true;
    if (state.storeFS->getMount(CanonPath(state.store->printStorePath(path)))) {
        if (!state.settings.isReadOnly())
            writer.withStore([&] { isValid = state.store->isValidPath(path) ? 1 : 2; });
        return;
    }

    if (writer.withUnwritten(path, put))
        return;

    auto ask = [&] {
        isValid = state.store->isValidPath(path);
        if (isValid)
            for (auto & reference : state.store->queryPathInfo(path)->references)
                put(reference);
    };
    writer.withStore(ask);
    if (!isValid) {
        /* It can be an object that the store does not have yet. */
        writer.wait();
        writer.withStore(ask);
    }
}

/** As `parseStorePath`, which works on a path of the file system: the time of this is visible in a large evaluation. */
std::string_view Bridge::baseNameOf(std::string_view path)
{
    auto & folder = state.store->storeDir;
    if (path.size() > folder.size() && path.starts_with(folder) && path[folder.size()] == '/')
        if (auto name = path.substr(folder.size() + 1); name.find('/') == name.npos)
            return name;
    throw BadStorePath("path '%s' is not in the Nix store", path);
}

Object Bridge::fromObject(const ec_object & in)
{
    static_assert(
        int(Object::Kind::Derivation) + 1 == EC_DERIVATION && int(Object::Kind::Text) + 1 == EC_TEXT
        && int(Object::Kind::Tree) + 1 == EC_TREE && int(Object::Kind::Flat) + 1 == EC_FLAT);
    Object object{
        .kind = Object::Kind(in.kind - 1),
        .path = StorePath(baseNameOf(view(in.path))),
        .text = std::string(view(in.text)),
        .source = CanonPath(view(in.source)),
        .sourceSize = in.source_size,
    };
    if (in.source_hash.size) {
        object.sourceHash.emplace(HashAlgorithm::SHA256);
        assert(in.source_hash.size == object.sourceHash->hashSize);
        std::ranges::copy(view(in.source_hash), object.sourceHash->hash);
    }
    if (in.masked_kind) {
        assert(in.masked.size == object.masked.hash.size());
        object.masked.kind = MaskedInput::Kind(in.masked_kind);
        std::ranges::copy(view(in.masked), object.masked.hash.begin());
    }
    std::vector<std::string_view> references;
    references.reserve(in.reference_count);
    for (auto & reference : items(in.references, in.reference_count))
        references.push_back(baseNameOf(view(reference)));
    object.references.set(std::move(references));
    if (in.is_filtered) {
        object.kept.emplace();
        for (auto & path : items(in.kept, in.kept_count))
            object.kept->emplace(view(path));
    }
    return object;
}

void Bridge::accept(Object object)
{
    if (object.kind != Object::Kind::Derivation)
        state.allowPath(object.path);
    writer.add(std::move(object));
}

/** As `accept`, but at once. Returns the path of what the store has now. */
StorePath Bridge::acceptChanging(Object object)
{
    auto path = writer.addAtOnce(std::move(object));
    state.allowPath(path);
    return path;
}

void Bridge::need(const StorePath & path)
{
    auto object = writer.takeKept(path);
    if (!object)
        return;
    object->references.forEach([&](const StorePath & reference) { need(reference); });
    accept(std::move(*object));
}

void Bridge::setMembersForAskingThread()
{
    host.message = [](void * self, const ec_message * message) { of(self).message(*message); };
    host.builtin = [](void * self,
                      ec_text name,
                      ec_pos pos,
                      const ec_ref * arguments,
                      size_t count,
                      uint32_t depth,
                      ec_value * out) {
        auto & b = of(self);
        return b.answered(depth, [&] { b.builtin(view(name), b.fromPos(pos), items(arguments, count), *out); });
    };
    host.realise = [](void * self, ec_text text, const ec_text * contexts, size_t count, void * to, ec_put put) {
        auto & b = of(self);
        return b.guarded([&] { put(to, toText(b.realise(view(text), items(contexts, count)))); });
    };
    host.place = [](void * self, ec_pos pos, void * to, ec_put put, uint32_t * line, uint32_t * column) {
        auto & b = of(self);
        auto known = b.fromErrorPos(pos);
        auto place = known ? *known : Pos();
        *line = place.line;
        *column = place.column;
        if (auto path = std::get_if<SourcePath>(&place.origin))
            put(to, toText(path->path.abs()));
    };
    if (cache.isOpen())
        host.keep = [](void * self, const unsigned char * key, void * from, int (*write)(void *, void *, ec_put)) {
            /* The user wants the end now. */
            if (!getInterrupted())
                of(self).cache.keep(key, from, write);
        };
#if NIX_USE_BOEHMGC
    host.aside = [](void *, void (*run)(void *), void * state) {
        auto call = std::pair(run, state);
        GC_do_blocking(
            [](void * call) -> void * {
                auto & [run, state] = *static_cast<std::pair<void (*)(void *), void *> *>(call);
                run(state);
                return nullptr;
            },
            &call);
    };
#endif
    host.file = [](void * self, ec_text path, uint32_t depth, ec_value * out) {
        auto & b = of(self);
        return b.answered(depth, [&] {
            auto v = b.state.allocValue();
            b.state.evalFile({b.state.rootFS, CanonPath(view(path))}, *v);
            b.give(*v, *out);
        });
    };
}

void Bridge::message(const ec_message & in)
{
    /* Nix fails when it writes, so this message does not come. */
    if (writer.wait())
        return;
    auto text = view(in.text);
    switch (in.kind) {
    case EC_TRACE:
        printError("trace: %1%", text);
        break;
    case EC_WARNING:
        if (!in.pos && !in.trace_count) {
            logger->warn(std::string(text));
            break;
        }
        logWarning({
            .level = lvlWarn,
            .msg = HintFmt(std::string(text)),
            .pos = fromErrorPos(in.pos),
            .traces = takeTraces(items(in.traces, in.trace_count)),
        });
        break;
    case EC_EVALUATION_WARNING:
        /* As in `prim_warn`. */
        logWarning({
            .level = lvlWarn,
            .msg = HintFmt(std::string(text)),
            .isFromExpr = true,
            .noIndent = text.starts_with("\n"),
        });
        break;
    }
}

void Bridge::builtin(std::string_view name, PosIdx pos, std::span<const ec_ref> arguments, ec_value & out)
{
    auto function = findBuiltin(name);
    if (!function || !function->isPrimOp() || function->primOp()->arity != arguments.size())
        throw Error("the evaluator core called the unknown builtin '%s'", name);
    /* These two need the store only for a context, see `EvalState::realiseContext`. */
    if (name != "findFile" && name != "getEnv")
        finishWriting();
    Writer::Pause pause(writer);

    ValueVector args;
    for (auto & argument : arguments)
        args.push_back(fromRef(argument));
    beginQuestion();
    auto v = state.allocValue();
    function->primOp()->impl(state, CallSite{pos}, args.data(), *v);
    state.forceValue(*v, pos);
    give(*v, out);
}

std::string Bridge::realise(std::string_view text, std::span<const ec_text> contexts)
{
    finishWriting();
    Writer::Pause pause(writer);
    NixStringContext context;
    for (auto & elem : contexts)
        expectObject(*context.insert(NixStringContextElem::parse(view(elem))).first);
    return rewriteStrings(std::string(text), state.realiseContext(context));
}

/** An error can go to the core and come back, with traces that Nix added. */
ec_pos Bridge::toErrorPos(const std::shared_ptr<const Pos> & pos)
{
    if (!pos || pos == asker || !*pos)
        return 0;
    auto [i, isNew] = knownErrorPlaces.try_emplace(*pos, uint32_t(-errorPlaces.size() - 1));
    if (isNew)
        errorPlaces.push_back(pos);
    return EC_HOST_POS | i->second;
}

std::shared_ptr<const Pos> Bridge::fromErrorPos(ec_pos pos)
{
    size_t fromEnd = uint32_t(-uint32_t(pos));
    if (pos & EC_HOST_POS && fromEnd <= errorPlaces.size())
        return errorPlaces[fromEnd - 1];
    return Exchange::fromErrorPos(pos);
}

PosIdx Bridge::fromPos(ec_pos pos)
{
    if (pos == 0 || pos == EC_ASKER)
        return noPos;
    if (pos & EC_HOST_POS)
        return std::bit_cast<PosIdx>(uint32_t(pos));

    uint32_t file = pos >> 32;
    auto i = origins.find(file);
    if (i == origins.end()) {
        ec_text name;
        size_t size;
        core->source(core->self, file, &name, &size);
        auto path = [&] {
            if (view(name).starts_with("/"))
                return SourcePath{state.rootFS, CanonPath(view(name))};
            auto text = textFiles.find(view(name));
            return text == textFiles.end() ? state.derivationInternal : text->second;
        };
        /* The end of the file is a place, too, and an origin without bytes has the places of the next one. */
        i = origins.emplace(file, state.positions.addOrigin(path(), size + 1)).first;
    }
    return state.positions.add(i->second, uint32_t(pos));
}

ec_pos Bridge::toPos(PosIdx pos)
{
    return pos ? EC_HOST_POS | std::bit_cast<uint32_t>(pos) : 0;
}

ref<SourceAccessor> Bridge::fromTree(uint32_t tree)
{
    if (tree == rootTree)
        return state.rootFS;
    if (tree == corepkgsTree)
        return state.corepkgsFS;
    return otherTrees.at(tree - corepkgsTree - 1);
}

uint32_t Bridge::toTree(SourceAccessor & accessor)
{
    if (&accessor == &*state.rootFS)
        return rootTree;
    if (&accessor == &static_cast<SourceAccessor &>(*state.corepkgsFS))
        return corepkgsTree;
    auto i = std::ranges::find_if(otherTrees, [&](auto & tree) { return &*tree == &accessor; });
    if (i == otherTrees.end())
        i = otherTrees.insert(i, ref(accessor.shared_from_this()));
    return corepkgsTree + 1 + (i - otherTrees.begin());
}

void Bridge::check(ec_failure number)
{
    counts.questions++;
    /* The caller can use each derivation at once, for example in a build or in another process. */
    finishWriting();
    if (!number)
        return;
    checkInterrupt();
    ec_error error;
    peer->error(peerSelf, number, &error);
    if (error.error_class >= EC_CAREFUL)
        cannotGoOn(error);
    /* Each of the thousands of calls would bring all traces to the other evaluator. And the core counts more calls than
       Nix if they go through both. */
    if (nested && (error.origin ? classOfOwn(error.origin) : error.error_class) == EC_STACK_OVERFLOW)
        tryAgain(Mode::Off, "too many calls through both evaluators");
    raise(number);
}

void Bridge::finishWriting()
{
    try {
        writer.finish();
    } catch (Error & e) {
        /* Only the evaluator of Nix knows what it evaluated at the time of this write. */
        tryAgain(Mode::Off, e.message());
        throw;
    }
}

/**
 * It returns if the program cannot begin again.
 */
void Bridge::tryAgain(Mode next, const std::string & why)
{
    logLine(fmt("again %s: %s", next == Mode::Off ? "without the core" : "in order", filterANSIEscapes(why, true)));
    if (restart())
        restart()->begin(next, why);
}

void Bridge::cannotGoOn(const ec_error & error)
{
    isDead = true;
    if (error.error_class == EC_DEAD)
        cache.forget();
    std::string why(view(error.text));
    tryAgain(error.error_class == EC_CAREFUL && !isInOrder ? Mode::InOrder : Mode::Off, why);
    auto text =
        fmt("the evaluator core of Nix cannot go on: %s\n"
            "Set the environment variable 'NIX_EVAL_CORE=off' to evaluate without it.",
            why);
    if (isLibrary()) {
        /* The program would take this for an error of one expression. But each later question fails, too. */
        writeToStderr("error: " + text + "\n");
        std::abort();
    }
    throw Error("%s", Uncolored(text));
}

void Bridge::shareNames()
{
    std::vector<ec_text> names;
    while (names.size() < state.symbols.size())
        names.push_back(toText(state.symbols[std::bit_cast<Symbol>(uint32_t(names.size() + 1))]));
    core->names(core->self, names.data(), names.size());
    state.symbols.numberOf = [this, isOver = false](std::string_view name) mutable {
        /* A later number of the core can be one that Nix has given itself. */
        isOver = isOver || isDead || getpid() != process;
        auto number = isOver ? 0 : core->symbol(core->self, toText(name));
        isOver = !number;
        return number;
    };
}

bool Bridge::evalFile(const SourcePath & path, Value & v)
{
    if (isDead || getpid() != process)
        return false;
    beginQuestion();

    ec_value answer;
    ec_failure failure;
    if (path.accessor == state.rootFS)
        failure = core->file(core->self, toText(path.path.abs()), nullptr, depth(), &answer);
    else {
        auto name = path.to_string();
        auto text = path.readFile();
        auto textRef = toText(text);
        textFiles.insert_or_assign(name, path);
        failure = core->file(core->self, toText(name), &textRef, depth(), &answer);
    }
    if (failure == EC_NOT_MINE) {
        counts.refused++;
        return false;
    }
    if (!counts.files++)
        logLine("on");
    check(failure);
    take(answer, v);
    return true;
}

void Bridge::forgetFiles()
{
    core->forget_files(core->self);
    giveBack();
}

void Bridge::settingsChanged()
{
    core->set_flags(core->self, flags());
}

bool Bridge::isLate(Value & v)
{
    if (!v.isThunk() || v.thunk().expr != exprForce)
        return false;
    auto is = peer->look(peerSelf, numberOf(*v.thunk().env));
    if (is == EC_DONE)
        state.forceValue(v, noPos);
    return is == EC_LATE;
}

void Bridge::look(Value & v)
{
    if (isLate(v)) {
        ec_value answer;
        check(peer->force(peerSelf, numberOf(*v.thunk().env), EC_PEEK, depth(), &answer));
        if (answer.kind)
            take(answer, v);
    }
}

void Bridge::soon(std::span<const Soon> values, Need need)
{
    static_assert(
        int(Need::Value) + 1 == EC_NEED_VALUE && int(Need::Derivation) + 1 == EC_NEED_DERIVATION
        && int(Need::JSON) + 1 == EC_NEED_JSON && int(Need::Small) + 1 == EC_NEED_SMALL);
    if (isDead || isInOrder || nested || !core || !core->soon || getpid() != process)
        return;
    beginQuestion();
    std::deque<std::vector<ec_text>> texts;
    const std::string * last = nullptr;
    std::vector<ec_soon> items;
    for (auto & soon : values) {
        auto number = knownNumber(*soon.value);
        if (!number || number->side != EC_CORE)
            continue;
        if (soon.paths.empty()) {
            items.push_back({.value = number->id});
            continue;
        }
        /* The core sees by the address that many values have the same paths. */
        if (soon.paths.data() != last || soon.paths.size() != texts.back().size()) {
            last = soon.paths.data();
            auto & all = texts.emplace_back();
            for (auto & path : soon.paths)
                all.push_back(toText(path));
        }
        items.push_back({.value = number->id, .path_count = texts.back().size(), .paths = texts.back().data()});
    }
    if (items.size() > 1)
        core->soon(core->self, items.data(), items.size(), uint32_t(need) + 1, depth());
}

void Bridge::partsSoon(Value & v, Need need)
{
    std::vector<Soon> parts;
    if (v.type() == nList) {
        for (auto elem : v.listView())
            parts.push_back({elem});
    } else if (v.type() == nAttrs && !v.attrs()->get(state.s.outPath) && !v.attrs()->get(state.s.toString)) {
        for (auto attr : v.attrs()->lexicographicOrder(state.symbols))
            parts.push_back({attr->value});
    }
    soon(parts, need);
}

std::optional<EvalCore::JSONText>
Bridge::printAsJSON(Value & v, PosIdx pos, NixStringContext & context, bool copyToStore)
{
    if (isDead || !core)
        return std::nullopt;
    isLate(v);
    /* If Nix has the parts already, it needs no question for them. */
    if (v.isLambda() || !isFresh(v))
        return std::nullopt;
    beginQuestion();
    auto number = knownNumber(v);
    if (!number || number->side != EC_CORE || peer->look(peerSelf, number->id) == EC_RUNNING)
        return std::nullopt;
    OpenQuestion question(*this, number->id);

    struct Answer
    {
        JSONText json;
        NixStringContext context;
    } answer;
    auto failure = core->json(
        core->self,
        number->id,
        copyToStore ? EC_JSON_COPY : 0,
        toPos(pos),
        depth(),
        &answer,
        [](void * to, ec_text part) { static_cast<Answer *>(to)->json.text += view(part); },
        [](void * to, ec_text elem) {
            static_cast<Answer *>(to)->context.insert(NixStringContextElem::parse(view(elem)));
        },
        [](void * to, ec_text wrong) { static_cast<Answer *>(to)->json.wrong = view(wrong); });
    if (failure == EC_NOT_MINE)
        return JSONText{};
    try {
        check(failure);
    } catch (BaseError & e) {
        placeAsker(pos);
        /* As there: Nix leaves out equal lines only if their place is no null pointer. */
        for (auto & trace : e.unsafeInfo().traces)
            if (!trace.pos && trace.hint.str().starts_with("while evaluating list element at index "))
                trace.pos = std::make_shared<const Pos>();
        throw;
    }
    for (auto & elem : answer.context)
        expectObject(elem);
    context.merge(answer.context);
    return std::move(answer.json);
}

std::optional<std::string> Bridge::printMeta(Value & meta)
{
    if (isDead || !core)
        return std::nullopt;
    beginQuestion();
    auto number = knownNumber(meta);
    if (!number || number->side != EC_CORE || peer->look(peerSelf, number->id) == EC_RUNNING)
        return std::nullopt;
    OpenQuestion question(*this, number->id);
    std::string text;
    auto ignore = [](void *, ec_text) {};
    auto failure = core->json(
        core->self,
        number->id,
        EC_JSON_META,
        0,
        depth(),
        &text,
        [](void * to, ec_text part) { *static_cast<std::string *>(to) += view(part); },
        ignore,
        ignore);
    if (failure == EC_NOT_MINE)
        return std::nullopt;
    check(failure);
    return text;
}

void Bridge::placeAsker(PosIdx pos)
{
    try {
        throw;
    } catch (BaseError & e) {
        auto & info = e.unsafeInfo();
        /* As in Nix, this is no null pointer if there is no place. Nix compares the places of traces. */
        auto place = std::make_shared<const Pos>(state.positions[pos]);
        if (info.pos == asker)
            info.pos = place;
        /* As `EvalState::callFunction`: no line for a call without a place. */
        if (!pos)
            info.traces.remove_if(
                [](auto & trace) { return trace.pos == asker && trace.hint.str() == "from call site"; });
        for (auto & trace : info.traces)
            if (trace.pos == asker)
                trace.pos = place;
    } catch (...) {
    }
}

PosIdx Bridge::placeInNix(PosIdx pos)
{
    for (auto & [file, origin] : origins) {
        auto byte = origin.offsetOf(pos);
        if (byte >= origin.size)
            continue;
        auto [start, isNew] = parsedByNix.try_emplace(file);
        if (isNew) {
            /* The parser puts its source after this one, which has one byte. */
            auto marker = state.positions.addOrigin(std::monostate(), 1);
            start->second = state.positions.add(marker, 1);
            state.parseExprFromFile(std::get<SourcePath>(origin.origin));
        }
        return std::bit_cast<PosIdx>(std::bit_cast<uint32_t>(start->second) + byte);
    }
    return pos;
}

void Bridge::needDerivation(const StorePath & path)
{
    auto & hashes = derivation::masked::hashes;
    if (!path.isDerivation() || hashes.contains(path))
        return;
    auto text = writer.unwrittenText(path);
    if (!text)
        return;
    auto drv = derivation::parse(*state.store, std::move(*text), Derivation::nameFromPath(path));
    for (auto & input : drv.inputs)
        needDerivation(input.getBaseStorePath());
    hashes.insert_or_assign(path, derivation::masked::hashInput(*state.store, drv));
}

uint32_t Bridge::flags()
{
    auto & settings = state.settings;
    uint32_t res = 0;
    auto set = [&](bool isOn, ec_flag flag) {
        if (isOn)
            res |= flag;
    };
    set(settings.pureEval, EC_PURE);
    set(settings.isReadOnly(), EC_READ_ONLY);
    set(loggerSettings.showTrace, EC_SHOW_TRACE);
    set(settings.traceVerbose, EC_TRACE_VERBOSE);
    set(settings.builtinsAbortOnWarn, EC_ABORT_ON_WARN);
    set(verbosity >= lvlWarn, EC_WARNINGS_ARE_SHOWN);
    set(isInOrder, EC_IN_ORDER);
    set(true, EC_LATE_SETS);
    return res;
}

std::vector<ec_builtin> Bridge::describeBuiltins()
{
    std::vector<ec_builtin> res;
    std::set<std::string_view> external;
    for (auto & primOp : state.settings.extraPrimOps)
        external.insert(primOp.name);
    /* The core has no flag for `restrict-eval`, and these two have rules for it. */
    if (state.settings.restrictEval)
        external.insert({"getEnv", "findFile"});

    for (auto & attr : *state.getBuiltins().attrs()) {
        std::string_view name = state.symbols[attr.name];
        auto isFunction = attr.value->isPrimOp();
        res.push_back({
            .name = toText(name),
            .arity = isFunction ? uint32_t(attr.value->primOp()->arity) : 0,
            .is_global = state.staticBaseEnv->find(attr.name) != state.staticBaseEnv->vars.end(),
            .is_external = external.contains(name) || external.contains(fmt("__%s", name)),
            .value = isFunction ? ec_ref{} : toRef(attr.value),
        });
    }
    for (auto & [name, value] : state.internalPrimOps)
        res.push_back({
            .name = toText(name),
            .arity = uint32_t(value->primOp()->arity),
            .is_internal = true,
        });
    return res;
}

std::optional<std::string> Bridge::open()
{
    isInOrder = mode() == Mode::InOrder;
    auto noCache = reasonToKeepNothing(state);
    if (!noCache)
        noCache = cache.open();
    if (noCache)
        logLine("no cache: " + *noCache);
    setFunctions();
    if (!state.settings.isReadOnly())
        try {
            writer.start();
        } catch (std::system_error & e) {
            return fmt("no thread for the store: %s", e.what());
        }

    auto storeFolder = state.store->storeDir;
    auto home = state.settings.pureEval ? "" : getHome().string();
    auto builtins = describeBuiltins();
    std::vector<ec_text> features;
    for (auto & feature : experimentalFeatureSettings.experimentalFeatures.get())
        features.push_back(toText(showExperimentalFeature(feature)));

    ec_options options{
        .version = EC_VERSION,
        .size = sizeof(ec_options),
        .flags = flags(),
        .threads = threadCount(),
        .max_call_depth = uint32_t(std::min<size_t>(state.settings.maxCallDepth, UINT32_MAX)),
        .now = time(nullptr),
        .max_bytes = mostBytes(),
        .store_folder = toText(storeFolder),
        .home = toText(home),
        .feature_count = features.size(),
        .features = features.data(),
        .builtin_count = builtins.size(),
        .builtins = builtins.data(),
    };
    char why[256] = "";
    core = eval_core_open(&host, &options, why, sizeof why);
    if (!core)
        return why;
    peer = &core->values;
    peerSelf = core->self;
    shareNames();
    onInterrupt = createInterruptCallback([core = core] { core->stop(core->self); });
    running = this;
    return std::nullopt;
}

void Bridge::setFunctions()
{
    host = {
        .version = EC_VERSION,
        .size = sizeof(ec_host),
        .self = static_cast<Exchange *>(this),
        .values = functions(),
    };
    setMembersForAnyThread();
    setMembersForAskingThread();
}

Bridge::~Bridge()
{
    end();
}

void Bridge::end()
{
    state.symbols.numberOf = nullptr;
    /* The threads of the core exist only in the process that made them. */
    if (!core || getpid() != process)
        return;
    onInterrupt.reset();
    if (hasLog()) {
        auto line =
            fmt("files %d refused %d types %d reads %d lists %d adds %d questions %d scans %d",
                counts.files,
                counts.refused,
                counts.types.load(),
                counts.reads.load(),
                counts.lists.load(),
                writer.count(),
                counts.questions,
                scans);
        core->statistics(core->self, &line, [](void * to, ec_text name, uint64_t number) {
            *static_cast<std::string *>(to) += fmt(" %s %d", view(name), number);
        });
        logLine(line);
    }
    running = nullptr;
    auto ending = std::exchange(core, nullptr);
    ending->end(ending->self);
}

} // namespace

} // namespace nix::eval_core

namespace nix {

void EvalCore::endBeforeExec()
{
    if (eval_core::running)
        eval_core::running->end();
}

bool EvalCore::evalFile(EvalState & state, const SourcePath & path, Value & v)
{
    if (path.accessor == state.internalFS || path.accessor == state.corepkgsFS)
        return false;

    if (!state.coreIsDecided) {
        state.coreIsDecided = true;
        auto reason = eval_core::reasonToStayOff(state);
        if (!reason) {
            auto core = std::make_unique<eval_core::Bridge>(state);
            reason = core->open();
            if (!reason)
                state.core = std::move(core);
        }
        if (reason)
            eval_core::logLine("off: " + *reason);
    }
    return state.core && state.core->evalFile(path, v);
}

} // namespace nix
