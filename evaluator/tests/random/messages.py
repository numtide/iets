#!/usr/bin/env python3
"""messages.py SEED COUNT BIN    random programs with warnings, traces and errors inside of builtins, against Nix

A helper keeps the messages of its values, and the main thread says them when it uses the value. So each message comes as often as in
Nix, and none comes from a value that Nix does not reach. Each program puts values with messages, caught errors and shared values into
builtins that go through many values, and half of them show which parts of a value Nix has evaluated.

The names of all ways are compared, too: Nix gives a number to a name when it first meets it, and some names here are computed. This
order decides which pair of two sets Nix compares first. The first way has one thread, and is the measure for the others.
WAYS=FILE has the ways (default messages.ways). `messages.py show SEED COUNT` prints the programs."""

import os
import random
import sys

sys.dont_write_bytecode = True
import common

WAYS = common.ways(os.environ.get("WAYS", os.path.join(os.path.dirname(os.path.abspath(__file__)), "messages.ways")))
HEAD = "let b = builtins; id = x: x; work = i: b.foldl' (a: c: a + c) i (b.genList (x: x) %d);\n  %s\nin "
SHARED = """shared = {
    a = work 5; b = b.trace "sb" (work 6); w = b.warn "sw" (work 7); t = b.trace "st" { x = work 8; y = [ (work 9) ]; };
    bad = b.trace "sbad" (throw "shared bad");
  };"""
# `I` is a number.
VALUES = [
    "work I",
    'b.warn "w${toString I}" (work I)',
    'b.trace "t${toString I}" (work I)',
    'b.trace { a = work I; l = [ (work 1) "x" ]; f = x: x; } (work I)',
    '(b.tryEval (b.trace "in ${toString I}" (throw "x"))).success',
    '(b.tryEval (assert work I < 0; b.warn "never" 1)).value',
    '(b.tryEval (b.addErrorContext "ctx ${b.trace "c${toString I}" "z"}" (throw "y"))).success',
    'b.addErrorContext (b.trace "never seen" "ctx") (work I)',
    'b.seq (b.trace "s${toString I}" shared.a) shared.b',
    "shared.w",
    "shared.t",
    'shared.${if work I > 0 then "w" else "t"}',
    "(b.tryEval shared.bad).success",
    "(b.tryEval (b.deepSeq shared 1)).success",
    'let r = { x = work I; y = r.x; z = b.warn "z${toString I}" r.y; }; in r',
    'b.length (b.attrNames (b.listToAttrs [ { name = "n${toString I}"; value = b.trace "lazy" 1; } ]))',
    'let s = { "k${toString (work I)}" = b.trace "k" I; }; in s',
    'b.attrNames { "${"y" + toString I}" = 1; "${"v" + toString (work I)}" = 2; }',
    'let s = { "${"u" + toString I}" = work I; "${"e" + toString I}" = b.trace "e" I; k = 1; }; in s == { k = 2; } // s',
    'b.fromJSON (b.toJSON { a = b.trace "j${toString I}" I; })',
    '(b.tryEval (b.head (b.filter (x: x > 5) (b.genList (x: b.trace "g${toString I}-${toString x}" x) 4 ++ [ (throw "e") ])))).success',
    'if I > 3 then b.warn "big ${toString I}" "s${toString I}" else "small"',
    '(b.tryEval (b.toJSON { b = throw "q"; a = b.trace "before" 1; })).success',
    'b.concatStringsSep "," (map (x: b.trace "p${x}" x) [ "a" "b" ])',
    "b.trace (work I) (b.trace (I / 2.0) (b.trace null (b.trace (I > 4) (b.trace /p/I I))))",
    '(derivation { name = "h${toString I}"; system = "s"; builder = "/b"; outputHash = ""; outputHashAlgo = "sha256"; }).outPath',
    '(derivation { name = "a${toString (work I)}"; system = "s"; builder = "/b"; __structuredAttrs = true; allowedReferences = [ ]; }).drvPath',
    "b.hashString (b.trace I \"sha256\") (b.toJSON (work I))",
]
ERRORS = [
    'throw "end ${toString I}"',
    'abort "ab ${toString I}"',
    'b.warn "last" (1 + { })',
    "assert work I < 0; 1",
    "(let f = x: 1 + f x; in f I)",
    "(let x = x; in x)",
    'b.addErrorContext "outer ${toString I}" (throw "inner")',
    "{ }.nope",
    'b.trace "bye" (throw "z")',
    "shared.bad",
    "b.elemAt [ ] 1",
    "(let p = shared.t; in b.seq p.x (1 + { inherit p; q = work I; l = [ (work 2) shared.a ]; }))",
    "(let l = map (x: work x) [ 1 2 3 ]; in b.seq (b.elemAt l 1) (b.stringLength l))",
    "(b.toJSON (x: x))",
]
# `LIST` and `SET` have the same values, `NAME` is one of the names, and `COUNT` is their number.
AROUND = [
    "(let s = SET; in b.deepSeq s s)",
    "(let s = LIST; in b.deepSeq s s)",
    "(let s = SET; in s == s)",
    "(SET == SET)",
    "(LIST == LIST)",
    "(let s = SET; in s == b.mapAttrs (n: v: v) s)",
    "(b.concatMap (x: [ x x ]) LIST)",
    "(b.foldl' (a: x: b.seq x (a + 1)) 0 LIST)",
    "(b.foldl' (a: x: a ++ [ x ]) [ ] LIST)",
    "(b.toJSON LIST)",
    "(b.toJSON SET)",
    '(b.length (b.sort (x: y: b.trace "cmp" (b.toJSON x < b.toJSON y)) LIST))',
    "(b.tryEval (b.deepSeq SET 1))",
    "(b.tryEval (b.toJSON SET))",
    "(b.tryEval (SET == SET))",
    "(b.tryEval (b.deepSeq LIST 1)).success",
    '(let f = b.deepSeq (LIST ++ [ (throw "a") ]) 1; in b.genList (i: (b.tryEval (if i / 2 * 2 == i then f else b.seq (work i) f)).success) 9)',
    "(let f = b.toJSON [ SET (assert false; 1) ]; in map (i: (b.tryEval (b.deepSeq [ (work i) f ] 1)).success) (b.genList id 9))",
    '(let f = b.seq (LIST == LIST) (throw "b"); in [ (b.tryEval (b.genList (i: b.seq (work i) f) 9)).success (b.tryEval f).success ])',
    "(map id LIST)",
    "(b.mapAttrs (n: v: [ n v ]) SET)",
    "(b.seq (b.elem 3 LIST) (b.attrValues SET))",
    '(b.any (x: x == "no") LIST)',
    '(b.all (x: x != "no") LIST)',
    "(b.partition (x: b.isInt x) LIST)",
    "(b.groupBy (x: b.typeOf x) LIST)",
    "(b.zipAttrsWith (n: v: v) [ SET SET ])",
    "(b.filter (x: b.isInt x) LIST)",
    "(b.deepSeq (b.genList (i: b.elemAt LIST i) COUNT) 1)",
    '(b.removeAttrs SET [ "NAME" ])',
    "(b.intersectAttrs SET SET)",
    "(b.trace SET 1)",
    "(b.trace LIST 1)",
    "(let s = SET; in b.seq (b.length (map (n: b.seq s.${n} 1) (b.attrNames s))) s)",
    "(let s = LIST; t = map (x: b.seq x 1) s; in b.deepSeq (b.head t) [ s t ])",
    "(let s = SET; in b.trace s (b.deepSeq s.NAME (b.trace s s)))",
    "(let s = LIST; u = map (x: { inherit x; y = b.typeOf x; }) s; in b.deepSeq (map (p: p.y) u) (b.trace u u))",
    "(let s = SET; p = { inherit s; e = s == SET; }; in b.seq p.e p)",
    "(let s = SET; in [ (b.trace s 1) (b.deepSeq s 2) (b.trace s 3) ])",
    "(let s = LIST; in b.deepSeq [ (b.trace s 1) (map (x: b.seq x 1) s) (b.trace s 3) ] 1)",
]
NAMES = ["zz", "aa", "mm", "b1", "q", "cc", "x9", "name", "type", "kk", "l", "o"]


def program(seed):
    pick = random.Random(f"messages {seed}")

    def value():
        return pick.choice(ERRORS if pick.random() < 0.06 else VALUES).replace("I", str(pick.randint(1, 9)))

    def computed(name):
        number = pick.randint(1, 9)
        forms = [f'"${{"{name}" + "{number}"}}"', f'"${{b.seq (work {number}) "{name}{number}"}}"', f'"{name}${{toString (work {number})}}"']
        return pick.choice(forms) if pick.random() < 0.3 else name

    def part():
        values = [value() for _ in range(pick.randint(1, 6))]
        names = pick.sample(NAMES, len(values))
        places = [names[0], *(computed(name) for name in names[1:])]
        items = f"[ {' '.join(f'({value})' for value in values)} ]"
        pairs = f"{{ {' '.join(f'{name} = {value};' for name, value in zip(places, values))} }}"
        around = pick.choice(AROUND).replace("NAME", names[0]).replace("COUNT", str(len(values)))
        return around.replace("LIST", items).replace("SET", pairs)

    parts = [part() for _ in range(pick.randint(1, 5))]
    body = f"[\n  {'\n  '.join(parts)}\n]"
    if pick.random() < 0.4:
        body = "{\n" + "".join(f"  {name} = {part};\n" for name, part in zip("pazgc", parts)) + "}"
    flags = ["--strict"] if pick.random() < 0.5 else []
    return flags, HEAD % (pick.choice([3, 300, 5000]), SHARED) + body


def run_with_names(command, folder, variables):
    names = f"{folder}.names"
    result = common.run(command, folder, variables | {"NIXEVAL_NAMES": names})
    with open(names, errors="replace") as file:
        return result, file.read().replace("\0", "")


def main(arguments):
    if arguments[0] == "show":
        print("\n\n".join(program(f"{arguments[1]} {number}")[1] for number in range(int(arguments[2]))))
        return 0
    seed, count, binary = arguments[0], int(arguments[1]), arguments[2]
    report, values = common.Report(), 0

    def compare(number):
        flags, text = program(f"{seed} {number}")
        flags = ["--eval", "--readonly-mode", "--show-trace", *flags, "-E", text]
        with common.Folder() as folder:
            expected = common.run([common.NIX, *flags], folder)
            return expected, [run_with_names([binary, *flags], folder, way.variables(f"{seed} {number}")) for way in WAYS]

    for number, (expected, found) in enumerate(common.in_parallel(compare, range(count))):
        values += expected.code == 0
        for way, (result, names) in zip(WAYS, found):
            state = common.state(expected, result)
            report.add(state, way.name, f"{seed} {number}", expected, result)
            if state in ("ok", "order") and not result.counts["again"] and names != found[0][1]:
                report.add("names", way.name, f"{seed} {number}", expected._replace(out=found[0][1]), result._replace(out=names))
    again = ", ".join(f"{way.name} {report.sums[way.name]['again']}" for way in WAYS)
    return report.finish(f"{count} programs, {values} give a value, started again: {again}", WAYS)


if __name__ == "__main__":
    common.main(main)
