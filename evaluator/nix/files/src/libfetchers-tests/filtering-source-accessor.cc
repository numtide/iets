#include "nix/fetchers/filtering-source-accessor.hh"
#include "nix/util/fmt.hh"
#include "nix/util/memory-source-accessor.hh"

#include <atomic>
#include <random>
#include <set>
#include <thread>

#include <gtest/gtest.h>

namespace nix {

static ref<AllowListSourceAccessor> makeAllowList(
    ref<SourceAccessor> next, const std::set<CanonPath> & prefixes, const std::unordered_set<CanonPath> & paths = {})
{
    return AllowListSourceAccessor::create(next, prefixes, paths, [](const CanonPath & path) -> RestrictedPathError {
        return RestrictedPathError("access to '%s' is forbidden", path);
    });
}

TEST(AllowListSourceAccessor, a_prefix_ends_at_a_slash)
{
    auto list = makeAllowList(make_ref<MemorySourceAccessor>(), {CanonPath("/store/abc")});
    /* The answers are the same before and after the list knows the prefix that it needs most. */
    for (int i = 0; i < 2; i++) {
        for (auto path : {"/store/abcd", "/store/abcd/x", "/store/ab", "/store/abc-", "/other", "/store/abd"}) {
            EXPECT_FALSE(list->isAllowed(CanonPath(path))) << path;
            EXPECT_FALSE(list->isAllowedBelow(CanonPath(path))) << path;
        }
        for (auto path : {"/store/abc", "/store/abc/x", "/store/abc/x/y"}) {
            EXPECT_TRUE(list->isAllowed(CanonPath(path))) << path;
            EXPECT_TRUE(list->isAllowedBelow(CanonPath(path))) << path;
        }
    }
}

TEST(AllowListSourceAccessor, a_folder_above_shows_only_what_leads_down)
{
    auto files = make_ref<MemorySourceAccessor>();
    files->addFile(CanonPath("/store/abc/x"), "x");
    files->addFile(CanonPath("/store/abcd"), "secret");
    auto list = makeAllowList(files, {CanonPath("/store/abc")});
    for (auto path : {"/", "/store"}) {
        EXPECT_TRUE(list->isAllowed(CanonPath(path))) << path;
        EXPECT_FALSE(list->isAllowedBelow(CanonPath(path))) << path;
    }
    EXPECT_EQ(list->readDirectory(CanonPath("/store")).size(), 1u);
    EXPECT_THROW(list->SourceAccessor::readFile(CanonPath("/store/abcd")), RestrictedPathError);
}

TEST(AllowListSourceAccessor, a_part_of_a_folder_is_not_the_folder)
{
    auto list =
        makeAllowList(make_ref<MemorySourceAccessor>(), {CanonPath("/store/abc/lib")}, {CanonPath("/store/one")});
    EXPECT_FALSE(list->isAllowedBelow(CanonPath("/store/abc")));
    EXPECT_FALSE(list->isAllowed(CanonPath("/store/abc/bin")));
    EXPECT_TRUE(list->isAllowedBelow(CanonPath("/store/abc/lib/x")));
    /* A single path says nothing about what is below it. */
    EXPECT_TRUE(list->isAllowed(CanonPath("/store/one")));
    EXPECT_FALSE(list->isAllowedBelow(CanonPath("/store/one")));
    EXPECT_FALSE(list->isAllowed(CanonPath("/store/one/x")));
}

TEST(AllowListSourceAccessor, a_later_prefix_counts)
{
    auto list = makeAllowList(make_ref<MemorySourceAccessor>(), {CanonPath("/store/a")});
    EXPECT_TRUE(list->isAllowed(CanonPath("/store/a/x")));
    EXPECT_FALSE(list->isAllowed(CanonPath("/store/b/x")));
    EXPECT_FALSE(list->isAllowedBelow(CanonPath("/store/b")));
    list->allowPrefix(CanonPath("/store/b"));
    EXPECT_TRUE(list->isAllowedBelow(CanonPath("/store/b")));
    EXPECT_TRUE(list->isAllowed(CanonPath("/store/b/x")));
    EXPECT_TRUE(list->isAllowed(CanonPath("/store/a/x")));
    EXPECT_FALSE(list->isAllowed(CanonPath("/store/c")));
    list->allowPrefix(CanonPath::root);
    EXPECT_TRUE(list->isAllowedBelow(CanonPath("/store/c")));
    EXPECT_TRUE(list->isAllowedBelow(CanonPath::root));
}

TEST(AllowListSourceAccessor, equal_to_the_rule_of_CanonPath)
{
    std::mt19937 random(1);
    auto path = [&](size_t most) {
        auto res = CanonPath::root;
        for (auto i = random() % (most + 1); i > 0; i--)
            res.push(std::array{"a", "ab", "b", "a!", "\xc3\xa9"}[random() % 5]);
        return res;
    };
    for (int i = 0; i < 300; i++) {
        std::set<CanonPath> prefixes;
        auto list = makeAllowList(make_ref<MemorySourceAccessor>(), {});
        for (int step = 0; step < 100; step++) {
            if (random() % 10 == 0) {
                auto prefix = path(4);
                /* A root allows all, so it comes late. */
                if (prefix.isRoot() && step < 80)
                    continue;
                prefixes.insert(prefix);
                list->allowPrefix(prefix);
            }
            auto asked = path(5);
            EXPECT_EQ(list->isAllowed(asked), asked.isAllowed(prefixes)) << asked;
            bool isBelow = std::ranges::any_of(prefixes, [&](auto & prefix) { return asked.isWithin(prefix); });
            EXPECT_EQ(list->isAllowedBelow(asked), isBelow) << asked;
        }
    }
}

TEST(AllowListSourceAccessor, threads_ask_while_another_one_allows)
{
    constexpr int count = 2000;
    auto name = [](int i) { return CanonPath(fmt("/store/%d", i)); };
    auto list = makeAllowList(make_ref<MemorySourceAccessor>(), {});
    std::atomic<int> allowed = 0, wrong = 0;
    std::vector<std::thread> threads;
    for (int t = 0; t < 4; t++)
        threads.emplace_back([&, t] {
            std::mt19937 random(t);
            for (int last = 0; last < count;) {
                last = allowed;
                int i = random() % count;
                bool isThere = list->isAllowed(name(i) / "x"), isBelow = list->isAllowedBelow(name(i));
                if ((i < last && !(isThere && isBelow)) || ((isThere || isBelow) && i > allowed))
                    wrong++;
                if (list->isAllowed(CanonPath(fmt("/store/%d-", i))))
                    wrong++;
            }
        });
    for (int i = 0; i < count; i++) {
        list->allowPrefix(name(i));
        allowed = i + 1;
    }
    for (auto & thread : threads)
        thread.join();
    EXPECT_EQ(wrong, 0);
}

} // namespace nix
