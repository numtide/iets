#include "writer.hh"

#include "nix/fetchers/cache.hh"
#include "nix/fetchers/fetch-settings.hh"
#include "nix/fetchers/fetch-to-store.hh"
#include "nix/store/derivation/aterm.hh"
#include "nix/store/derivations.hh"
#include "nix/store/dummy-store-impl.hh"
#include "nix/store/globals.hh"
#include "nix/store/local-store.hh"
#include "nix/store/realisation.hh"
#include "nix/store/remote-store.hh"
#include "nix/store/store-api.hh"
#include "nix/util/signals.hh"

#include <sys/resource.h>

namespace nix::eval_core {

/** The exit status is that of `ensureLazyPathCopied` for the same fault. */
struct SourceChanged : CloneableError<SourceChanged, Error>
{
private:
    void anchor() override;

public:
    template<typename... Args>
    SourceChanged(const std::string & format, const Args &... args)
        : CloneableError((unsigned int) 102, format, args...)
    {
    }
};

void SourceChanged::anchor() {}

void References::set(std::vector<std::string_view> baseNames)
{
    std::ranges::sort(baseNames);
    auto again = std::ranges::unique(baseNames);
    baseNames.erase(again.begin(), again.end());
    size_t size = 0;
    for (auto name : baseNames)
        size += name.size() + 1;
    names.clear();
    names.reserve(size);
    for (auto name : baseNames)
        names.append(name).push_back('\n');
}

StorePathSet References::toSet() const
{
    StorePathSet res;
    forEach([&](StorePath path) { res.insert(res.end(), std::move(path)); });
    return res;
}

static ContentAddressMethod::Raw methodOf(Object::Kind source)
{
    return source == Object::Kind::Tree ? ContentAddressMethod::Raw::NixArchive : ContentAddressMethod::Raw::Flat;
}

std::optional<Hash> knownHash(EvalState & state, const CanonPath & source, Object::Kind kind)
{
    auto [path, fingerprint] = state.rootFS->getFingerprint(source);
    if (!fingerprint)
        return std::nullopt;
    auto known = state.fetchSettings.getCache()->lookup(makeSourcePathToHashCacheKey(*fingerprint, methodOf(kind), path));
    return known ? std::optional(Hash::parseSRI(fetchers::getStrAttr(*known, "hash"))) : std::nullopt;
}

/** With fewer objects, the thread waits for more, except if somebody waits for the thread. */
constexpr size_t fewestAtOnce = 50;

static size_t mostObjectsAtOnce(const EvalState & state)
{
    auto isLocal = dynamic_cast<LocalStore *>(&*state.store) != nullptr;
    if (state.repair != NoRepair || !(isLocal || dynamic_cast<RemoteStore *>(&*state.store)))
        return 1;
    /* A local store has a lock file open for each object. */
    rlimit files;
    auto most = getrlimit(RLIMIT_NOFILE, &files) == 0 ? files.rlim_cur : 0;
    return std::clamp<size_t>(most / 4, 1, 200);
}

static std::array<char, StorePath::HashLen> hashPart(const StorePath & path)
{
    std::array<char, StorePath::HashLen> res;
    std::ranges::copy(path.hashPart(), res.begin());
    return res;
}

Writer::Writer(EvalState & state)
    : state(state)
    , hasOneUser(!dynamic_cast<LocalStore *>(&*state.store))
    , mostAtOnce(mostObjectsAtOnce(state))
{
}

Writer::Pause::Pause(Writer & writer)
    : writer(writer)
{
    writer.pauses += writer.hasOneUser;
}

Writer::Pause::~Pause()
{
    std::lock_guard lock(writer.mutex);
    writer.pauses -= writer.hasOneUser;
    writer.work.notify_one();
}

Writer::~Writer()
{
    {
        std::lock_guard lock(mutex);
        stop = true;
    }
    work.notify_all();
    if (thread.joinable())
        thread.join();
}

void Writer::add(Object object)
{
    auto number = added++;
    if (!state.settings.isReadOnly()) {
        if (!hasOneUser && object.masked.kind != MaskedInput::Kind::Unknown) {
            auto & part = partOf(object.path);
            std::lock_guard lock(part.mutex);
            part.masked.try_emplace(hashPart(object.path), object.masked);
        }
        std::lock_guard lock(mutex);
        return enqueue(std::move(object));
    }
    show(object, FetchMode::DryRun);
    auto path = object.path;
    auto & part = partOf(path);
    std::lock_guard lock(part.mutex);
    if (part.unwritten.contains(path))
        return;
    Unwritten unwritten{.number = number, .kind = object.kind, .references = std::move(object.references)};
    if (object.isText())
        unwritten.text = texts.add(object.text);
    else
        unwritten.source = std::make_unique<Object>(std::move(object));
    part.unwritten.emplace(std::move(path), std::move(unwritten));
    isAnyUnwritten = true;
}

std::optional<std::string> Writer::unwrittenText(const StorePath & path)
{
    auto & part = partOf(path);
    std::lock_guard lock(part.mutex);
    auto i = part.unwritten.find(path);
    if (i == part.unwritten.end() || i->second.source)
        return std::nullopt;
    return texts.get(i->second.text);
}

Writer::Part & Writer::partOf(const StorePath & path)
{
    auto hash = std::hash<StorePath>{}(path);
    return parts[(hash ^ hash >> 10 ^ hash >> 20) % parts.size()];
}

StorePath Writer::addAtOnce(Object object)
{
    auto path = object.path;
    object.canChange = true;
    add(std::move(object));
    std::unique_lock lock(mutex);
    waitLocked(lock);
    auto node = changed.extract(path);
    return node ? node.mapped() : path;
}

void Writer::keep(Object object)
{
    auto & part = partOf(object.path);
    std::lock_guard lock(part.mutex);
    auto path = object.path;
    part.kept.try_emplace(std::move(path), std::move(object));
}

std::optional<Object> Writer::takeKept(const StorePath & path)
{
    auto & part = partOf(path);
    std::unique_lock lock(part.mutex);
    auto node = part.kept.extract(path);
    lock.unlock();
    return node ? std::optional(std::move(node.mapped())) : std::nullopt;
}

void Writer::fail()
{
    std::lock_guard lock(mutex);
    if (!error)
        error = std::current_exception();
    idle.notify_all();
}

void Writer::start()
{
    if (!thread.joinable())
        thread = std::thread([this] { run(); });
}

void Writer::enqueue(Object object)
{
    if (!lost.empty())
        object.references.forEach([&](const StorePath & reference) { bringBack(reference); });
    queue.push_back(std::move(object));
    start();
    work.notify_one();
}

bool Writer::hasWorkLocked() const
{
    if (waiting)
        return !queue.empty();
    return !pauses && queue.size() >= std::min(fewestAtOnce, mostAtOnce);
}

void Writer::lose(Object object, std::exception_ptr why, bool canTryAgain)
{
    if (!object.isOld && !error)
        error = why;
    auto path = object.path;
    lost.insert_or_assign(std::move(path), Lost{std::move(object), std::move(why), canTryAgain});
    isAnyLost = true;
}

const Writer::Lost * Writer::lostReference(const Object & object) const
{
    const Lost * res = nullptr;
    if (!lost.empty())
        object.references.forEach([&](const StorePath & reference) {
            if (auto i = lost.find(reference); !res && i != lost.end())
                res = &i->second;
        });
    return res;
}

/** Puts a lost object into the queue again, after its references. @return whether it is there now. */
bool Writer::bringBack(const StorePath & path)
{
    auto i = lost.find(path);
    if (i == lost.end() || !i->second.canTryAgain)
        return false;
    auto object = std::move(lost.extract(i).mapped().object);
    isAnyLost = !lost.empty();
    object.isOld = false;
    enqueue(std::move(object));
    return true;
}

void Writer::expectLost(const StorePath & path)
{
    std::unique_lock lock(mutex);
    if (bringBack(path))
        waitLocked(lock);
    auto i = lost.find(path);
    if (i == lost.end())
        return;
    auto why = i->second.error;
    if (error == why) {
        error = nullptr;
        work.notify_one();
    }
    lock.unlock();
    rethrowExceptionCopy(why);
}

/** Nothing if the next objects only refer to lost ones. `isAlone`: the only object failed as a part of a group. */
std::vector<Object> Writer::nextLocked(bool & isAlone)
{
    /* A source with references can need the texts before it. */
    auto canBeInGroup = [&](const Object & object) { return object.isText() || object.references.empty(); };

    std::vector<Object> next;
    auto hasMore = [&] {
        return !error && !queue.empty()
               && (next.empty()
                   || (!oneByOne && next.size() < mostAtOnce && canBeInGroup(next.back())
                       && canBeInGroup(queue.front())));
    };
    while (hasMore()) {
        auto object = std::move(queue.front());
        queue.pop_front();
        isAlone = oneByOne > 0;
        oneByOne -= isAlone;
        if (auto reference = lostReference(object)) {
            lose(std::move(object), reference->error, reference->canTryAgain);
            continue;
        }
        next.push_back(std::move(object));
        if (isAlone)
            break;
    }
    return next;
}

void Writer::run()
{
    std::unique_lock lock(mutex);
    for (;;) {
        work.wait(lock, [&] { return stop || (!error && hasWorkLocked()); });
        if (stop)
            return;
        bool isAlone = false;
        auto objects = nextLocked(isAlone);
        if (objects.empty()) {
            idle.notify_all();
            continue;
        }
        isWriting = true;
        lock.unlock();

        std::exception_ptr failed;
        /* One text is a group, too: that is faster. If it fails, the error comes from the other function. */
        bool isGroup = objects.size() > 1 || (mostAtOnce > 1 && !isAlone && objects.front().isText());
        bool canTryAgain = true, isInterrupted = false;
        try {
            if (isGroup)
                writeGroup(objects);
            else
                write(objects.front());
        } catch (SourceChanged &) {
            failed = std::current_exception();
            canTryAgain = false;
        } catch (Interrupted &) {
            failed = std::current_exception();
            isInterrupted = true;
        } catch (...) {
            failed = std::current_exception();
        }

        lock.lock();
        isWriting = false;
        idle.notify_all();
        if (!failed)
            continue;
        if (!isGroup && !isInterrupted) {
            lose(std::move(objects.front()), failed, canTryAgain);
            continue;
        }
        queue.insert(queue.begin(), std::move_iterator(objects.begin()), std::move_iterator(objects.end()));
        if (isInterrupted) {
            /* The evaluation ends, too. If another one comes, it writes these objects. */
            isInterrupt = true;
            error = failed;
        } else
            /* Then the error is that of the object which has it. */
            oneByOne = objects.size();
    }
}

void Writer::waitLocked(std::unique_lock<std::mutex> & lock)
{
    /* This comes after each question, so it must not wake the thread for nothing. */
    if (queue.empty() && !isWriting)
        return;
    waiting++;
    work.notify_one();
    idle.wait(lock, [&] { return error || (queue.empty() && !isWriting); });
    waiting--;
}

bool Writer::wait()
{
    std::unique_lock lock(mutex);
    waitLocked(lock);
    return error != nullptr;
}

void Writer::enqueueUnwritten()
{
    std::vector<std::pair<StorePath, Unwritten>> all;
    isAnyUnwritten = false;
    for (auto & part : parts) {
        std::lock_guard lock(part.mutex);
        for (auto & [path, unwritten] : part.unwritten)
            all.emplace_back(path, std::move(unwritten));
        part.unwritten.clear();
    }
    std::ranges::sort(all, {}, [](auto & entry) { return entry.second.number; });
    for (auto & [path, unwritten] : all) {
        auto object = unwritten.source
                          ? std::move(*unwritten.source)
                          : Object{.kind = unwritten.kind, .path = path, .text = texts.get(unwritten.text), .source = CanonPath::root};
        object.references = std::move(unwritten.references);
        object.isOld = true;
        enqueue(std::move(object));
    }
}

void Writer::finish()
{
    std::unique_lock lock(mutex);
    if (isAnyUnwritten && !state.settings.isReadOnly())
        enqueueUnwritten();
    if (std::exchange(isInterrupt, false)) {
        error = nullptr;
        work.notify_one();
    }
    waitLocked(lock);
    if (!error)
        return;
    isInterrupt = false;
    for (auto & object : queue)
        object.isOld = true;
    auto why = std::exchange(error, nullptr);
    work.notify_one();
    lock.unlock();
    rethrowExceptionCopy(why);
}

/**
 * Nix reads a source again also if the store has it, or if nothing is written. This gives the messages of that.
 */
void Writer::show(const Object & object, FetchMode mode)
{
    if (!object.sourceHash)
        return;
    SourcePath source{state.rootFS, object.source};
    auto isCopy = mode == FetchMode::Copy;
    std::optional<fetchers::Cache::Key> known;
    std::optional<Activity> act;
    if (object.references.empty()) {
        /* As `fetchToStore`. The first use of the cache makes its file. */
        if (auto [path, fingerprint] = source.accessor->getFingerprint(source.path); fingerprint && !object.kept) {
            known = makeSourcePathToHashCacheKey(*fingerprint, methodOf(object.kind), path);
            if (state.fetchSettings.getCache()->lookup(*known))
                return;
        }
        act.emplace(
            *logger,
            lvlChatty,
            actFetchToStore,
            fmt(isCopy ? "copying '%s' to the store" : "hashing '%s'", source),
            std::to_array<Logger::Field>({source.to_string(), uint64_t(!isCopy)}));
        if (known)
            state.fetchSettings.getCache()->upsert(
                *known, {{"hash", object.sourceHash->to_string(HashFormat::SRI, true)}});
    }
    if (settings.warnLargePathThreshold && object.sourceSize >= settings.warnLargePathThreshold) {
        if (isCopy)
            warn("copied large path '%s' to the store (%s)", source, renderSize(object.sourceSize));
        else
            warn("hashed large path '%s' (%s)", source, renderSize(object.sourceSize));
    }
    if (act)
        act->result(resFetchToStore, state.store->printStorePath(object.path));
}

void Writer::write(const Object & object)
{
    object.references.forEach([&](const StorePath & reference) { state.ensureLazyPathCopied(reference); });

    /* The root comes first: else the garbage collector can delete the path after the check. */
    state.store->addTempRoot(object.path);
    if (state.repair == NoRepair && state.store->isValidPath(object.path)) {
        show(object, FetchMode::Copy);
        return;
    }

    writeMissing(object);
}

void Writer::writeMissing(const Object & object)
{
    checkPath(object, object.isText() ? writeText(object) : writeSource(object));
}

void Writer::checkPath(const Object & object, const StorePath & path)
{
    if (path == object.path)
        return;
    if (!object.canChange)
        throw SourceChanged(
            "store path '%s' changed to '%s' during the evaluation",
            state.store->printStorePath(object.path),
            state.store->printStorePath(path));
    std::lock_guard lock(mutex);
    changed.insert_or_assign(object.path, path);
}

/**
 * As `write` for each of them, but with one question for all paths, and one transaction of the database for the texts.
 */
void Writer::writeGroup(const std::vector<Object> & objects)
{
    auto & store = *state.store;
    auto * local = dynamic_cast<LocalStore *>(&store);
    auto * remote = dynamic_cast<RemoteStore *>(&store);

    StorePathSet paths;
    for (auto & object : objects) {
        object.references.forEach([&](const StorePath & reference) { state.ensureLazyPathCopied(reference); });
        /* `addTextsToStore` does the rest for these. */
        if (!local || !object.isText())
            paths.insert(object.path);
    }
    if (!paths.empty())
        store.addTempRoots(paths);
    if (!local)
        /* An old daemon has no `addTempRoots`. For a new one, this asks nothing. */
        for (auto & path : paths)
            store.addTempRoot(path);

    auto valid = store.queryValidPaths(paths);
    std::vector<const Object *> written;
    std::vector<Store::Text> texts;
    std::deque<StorePathSet> references;
    for (auto & object : objects) {
        if (valid.contains(object.path)) {
            show(object, FetchMode::Copy);
            continue;
        }
        if ((local || remote) && object.isText()) {
            written.push_back(&object);
            texts.push_back({object.path.name(), object.text, references.emplace_back(object.references.toSet())});
        } else
            writeMissing(object);
    }
    if (texts.empty())
        return;
    auto results = local ? local->addTextsToStore(texts, [&](const StorePath & path) { return maskedHash(path); })
                         : remote->addTextsToStore(texts);
    for (size_t i = 0; i < texts.size(); i++)
        checkPath(*written[i], results[i]);
}

std::optional<derivation::masked::MaskedHash> Writer::maskedHash(const StorePath & path)
{
    auto & part = partOf(path);
    std::lock_guard lock(part.mutex);
    auto i = part.masked.find(hashPart(path));
    if (i == part.masked.end())
        return std::nullopt;
    Hash hash{HashAlgorithm::SHA256};
    std::ranges::copy(i->second.hash, hash.hash);
    if (i->second.kind == MaskedInput::Kind::Output)
        return std::map<std::string, Hash>{{"out", std::move(hash)}};
    return hash;
}

StorePath Writer::writeText(const Object & object)
{
    auto & store = *state.store;
    try {
        /* The dummy store keeps derivations apart from its other objects. */
        if (object.kind == Object::Kind::Derivation && dynamic_cast<DummyStore *>(&store))
            return store.writeDerivation(
                derivation::parse(store, std::string(object.text), Derivation::nameFromPath(object.path)),
                state.repair);

        StringSource source{object.text};
        return store.addToStoreFromDump(
            source,
            object.path.name(),
            FileSerialisationMethod::Flat,
            ContentAddressMethod::Raw::Text,
            HashAlgorithm::SHA256,
            object.references.toSet(),
            state.repair);
    } catch (Error & e) {
        if (object.kind == Object::Kind::Derivation)
            e.addTrace(
                nullptr,
                HintFmt("while evaluating derivation '%s'", std::string(Derivation::nameFromPath(object.path))),
                TracePrint::Always);
        throw;
    }
}

StorePath Writer::writeSource(const Object & object)
{
    SourcePath source{state.rootFS, object.source};
    /* If the core has read this link, the hash is that of the link. Else the link is new, and Nix would follow it. */
    if (object.kind == Object::Kind::Tree && object.sourceHash && source.lstat().type == SourceAccessor::tSymlink
        && source.accessor->hashPath(source.path) != *object.sourceHash)
        source = source.resolveSymlinks();
    PathFilter filter = [&](const std::string & path) {
        auto below = CanonPath(path).removePrefix(source.path);
        return below.isRoot() || object.kept->contains(below.abs());
    };
    auto method = methodOf(object.kind);
    /* The same two functions as in `addPath`. */
    return object.references.empty() ? fetchToStore(
                                           state.fetchSettings,
                                           *state.store,
                                           source,
                                           FetchMode::Copy,
                                           object.path.name(),
                                           method,
                                           object.kept ? &filter : nullptr,
                                           state.repair)
                                     : state.store->addToStore(
                                           object.path.name(),
                                           source,
                                           method,
                                           HashAlgorithm::SHA256,
                                           object.references.toSet(),
                                           object.kept ? filter : defaultPathFilter,
                                           state.repair);
}

} // namespace nix::eval_core
