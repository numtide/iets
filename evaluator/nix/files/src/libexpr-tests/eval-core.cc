#include <gtest/gtest.h>

#include "nix/expr/eval.hh"
#include "nix/expr/get-drvs.hh"
#include "nix/expr/tests/gc.hh"
#include "nix/expr/tests/libexpr.hh"
#include "nix/expr/value-to-json.hh"
#include "nix/store/store-open.hh"
#include "nix/util/file-system.hh"
#include "nix/util/finally.hh"
#include "nix/util/logging.hh"
#include "nix/util/terminal.hh"

#include <csignal>
#include <sstream>
#include <thread>

#include <nlohmann/json.hpp>

namespace nix {

/**
 * These tests are good without another evaluator, too.
 */
class EvalCoreTest : public LibExprTest
{
protected:
    std::filesystem::path folder = createTempDir();
    AutoDelete deleteFolder{folder};
    std::filesystem::path file = folder / "sum.nix";

    EvalCoreTest()
    {
        writeFile(file, "builtins.foldl' (a: b: a + b) 0 (builtins.genList (i: i) 1000)");
    }

    void check(EvalState & state)
    {
        Value v;
        state.evalFile(state.rootPath(CanonPath(file.string())), v);
        state.forceValue(v, noPos);
        ASSERT_EQ(v.integer().value, 499500);
    }
};

/** What a program made of `meta` before there was `queryMetaJSON`. */
static std::string metaOneByOne(EvalState & state, PackageInfo & package)
{
    nlohmann::json all;
    for (auto & name : package.queryMetaNames())
        if (auto v = package.queryMeta(name)) {
            NixStringContext context;
            std::ostringstream text;
            printValueAsJSON(state, true, *v, noPos, text, context);
            all[name] = nlohmann::json::parse(text.str());
        }
    return all.dump();
}

struct Messages : Logger
{
    std::string text;

    void log(Verbosity, std::string_view s) noexcept override
    {
        (text += s) += "\n";
    }

    void logEI(const ErrorInfo & ei) noexcept override
    {
        log(ei.level, ei.msg.str());
    }
};

TEST_F(EvalCoreTest, metaAsJSON)
{
    auto answer = [&](std::string meta, auto ask) {
        writeFile(file, "let own = x: x; in { type = \"derivation\"; name = \"x\"; " + meta + " }");
        EvalState state{{}, openStore("dummy://"), fetchSettings, evalSettings, nullptr};
        Value v;
        state.evalFile(state.rootPath(CanonPath(file.string())), v);
        state.forceAttrs(v, noPos, "");
        PackageInfo package{state, "x", v.attrs()};
        Messages messages;
        Finally restore([before = std::exchange(logger, &messages)] { logger = before; });
        std::string res;
        /* The second time, all values are ready or have failed. */
        for (int i = 0; i < 2; i++)
            try {
                res += ask(state, package) + "\n";
            } catch (std::exception & e) {
                res += "error: " + filterANSIEscapes(e.what(), true) + "\n";
            }
        return res + messages.text;
    };
    for (std::string meta : {
             "",
             "meta = { };",
             "meta = 5;",
             "meta = throw \"no meta\";",
             "meta.bad = throw \"a\"; meta.worse = throw \"b\";",
             "meta = { null = null; path = ./.; function = own; drv.outPath = \"/x\"; };",
             "meta = { b = 1; a = [ ]; c = { }; _ = -1.5; \"\\n\" = \"\\\"\\\\/\\t \"; \"\u00e9\" = \"\u20ac\"; };",
             "meta.floats = [ 1.0 0.1 1.0e30 1.0e-7 123456789.123 (-0.0) 2.3e-308 1.7976931348623157e308 ];",
             "meta.numbers = [ 9223372036854775807 (-9223372036854775807 - 1) 0 true false ];",
             "meta.deep = { list = [ { a = [ [ \"x\" ] ]; } ]; other = own { z = 1; y = 2; }; };",
             "meta.stops = [ (own 1) null (throw \"not needed\") ];",
             "meta.order = own { z = own null; a = throw \"only with another order\"; };",
             "meta.order = own { a2 = throw \"first\"; a1 = throw \"second\"; };",
             "meta.text = { __toString = own; x = 1; }; meta.a = 1;",
             "meta.text = { __toString = 1; x = 1; }; meta.a = 1;",
             "meta = builtins.trace \"meta\" { a = builtins.trace \"a\" 1; b = [ (builtins.warn \"b\" own) ]; };",
             "meta.a = builtins.trace \"a\" 1; meta.b = builtins.trace \"b\" (throw (builtins.trace \"text\" \"c\"));",
             "meta.a = [ (builtins.trace \"a\" (own 1)) (builtins.trace \"b\" null) (builtins.trace \"c\" 1) ];",
             "meta.endless = let x = [ x ]; in x;",
             "meta.cycle = let x = x; in x;",
             "meta.wrong = builtins.substring 0 1 \"\u00e9\"; meta.a = 1;",
             "meta.wrong = { ${builtins.substring 0 1 \"\u00e9\"} = 1; }; meta.a = 1;",
         })
        ASSERT_EQ(
            answer(meta, [](auto &, auto & package) { return package.queryMetaJSON(); }), answer(meta, metaOneByOne))
            << meta;
}

/** Nix gets `second` before `first`, but its parser would have made `first` earlier. */
TEST_F(EvalCoreTest, symbolsHaveOrderOfParser)
{
    writeFile(
        file,
        R"(let unused = { first = 1; }; two = _: { second = throw "2"; first = throw "1"; }; in
           { second = { inherit (two 1) second first; }; meta.all = two 1; compared = [ (two 1) (two 2) ]; type = "derivation"; name = "x"; })");
    EvalState state{{}, openStore("dummy://"), fetchSettings, evalSettings, nullptr};
    Value v;
    state.evalFile(state.rootPath(CanonPath(file.string())), v);
    state.forceAttrs(v, noPos, "");
    auto get = [&](std::string_view name) -> Value & { return *v.attrs()->get(state.symbols.create(name))->value; };
    auto errorOf = [](auto work) -> std::string {
        try {
            work();
            return "none";
        } catch (Error & e) {
            return filterANSIEscapes(e.info().msg.str(), true);
        }
    };
    PackageInfo package{state, "x", v.attrs()};
    ASSERT_EQ(errorOf([&] { package.queryMeta("all"); }), "1");
    ASSERT_EQ(errorOf([&] { state.forceValueDeep(get("second")); }), "1");
    auto & compared = get("compared");
    state.forceList(compared, noPos, "");
    ASSERT_EQ(errorOf([&] { state.eqValues(*compared.listView()[0], *compared.listView()[1], noPos, ""); }), "1");
    ASSERT_LT(state.symbols.create("first"), state.symbols.create("second"));
    ASSERT_LT(state.symbols.create("compared"), state.symbols.create("only a program has this name"));
}

TEST_F(EvalCoreTest, copyOfErrorKeepsText)
{
    writeFile(
        file,
        "let v = builtins.readFile ./none; w = import ./wrong.nix; c = builtins.addErrorContext; in {"
        "  a = c \"first\" v; b = c \"second\" v; d = c \"first\" w; e = c \"second\" w; }");
    writeFile(folder / "wrong.nix", "{ a = ");
    Value v;
    state.evalFile(state.rootPath(CanonPath(file.string())), v);
    auto textOf = [&](std::string_view name) -> std::string {
        try {
            state.forceValue(*v.attrs()->get(state.symbols.create(name))->value, noPos);
        } catch (Error & e) {
            return e.what();
        }
        return "no error";
    };
    for (auto [a, b] : {std::pair{"a", "b"}, {"d", "e"}}) {
        auto first = textOf(a);
        ASSERT_NE(first.find("first"), first.npos);
        ASSERT_EQ(textOf(b), first);
        ASSERT_EQ(textOf(b), first);
    }
}

#if NIX_USE_BOEHMGC
TEST_F(EvalCoreTest, statesInTwoThreads)
{
    auto work = [&] {
        runOnGCThread([&] {
            for (int i = 0; i < 100; i++) {
                EvalState state{{}, openStore("dummy://"), fetchSettings, evalSettings, nullptr};
                check(state);
            }
        });
    };
    std::thread other(work);
    work();
    other.join();
}
#endif

#ifndef _WIN32
TEST_F(EvalCoreTest, keepsLaterHandlerOfSignal)
{
    struct sigaction before, own = {}, after;
    own.sa_handler = [](int) { _exit(1); };
    {
        EvalState other{{}, openStore("dummy://"), fetchSettings, evalSettings, nullptr};
        check(other);
        ASSERT_EQ(sigaction(SIGSEGV, &own, &before), 0);
    }
    ASSERT_EQ(sigaction(SIGSEGV, &before, &after), 0);
    ASSERT_EQ(after.sa_handler, own.sa_handler);
}
#endif

} // namespace nix
