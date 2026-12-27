#!/usr/bin/env python3
"""values.py json|sets COUNT SEED PACKAGE    commands about random values: PACKAGE, a Nix with the evaluator, against Nix 2.36.0

json  commands that print a value as JSON. The evaluator can make the whole text
sets  selections, updates and builtins of Nix with a set of the evaluator, which can come without its attributes

The values are in a file, so they come from the evaluator. They have parts of Nix inside: two functions and a value of the command.
It compares the output, the messages and the exit status. Half of the commands write into a store, and with the others this fails.
CACHE=full runs each command one time before, so the evaluator loads its compiled code. _NIX_EVAL_CORE_STRESS=1 collects all the time.
THREADS=N (default 7) is for the evaluator, JOBS=N for this script. VALUES=FOLDER (default: a new one) keeps the files of a difference.
Four differences are `known`: an error shows a part of a set as «thunk», because the evaluator has not told Nix that it has evaluated it; a
line "from call site" is missing, because the evaluator does not use EC_THUNK_POS; and without --show-trace, the list of traces ends at another
trace, but the whole lists are the same. Nix leaves out a trace that it has shown, and it has two kinds of no place. The last one is the
order of names: `==` and --strict of Nix go in the order of its symbols, and Nix gets the names of a set only when it takes this set. It is
known only if both agree when the command has all names of the file, in their order."""

import collections
import concurrent.futures
import os
import random
import re
import shutil
import subprocess
import sys
import tempfile

NIX = os.path.dirname(os.environ.get("NIX_ORACLE", "/nix/store/2k0k60h2bzva1ic8smphmppq7d5fi5s3-nix-2.36.0/bin/nix-instantiate"))
JOBS = int(os.environ.get("JOBS", "5"))
THREADS = os.environ.get("THREADS", "7")
TIMEOUT = shutil.which("timeout")
COUNTS = ("json", "json-refused", "attributes", "late-sets", "loaded", "collections", "scans")

NAMES = ["a", "b", "c", "d", "e", '"x y"', '"é"', "name", "meta", "type", "outPath", "z1", "value", "src"]
PARTS = ["a", "text ", "é", "\\n", "\\t", '\\"', "\\\\", "€", "𝄞", "\x01", "\x7f", "/", "<>&'", "''", "$", "0"]
WITH_CONTEXT = ["drv", "./here.txt", "drv.drvPath", 'builtins.toFile "f" "x"', "toString 3", "./dir"]
FLOATS = """1.5 1.0e300 1.0e-7 (0.1+0.2) (-0.0) (1.0/3) 100000000000000000000.0 1.0e15 1.0e16 1.0e17 5.0e-324 0.00001 123456.7
    123456789.125 (1.0e300*1.0e300) (1.0e308*10-1.0e308*10) 2.0""".split()
ERRORS = [
    '(throw "boom")', '(throw "with ${toString 3}")', '(abort "end")', "(assert 1 == 2; 1)", '(1 + "a")', "({ a = 1; }.b)", "(builtins.head [ ])",
    "(x: x)", "({ a, b ? 1 }: a)", "builtins.map", "(builtins.map (x: x))", "(let x = x; in x)", "(rec { p = q; q = p; }).p", "(builtins.add 1)",
    "(3 3)", "(if 1 then 2 else 3)", "(builtins.readFile ./missing)", '("${./missing}")', '(builtins.addErrorContext "while here" (throw "in"))',
    "(builtins.div 1 0)", "([ 1 2 ].a)", '("${{ }}")', "(import ./missing.nix)", "((x: x.a.b) { a = 1; })", "(9223372036854775807 + 1)",
    "drv.missing", "(derivation { name = 1; })", '(builtins.fromJSON "{")', "(let f = n: f (n + 1) + 1; in f 0)",
]

START = 'let drv = derivation { name = "h"; builder = "b"; system = "s"; }; in '


class Program:
    def __init__(self, r, way):
        self.r, self.way = r, way

    def text(self):
        r = self.r
        parts = r.choices(PARTS, k=r.randrange(5))
        for chance, part in ((0.02, "\udcff"), (0.02, "\udcc3("), (0.01, "long " * 2000), (0.06, "${%s}" % r.choice(WITH_CONTEXT))):
            if r.random() < chance:
                parts.append(part)
        return '"' + "".join(parts) + '"'

    def simple(self):
        r = self.r
        kind = r.randrange(11)
        if kind < 4:
            return self.text()
        return [
            lambda: str(r.randrange(100)), lambda: f"(-{r.randrange(2**62)})", lambda: "9223372036854775807", lambda: r.choice(FLOATS),
            lambda: "true", lambda: r.choice(["false", "null"]), lambda: r.choice(["3", "./here.txt", "./dir", "/etc/missing-file"]),
        ][kind - 4]()

    def attrs(self, depth, least=0):
        names = self.r.sample(NAMES, self.r.randrange(least, least + 5))
        return "{ " + " ".join(f"{name} = {self.value(depth - 1)};" for name in names if name != "type" or self.r.random() < 0.2) + " }"

    def items(self, count):
        return "[ " + " ".join(self.simple() for _ in range(count)) + " ]"

    def value(self, depth):
        r = self.r
        if r.random() < 0.03:
            return r.choice(ERRORS)
        if depth <= 0 or r.random() < 0.2:
            return self.simple()
        if r.random() < 0.3:
            return self.attrs(depth)
        inner, attrs = lambda: self.value(depth - 1), lambda: self.attrs(depth)
        form = r.choice([
            "(rec ATTRS)", "[ VALUE VALUE ]", "[ VALUE ]", "[ VALUE VALUE VALUE ]", "[ ]", "ITEMS", "(let s = VALUE; in [ s s ])",
            "(let s = VALUE; in { x = s; y = s; })", "{ outPath = VALUE; }", "{ __toString = self: VALUE; b = 2; }",
            "{ __toString = self: self.t; t = TEXT; }", "(if 1 < 2 then VALUE else 3)", "((x: [ x x ]) VALUE)", "((x: { q = x; }) VALUE)",
            "(builtins.genList (i: VALUE) 3)", "(map (x: { a = x; }) [ VALUE 1 ])", '(builtins.trace "msg" VALUE)', '(builtins.warn "w" VALUE)',
            "(builtins.tryEval VALUE)", "drv", "drv.out", "(ATTRS // ATTRS)", "(builtins.mapAttrs (n: v: v) ATTRS)", "(f VALUE)", "(g 1)",
            '(derivation { name = "x"; builder = "b"; system = "s"; outputs = [ "out" "dev" ]; v = SIMPLE; })', "(builtins.seq VALUE 1)",
            "(builtins.toJSON VALUE)", "own",
        ])
        make = {"VALUE": inner, "ATTRS": attrs, "TEXT": self.text, "SIMPLE": self.simple, "ITEMS": lambda: self.items(r.randrange(60, 70))}
        return re.sub("VALUE|ATTRS|TEXT|SIMPLE|ITEMS", lambda word: make[word[0]](), form)

    def file(self):
        depth, kind = self.r.randrange(1, 5), self.r.random()
        if self.way == "sets" or kind < 0.6:
            body = self.attrs(depth, 2)
        else:
            body = self.value(depth) if kind < 0.8 else f"([ {self.value(depth)} ] ++ {self.items(64)})"
        # A derivation with more than 8 names comes without them.
        more = " ".join(f"n{i} = {i};" for i in range(self.r.choice([0, 12])))
        return f'let drv = derivation {{ name = "d"; builder = "b"; system = "s"; {more} }}; in f: g: own: {body}\n'

    def command(self, path):
        r = self.r
        f = r.choice(["(x: x)", "(x: [ x ])", "(x: { a = x; outPath = x; })", "(x: x + 1)"])
        g = r.choice(["(x: ./here.txt)", '(x: "${drv}")', '(x: throw "of Nix")', "(x: { b = x; c = [ x (y: y) ]; })", '(x: { __toString = self: "s"; })', "(x: 1.5)"])
        own = r.choice(["3", '{ a = "own"; }', "[ 1 (1 + 1) ]", '(throw "own")', "(import ./other.nix)", "{ outPath = drv; }"])
        a, b = r.choice(NAMES), r.choice(NAMES)
        words = {"FILE": path, "FUN": f"{f} {g}", "V": f"(import {path} {f} {g} {own})", "A": a, "B": b, "QUOTED": '"' + a.strip('"') + '"'}
        expression = START + re.sub(r"\b(FILE|FUN|V|A|B|QUOTED)\b", lambda word: words[word[0]], r.choice(JSON if self.way == "json" else SETS))
        attribute = r.choice([a, f"{a}.{b}", "a", "a.b"]).replace('"', "")
        command = list(r.choice(COMMANDS[:2] if self.way == "json" else COMMANDS))
        words = {"EXPRESSION": expression, "VALUE": START + words["V"], "PATH": attribute, "SELECT": f"s: s.{a} or s"}
        return [words.get(word, word) for word in command] + r.choice([[], ["--show-trace"]])


JSON = [
    "V", "V", "V", "V", "{ p = V; q = 1; }", "[ 1 V (import ./other.nix) ]", "(let s = V; in [ s s ])", "{ outPath = V; }", "{ __toString = self: V; }",
    "builtins.toJSON V", 'builtins.toFile "x" (builtins.toJSON V)', "map (x: x) [ V ]",
]
SETS = [
    "V", "V.A", "V.A.B", "V.A or 7", "V.A.B or 7", "V ? A", "V ? A.B", "with V; [ a b ]", "(with V; { inherit a c; })", "(V // { a = 1; })",
    "(V // { a = 1; }).A", "({ a = 1; q = 2; } // V)", "builtins.attrNames V", "builtins.attrValues V", 'removeAttrs V [ "a" "b" ]',
    "builtins.intersectAttrs { a = 1; b = 2; c = 3; } V", "builtins.intersectAttrs V { a = 1; b = 2; c = 3; }", "builtins.mapAttrs (n: v: n) V",
    "(let s = V; in s == s)", "V == V", "(let s = V; in [ (s.A or 1) (s ? B) (s.B or 2) (s.A or 1) (builtins.length (builtins.attrNames s)) s ])",
    "builtins.unsafeGetAttrPos QUOTED V", '(let s = V; in builtins.catAttrs "a" [ s { a = 2; } s ])', "(V // { a = 1; } // { zz = 2; } // { b = 3; })",
    "({ a, b ? 3, ... }: [ a b ]) V", "({ a, b }: a) V", 'builtins.getAttr "a" V', 'builtins.hasAttr "a" V',
    "builtins.zipAttrsWith (n: vs: vs) [ V { a = 2; } ]", "(import FILE FUN (V // { late = 1; }))", "builtins.concatMap (n: [ n ]) (builtins.attrNames V)",
    "builtins.toJSON V", '"${V}"', "toString V", "(import ./call.nix V)",
]
COMMANDS = [
    ["nix-instantiate", "--eval", "--strict", "--json", "-E", "EXPRESSION"], ["nix", "eval", "--json", "--impure", "--expr", "EXPRESSION"],
    ["nix-instantiate", "--eval", "--strict", "-E", "EXPRESSION"], ["nix-instantiate", "--eval", "--strict", "--xml", "-E", "EXPRESSION"],
    ["nix-instantiate", "--eval", "-E", "EXPRESSION"], ["nix", "eval", "--impure", "--expr", "EXPRESSION"],
    ["nix-instantiate", "--eval", "--strict", "-E", "VALUE", "-A", "PATH"], ["nix-instantiate", "-E", "VALUE", "-A", "PATH"],
    ["nix", "eval", "--impure", "--expr", "VALUE", "PATH"], ["nix", "eval", "--impure", "--json", "--expr", "VALUE", "--apply", "SELECT"],
]


def run(program, command, folder, store, log=None):
    config = "experimental-features = nix-command\nfsync-metadata = false\nbuild-users-group =\nsandbox = false"
    env = {"PATH": "/none", "HOME": folder, "NIX_REMOTE": store, "NIX_CONFIG": config, "NIX_PATH": "", "TERM": "dumb", "_NIX_EVAL_CORE_THREADS": THREADS}
    if log:
        env["_NIX_EVAL_CORE_LOG"] = log
        env |= {name: value for name, value in os.environ.items() if name == "_NIX_EVAL_CORE_STRESS"}
    command = [TIMEOUT, "-s", "KILL", "60", f"{program}/{command[0]}", *command[1:]]
    result = subprocess.run(command, capture_output=True, cwd=folder, env=env)
    return result.returncode, result.stdout, result.stderr.replace(b"waiting for exclusive access to the Nix store...\n", b"")


def is_known(want, got):
    def rest(result):
        shown = re.sub(rb"(`__toString` must return a string, but got a set: ).*", rb"\1", result[2])
        return *result[:2], re.sub(rb" *\xe2\x80\xa6 from call site\n( +at .*\n(.*\|.*\n)*( +\d+\|\n)?)?\n", b"", shown)

    call = b"from call site"
    return rest(want) == rest(got) and want[2].count(call) >= got[2].count(call)


def with_names(command, text):
    words = re.findall(r'"x y"|"é"|[A-Za-z_][A-Za-z0-9_]*', text)
    keywords = {"let", "in", "if", "then", "else", "assert", "with", "rec", "inherit", "or"}
    names = " ".join(f"{word} = 1;" for word in dict.fromkeys(words) if word not in keywords)
    return [word.replace(START, f"let names = {{ {names} }}; {START[4:]}") for word in command]


def compare(way, seed, number, folder, package):
    program = Program(random.Random(f"{seed}/{number}"), way)
    path = f"{folder}/v{number}.nix"
    text = program.file()
    with open(path, "wb") as file:
        file.write(text.encode("utf-8", "surrogateescape"))
    command = program.command(f"./v{number}.nix")
    stores = [f"local?root={folder}/{name}" for name in ("one", "two")] if program.r.random() < 0.5 else ["dummy://"] * 2
    log = f"{folder}/log{number}"
    if os.environ.get("CACHE") == "full":
        run(package, command, folder, stores[1].replace("two", "three"), "/dev/null")
    want, got = run(NIX, command, folder, stores[0]), run(package, command, folder, stores[1], log)
    lines = open(log).read() if os.path.exists(log) else ""
    counts = dict(re.findall(r"([a-z-]+) (\d+)", lines))
    known = is_known(want, got)
    if want != got and not known and "--show-trace" not in command and b"(stack trace truncated" in want[2] + got[2]:
        both = [run(program, [*command, "--show-trace"], folder, store) for program, store in zip((NIX, package), stores)]
        known = is_known(*both)
    by_order = False
    if want != got and not known:
        both = [run(program, with_names(command, text), folder, store) for program, store in zip((NIX, package), stores)]
        known = by_order = is_known(*both)
    if want == got:
        os.remove(path)
        state = "same"
    else:
        state = "known" if known else "different"
        with open(f"{folder}/{state}{number}", "wb") as file:
            file.write(repr(command).encode() + b"\n\n-- Nix %d\n%b%b\n-- now %d\n%b%b" % (*want, *got))
    if lines:
        os.remove(log)
    again = re.search(r"^again .*", lines, re.M)
    return state, by_order, lines.startswith("on"), again and re.sub(r"'.*'|/\S+", "..", again[0]), [int(counts.get(name, 0)) for name in COUNTS], number


def main(way, count, seed, package):
    folder = os.environ.get("VALUES") or tempfile.mkdtemp(prefix="values-")
    os.makedirs(f"{folder}/dir", exist_ok=True)
    files = {"here.txt": "text", "dir/one": "1", "other.nix": '{ a = [ 1 2 ./here.txt ]; b.c = "other"; }', "call.nix": "s: [ (s.a or 1) (builtins.attrNames s) (s ? b) ]"}
    for name, text in files.items():
        with open(f"{folder}/{name}", "w") as file:
            file.write(text)
    # A new store has other messages.
    for name in ("one", "two", "three"):
        run(NIX, ["nix-instantiate", "-E", 'derivation { name = "n"; builder = "b"; system = "s"; }'], folder, f"local?root={folder}/{name}")
    states, again, bad, worked, ordered = collections.Counter(), collections.Counter(), [], 0, 0
    calls, users = [0] * len(COUNTS), [0] * len(COUNTS)
    with concurrent.futures.ThreadPoolExecutor(JOBS) as pool:
        for state, by_order, is_on, began_again, counts, number in pool.map(lambda number: compare(way, seed, number, folder, f"{package}/bin"), range(count)):
            states[state] += 1
            worked += is_on
            ordered += by_order
            again[began_again] += 1
            calls = [a + b for a, b in zip(calls, counts)]
            users = [a + (b > 0) for a, b in zip(users, counts)]
            if state == "different":
                bad.append(f"{folder}/{state}{number}")
    for file in bad[:20]:
        print(file)
    print(f"{way}: {count} commands, {states['same']} the same, {states['known']} known ({ordered} by the order of names), {len(bad)} different. The evaluator worked in {worked}: "
          + ", ".join(f"{name} {n} in {commands}" for name, n, commands in zip(COUNTS, calls, users)))
    for why, number in again.most_common():
        if why:
            print(f"  {number} times {why}")
    if not bad and not states["known"] and "VALUES" not in os.environ:
        subprocess.run(["chmod", "-R", "u+w", folder], check=True)
        shutil.rmtree(folder)
    return bool(bad) or not calls[COUNTS.index("json" if way == "json" else "attributes")]


if __name__ == "__main__":
    if len(sys.argv) != 5 or sys.argv[1] not in ("json", "sets"):
        sys.exit(__doc__)
    sys.exit(main(sys.argv[1], int(sys.argv[2]), int(sys.argv[3]), os.path.realpath(sys.argv[4])))
