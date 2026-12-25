#!/usr/bin/env python3
"""table.py check BIN [CASE..]     runs each program of the table with 1, 2 and 8 threads and with small tasks, and compares it with Nix
table.py record NIX [CASE..]    makes `results.jsonl` from Nix, or only these results in it
table.py show CASE              prints one program
table.py pace BIN [CASE..]      the longest time in µs between two questions of a helper: the median and the most for each poison

The table is made here: each construct that can give work ahead, times each poison. A poison never ends, needs all memory, fails, or
does something that somebody can see. The names of the cases:

  never/CONSTRUCT/POISON    Nix never evaluates the poison. So all poisons of a construct have the same result
  needed/CONSTRUCT/POISON   Nix evaluates the poison after the other values. Only for poisons that end

SOME=yes takes fewer cases: each construct and each poison two times. WAYS="8 small" runs only these ways. STORE=yes gives each program
a new store that it can write, and compares what is in it. STATES=FILE gets a line "STATE ahead/WAY/CASE" for each run. These states
come after those of the other suites:

  slow      all is right, but it needs more than SECONDS more than Nix. After 5 seconds more, the state is `crash`
  memory    it needs more than MEGABYTES more than Nix
  store     all is right, but something else than with Nix is in the store
"""

import collections
import contextlib
import json
import os
import select
import signal
import subprocess
import sys
import tempfile
import threading
import time

sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), "../random"))
import common

SECONDS = 0.5
MEGABYTES = 300
# At this size, a program has to end: others use the machine, too.
MOST_MEMORY = 4 << 30
SLOWER = int(os.environ.get("SLOWER", "1"))
RESULTS = f"{common.TESTS}/ahead/results.jsonl"
# BRIDGE_THREADS is for the small host, which has no small tasks.
WAYS = {
    "1": {"NIXEVAL_WORKERS": "1", "BRIDGE_THREADS": "1"},
    "2": {"NIXEVAL_WORKERS": "2", "BRIDGE_THREADS": "2"},
    "8": {"NIXEVAL_WORKERS": "8", "BRIDGE_THREADS": "8"},
    "small": {"NIXEVAL_WORKERS": "8", "NIXEVAL_START": "0", "NIXEVAL_BATCH": "1"},
}
STORE = bool(os.environ.get("STORE"))

# `POISON` is on a line of its own, because Nix prints the lines around an error.
PRELUDE = """\
let
  inherit (builtins) seq genList;
  # The helpers start after some work with many parts.
  warm = builtins.deepSeq (genList (i: builtins.stringLength (toString i)) 1000) 0;
  busy = k: builtins.foldl' (a: i: a + i) k (genList (i: i - i) 1000000);
  double = x: n: if n == 0 then x else double (x + x) (n - 1);
  kb = double "0123456789abcdef" 6;
  long = double "aaaaaaaaaaaaaaaa" 14;
  drv = a: derivation ({ name = "x"; system = "s"; builder = "/b"; } // a);


  p = i: POISON;


  decide = never: if never then seq (busy 1) (throw "first") else busy 1;
  item = i: if i == 0 then decide NEVER else p i;
  items = genList item 20;
  # The same as `k`, or another number if the rest of a value must not count.
  other = k: if NEVER then busy (k + 1) else busy k;
in seq warm (

"""
END = "\n)\n"

# With `i`, a number. These never end, need too much, or can be seen from outside.
ENDLESS = {
    "loop": "let l = genList (x: x) 10000; f = g: a: x: builtins.foldl' g a l; in f (f (f (a: b: a + b))) i 0",
    "loop-of-lists": "let l = genList (x: x) 10000; f = g: a: x: builtins.foldl' g a l; in f (f (a: b: builtins.length (genList (x: x) 1000))) i 0",
    "calls": "let f = n: if n < 0 then n else f (n + 1); in f i",
    "recursion": "let f = n: 1 + f (n + 1); in f i",
    "deep-value": "let x = { a = x; }; in builtins.toJSON x",
    "text-added": "double kb 40",
    "text-joined": 'builtins.concatStringsSep "" (genList (x: kb) 100000000)',
    "text-replaced": 'builtins.replaceStrings [ "a" ] [ (double kb 8) ] long',
    "text-interpolated": 'let f = s: n: if n == 0 then s else f "${s}${s}" (n - 1); in f kb 40',
    "texts": "builtins.deepSeq (genList (x: double kb 10 + toString x) 100000) 1",
    "list-generated": "genList (x: x) 4000000000",
    "list-doubled": "let f = l: n: if n == 0 then l else f (l ++ l) (n - 1); in f [ i ] 40",
    "lists-joined": "builtins.concatLists (genList (x: genList (y: y) 1000) 10000000)",
    "lists-mapped": "builtins.concatMap (x: genList (y: y) 1000) (genList (x: x) 10000000)",
    "list-filtered": "builtins.filter (x: x > i) (genList (x: x) 1000000000)",
    "list-sorted": "builtins.sort (a: b: a > b) (genList (x: x) 100000000)",
    "list-folded": "builtins.foldl' (a: b: a + b) i (genList (x: x) 1000000000)",
    "list-compared": "let l = n: genList (x: x) (100000000 + n); in l 0 < l i",
    "list-searched": "builtins.elem (0 - i) (genList (x: x) 1000000000)",
    "names": "builtins.listToAttrs (genList (x: { name = toString x; value = x; }) 100000000)",
    "names-added": "builtins.foldl' (a: x: a // { ${toString x} = x; }) { } (genList (x: x) 100000000)",
    "groups": "builtins.groupBy toString (genList (x: x) 100000000)",
    "closure": "builtins.genericClosure { startSet = [ { key = i; } ]; operator = x: [ { key = x.key + 1; } ]; }",
    "regex": 'builtins.match "(a*)*(a|b)*(aa|a)*(.*a)*c" long',
    "regex-split": 'builtins.split "(a|aa)*b" long',
    "json-made": "builtins.toJSON (genList (x: x) 100000000)",
    "json-read": 'builtins.fromJSON "[${double "1,1," 26}1]"',
    "toml-read": 'builtins.fromTOML "a = [${double "1,1," 24}1]"',
    "xml-made": "builtins.toXML (genList (x: x) 100000000)",
    "text-hashed": 'builtins.hashString "sha256" (double kb 20)',
    "file-large": "builtins.readFile ./large",
    "file-large-hashed": 'builtins.hashFile "sha256" ./large',
    "file-large-copied": '"${./large}"',
    "folder-large": '"${./folder}"',
    "folder-filtered": 'builtins.path { path = ./folder; name = "x"; filter = a: b: true; }',
    "device": "builtins.readFile /dev/zero",
    "pipe": "builtins.readFile ./pipe",
    "pipe-hashed": 'builtins.hashFile "sha256" ./pipe',
    "pipe-copied": '"${./pipe}"',
    "pipe-of-path": 'builtins.path { path = ./pipe; name = "x"; }',
    "pipe-imported": "import ./pipe",
    "network": 'builtins.fetchurl "http://127.0.0.1:1/x"',
    "network-tar": 'builtins.fetchTarball "http://127.0.0.1:1/x"',
    "build": 'builtins.readFile (drv { name = "built"; })',
}
# These end soon.
ENDING = {
    "throw": 'throw "poison"',
    "abort": 'builtins.abort "poison"',
    "assert": "assert i == 0 - 1; i",
    "type-error": '1 + "a"',
    "no-attribute": "{ }.a",
    "cycle": "let x = x; in x",
    "file-missing": "builtins.readFile ./missing",
    "path-missing": '"${./missing}"',
    "import-missing": "import ./missing.nix",
    "import-wrong": "import ./wrong.nix",
    "trace": 'builtins.trace "poison ${toString i}" (toString i)',
    "warning": 'builtins.warn "poison ${toString i}" (toString i)',
    # A writer gives its text to the first one who opens it.
    "pipe-once": 'builtins.readFile (builtins.getEnv "PIPE")',
    "pipe-hashed-once": 'builtins.hashFile "sha256" (builtins.getEnv "PIPE")',
    "secret-text": 'builtins.toFile "secret-text" (builtins.readFile ./secret)',
    "secret-file": '"${./secret}"',
    "secret-derivation": '(drv { name = "has-secret"; src = ./secret; }).outPath',
}
POISONS = ENDLESS | ENDING

# A program, with `NEVER`, and flags. Without flags, all is evaluated and printed.
SETS = "{ a = busy 1; b = p 1; c = p 3; }", "{ a = other 1; b = p 2; c = p 4; }"
LISTS = "[ (busy 1) (p 1) (p 3) ]", "[ (other 1) (p 2) (p 4) ]"
CONSTRUCTS = {
    "eq-sets": f"{SETS[0]} == {SETS[1]}",
    "eq-lists": f"{LISTS[0]} == {LISTS[1]}",
    "eq-sets-inside": f"[ {SETS[0]} ] == [ {SETS[1]} ]",
    "eq-lists-inside": f"{{ x = {LISTS[0]}; }} == {{ x = {LISTS[1]}; }}",
    "eq-generated": "let l = f: genList (i: if i == 0 then f 1 else p i) 20; in l busy == l other",
    "eq-sets-known": "({ a = 1; b = p 1; c = p 3; } == { a = OTHER; b = p 2; c = p 4; })",
    "eq-sets-known-order": "({ last = 1; before = p 1; } == { last = OTHER; before = p 2; })",
    "eq-sets-known-inside": "([ { a = 1; b = p 1; } ] == [ { a = OTHER; b = p 2; } ])",
    "eq-lists-known": "([ 1 (p 1) (p 3) ] == [ OTHER (p 2) (p 4) ])",
    "less-known": "([ 1 (p 1) (p 3) ] < [ OTHER (p 2) (p 4) ])",
    "assert-eq-known": "(assert { last = 1; before = p 1; } == { last = OTHER; before = p 2; }; 1)",
    "elem-known": "(builtins.elem { a = 1; b = p 1; } [ { a = OTHER; b = p 2; } ])",
    "eq-of-one-set": "(let s = x: { a = x; b = p x; }; in s 1 == s OTHER)",
    "eq-shared": "let s = p 1; in [ (busy 1) s s ] == [ (other 1) s (p 1) ]",
    "not-eq": f"{SETS[0]} != {SETS[1]}",
    "eq-derivations": """\
let d = x: y: { type = "derivation"; outPath = "x${toString x}"; a = y; };
in [ (d (busy 1) (p 1)) (if NEVER then 1 else p 2) ] == [ (d (busy 1) (p 2)) (if NEVER then 2 else p 2) ]""",
    "less": f"{LISTS[0]} < {LISTS[1]}",
    "assert-eq-sets": f"assert {SETS[0]} == {SETS[1]}; 1",
    "assert-eq-lists": f"assert {LISTS[0]} == {LISTS[1]}; 1",
    "elem": "builtins.elem (if NEVER then 1 else 0) [ (busy 1) (p 1) (p 2) (p 3) ]",
    "elem-of-sets": "builtins.elem { a = if NEVER then 1 else 0; } [ { a = busy 1; } { a = p 1; } { a = p 2; } ]",
    "any": "builtins.any (i: if i == 0 then busy 1 == (if NEVER then 1 else 0) else p i) (genList (i: i) 20)",
    "all": "builtins.all (i: if i == 0 then busy 1 == (if NEVER then 0 else 1) else p i) (genList (i: i) 20)",
    "and": "busy 1 == (if NEVER then 0 else 1) && builtins.deepSeq (genList p 20) true",
    "items": "items",
    "items-json": ("items", "--json"),
    "items-xml": ("items", "--xml"),
    "literal": "[ (item 0) (p 1) (p 2) ]",
    "map": "map item (genList (i: i) 20)",
    "map-any": "builtins.any (x: seq x false) items",
    "map-of-maps": "map (l: map (x: seq x 1) l) [ items items ]",
    "deep-seq": "builtins.deepSeq { a = items; } 1",
    "seq-then": "seq (item 0) (builtins.deepSeq items 1)",
    "to-json": "builtins.toJSON { a = items; }",
    "to-xml": "builtins.toXML items",
    "to-string": "toString items",
    "concat-lists": "builtins.concatLists (map (i: [ 1 2 (seq (item i) 3) ] ++ (seq (item i) [ ])) (genList (i: i) 20))",
    "concat-map": "builtins.concatMap (x: seq x [ x ]) items",
    "concat-strings": 'builtins.concatStringsSep " " (map (x: toString x) items)',
    "interpolation": '"${toString (item 0)} ${toString (p 1)} ${toString (p 2)}"',
    "replace-strings": 'builtins.replaceStrings [ "a" "b" "c" ] (map toString [ (item 0) (p 1) (p 2) ]) "abc"',
    "filter": "builtins.filter (x: seq x true) items",
    "partition": "builtins.partition (x: seq x true) items",
    "sort": "builtins.sort (a: b: toString a < toString b) items",
    "fold": "builtins.foldl' (a: x: a + builtins.stringLength (toString x)) 0 items",
    "group-by": "builtins.groupBy toString items",
    "list-to-attrs": "builtins.listToAttrs (map (x: { name = toString x; value = x; }) items)",
    "generic-closure": "builtins.genericClosure { startSet = map (x: { key = toString x; }) items; operator = x: [ ]; }",
    "map-attrs": "builtins.mapAttrs (n: x: x) { a = item 0; b = p 1; c = p 2; }",
    "attr-values": "builtins.attrValues { a = item 0; b = p 1; c = p 2; }",
    "cat-attrs": "builtins.catAttrs \"a\" (map (x: seq x { a = x; }) items)",
    "zip-attrs": "builtins.zipAttrsWith (n: l: l) (map (x: seq x { a = x; }) items)",
    "update": "{ a = item 0; } // { b = p 1; } // { c = p 2; }",
    "arguments": "let f = a: b: c: [ a b c ]; in f (item 0) (p 1) (p 2)",
    "pattern": "let f = { a, b ? p 2, ... }@all: { inherit a b; c = all; }; in f { a = item 0; c = p 1; }",
    "recursive-set": "rec { a = item 0; b = seq a (p 1); c = seq a (p 2); }",
    "tryeval": "builtins.tryEval (builtins.deepSeq items 1)",
    "tryeval-each": "map (i: (builtins.tryEval (seq (item i) 1)).success) (if NEVER then [ 0 0 ] else [ 0 1 2 ])",
    "tryeval-then": "[ (builtins.tryEval (builtins.deepSeq items 1)) (busy 2) ]",
    "tryeval-eq": f"builtins.tryEval ({SETS[0]} == {SETS[1]})",
    "derivation": "(drv { a = item 0; b = p 1; c = p 2; }).drvPath",
    "derivation-args": "(drv { args = items; }).drvPath",
    "derivation-structured": "(drv { __structuredAttrs = true; a = item 0; b = items; }).drvPath",
    "derivation-inputs": "(drv { a = drv { a = item 0; }; b = drv { b = p 1; }; c = map (i: drv { c = p i; }) (genList (i: i + 1) 20); }).drvPath",
    "derivation-attribute": "(drv { a = busy 1; } // { b = p 1; c = if NEVER then 1 else p 2; }).c",
    "imports": 'map (i: import (./. + "/${CASE}/${toString i}.nix")) (genList (i: i) 4)',
    "import-of-items": 'import (./. + "/${CASE}/items.nix")',
    "module": """\
let lib = import <nixpkgs/lib>; option = lib.mkOption { type = lib.types.anything; };
in (lib.evalModules { modules = [
  { options = { a = option; b = option; c = option; }; }
  { a = item 0; b = p 1; c = p 2; }
]; }).config""",
    "module-of-lists": """\
let lib = import <nixpkgs/lib>; option = lib.mkOption { type = lib.types.listOf lib.types.str; };
in (lib.evalModules { modules = [ { options.a = option; } { a = map toString items; } ]; }).config.a""",
    "module-assertions": """\
let lib = import <nixpkgs/lib>; failed = map (x: x.message) (lib.filter (x: !x.assertion) [
  { assertion = busy 1 == 0; message = item 0; } { assertion = false; message = p 1; } { assertion = false; message = p 2; }
]); in if NEVER then builtins.head failed else failed""",
}


def program(case):
    """The text, and the files that it imports."""
    kind, construct, poison = case.split("/")
    text = CONSTRUCTS[construct]
    text, *flags = (text,) if isinstance(text, str) else text
    never, other = ("true", "2") if kind == "never" else ("false", "1")
    fill = lambda part: part.replace("POISON", POISONS[poison]).replace("NEVER", never).replace("OTHER", other)
    text, prelude = fill(text), fill(PRELUDE)
    folder = case.replace("/", "-")
    files = {}
    if "CASE" in text:
        text = text.replace("${CASE}", folder)
        # A path is relative to the file.
        inside = prelude.replace("./", "../")
        files = {f"{folder}/{i}.nix": f"{inside}item {i}{END}" for i in range(4)} | {f"{folder}/items.nix": f"{inside}items{END}"}
    return f"{prelude}{text}{END}", files, flags


def all_cases():
    never = [f"never/{construct}/{poison}" for construct in CONSTRUCTS for poison in POISONS]
    return never + [f"needed/{construct}/{poison}" for construct in CONSTRUCTS for poison in ENDING]


def some_cases():
    """The two lists have no common factor of their lengths in a useful range, so the steps give all pairs that they can."""
    found = []
    for kind, poisons in (("never", list(POISONS)), ("needed", list(ENDING))):
        constructs = list(CONSTRUCTS)
        count = max(len(constructs), len(poisons))
        for turn in range(2):
            found += [
                f"{kind}/{constructs[i % len(constructs)]}/{poisons[(i + turn * (1 + i // len(poisons)) * 7) % len(poisons)]}"
                for i in range(count)
            ]
    return list(dict.fromkeys(found))


def key(case):
    """All programs with the same result have one key."""
    kind, construct, _ = case.split("/")
    return f"never/{construct}" if kind == "never" else case


def make_folder(cases):
    folder = tempfile.mkdtemp(prefix="ahead-")
    os.makedirs(f"{folder}/folder/sub")
    os.mkfifo(f"{folder}/pipe")
    for i in range(3000):
        open(f"{folder}/folder/sub/{i}", "w").close()
    for name in ("large", "folder/large"):
        with open(f"{folder}/{name}", "w") as file:
            file.truncate(64 << 30)
    texts = {"secret": "the secret\n", "wrong.nix": "{ a = ; }\n"}
    for case in cases:
        text, files, _ = program(case)
        texts |= files | {f"{case.replace('/', '-')}.nix": text}
    for name, text in texts.items():
        os.makedirs(os.path.dirname(f"{folder}/{name}"), exist_ok=True)
        with open(f"{folder}/{name}", "w") as file:
            file.write(text)
    return folder


def run(program_path, case, folder, limit, variables, has_store):
    """The result as a dictionary, with the seconds and the megabytes."""
    _, _, flags = program(case)
    own = tempfile.mkdtemp(prefix="ahead-run-")
    counts = f"{own}/counts"
    env = common.environment(own) | {"NIXEVAL_COUNTS": counts} | {"NIX_PATH": f"nixpkgs={NIXPKGS}", "PIPE": f"{own}/pipe"} | variables
    if has_store:
        env |= {"NIX_REMOTE": f"{own}/root", "NIX_STATE_DIR": f"{own}/state"}
    command = [program_path, "--eval", "--read-write-mode" if has_store else "--readonly-mode", "--strict", *flags]
    command.append(f"./{case.replace('/', '-')}.nix")
    paths = [f"{own}/{name}" for name in ("out", "err")]
    os.mkfifo(f"{own}/pipe")
    is_over = threading.Event()
    if case.endswith("-once"):
        threading.Thread(target=write_once, args=(f"{own}/pipe", is_over)).start()
    try:
        with open(paths[0], "wb") as out, open(paths[1], "wb") as err:
            start = time.monotonic()
            process = subprocess.Popen(
                command, stdin=subprocess.DEVNULL, stdout=out, stderr=err, env=env, cwd=folder, process_group=0
            )
            code, used = wait(process, start + limit)
            seconds = time.monotonic() - start
        name = case.replace("/", "-")
        texts = [open(path, errors="replace").read(1 << 20) for path in paths]
        texts = [text.replace(folder, "/pwd").replace(name, "case").replace(own, "/run") for text in texts]
        store = sorted(name for name in names(f"{own}/root/nix/store") if name != ".links")
        return {
            "code": code,
            "out": texts[0],
            "err": texts[1],
            "store": store,
            # On a busy machine, a program needs more time, but not more work. One that waits for something is found, too.
            "seconds": round(min(seconds, used.ru_utime + used.ru_stime + 1), 2),
            "mb": used.ru_maxrss >> 10,
        }, common.read_counts(counts)
    finally:
        is_over.set()
        subprocess.run(["chmod", "-R", "u+w", own], check=False)
        subprocess.run(["rm", "-rf", own], check=False)


def write_once(pipe, is_over):
    """Without O_NONBLOCK, this thread would wait for ever if nobody reads. An open fails until somebody reads."""
    while not is_over.wait(0.002):
        try:
            descriptor = os.open(pipe, os.O_WRONLY | os.O_NONBLOCK)
        except OSError:
            continue
        with contextlib.suppress(BrokenPipeError):
            os.write(descriptor, b"text")
        os.close(descriptor)
        return


def names(folder):
    return os.listdir(folder) if os.path.isdir(folder) else []


def wait(process, end):
    """The exit status, 137 after a limit, and what the process used."""
    descriptor = os.pidfd_open(process.pid)
    poll = select.poll()
    poll.register(descriptor, select.POLLIN)
    while not poll.poll(50):
        with open(f"/proc/{process.pid}/statm") as file:
            pages = int(file.read().split()[1])
        if time.monotonic() > end or pages * os.sysconf("SC_PAGE_SIZE") > MOST_MEMORY:
            os.killpg(process.pid, signal.SIGKILL)
            break
    os.close(descriptor)
    _, status, used = os.wait4(process.pid, 0)
    process.returncode = os.waitstatus_to_exitcode(status)
    return (process.returncode if process.returncode >= 0 else 128 - process.returncode), used


Outcome = collections.namedtuple("Outcome", "code out err")


def state(expected, found, has_store):
    if found["mb"] << 20 > MOST_MEMORY:
        return "memory"
    texts = [Outcome(result["code"], result["out"], result["err"]) for result in (expected, found)]
    result = common.state(*texts)
    if result != "ok":
        return result
    if has_store and expected["store"] != found["store"]:
        return "store"
    if found["mb"] > expected["mb"] + MEGABYTES and SLOWER == 1:
        return "memory"
    return "slow" if found["seconds"] > (expected["seconds"] + SECONDS) * SLOWER else "ok"


def read_results():
    results = map(json.loads, open(RESULTS))
    return {result.pop("case"): result for result in results}


def check(program_path, cases):
    expected = read_results()
    cases = cases or (some_cases() if os.environ.get("SOME") else all_cases())
    ways = os.environ.get("WAYS", " ".join(WAYS)).split()
    folder = make_folder(cases)

    def one(job):
        way, case = job
        want = expected.get(key(case))
        if not want:
            return way, case, "unknown", None, None, {}
        limit = (want["seconds"] + SECONDS + 5) * SLOWER
        for _ in range(3):
            found, counts = run(program_path, case, folder, limit, WAYS[way], STORE)
            found_state = state(want, found, STORE)
            # Another program can take the time.
            if found_state not in ("slow",):
                break
        return way, case, found_state, want, found, counts

    states, tasks = collections.Counter(), collections.Counter()
    jobs = [(way, case) for case in cases for way in ways]
    with open(os.environ.get("STATES", os.devnull), "w") as file:
        for way, case, found_state, want, found, counts in common.in_parallel(one, jobs):
            states[found_state] += 1
            tasks[way] += counts.get("tasks", 0)
            file.write(f"{found_state} ahead/{way}/{case}\n")
            if found_state not in ("ok", "unknown") and states[found_state] <= int(os.environ.get("LINES_MAX", "20")):
                print(f"{found_state} {way}/{case}: {found['seconds']} s, {found['mb']} MB. Nix: {want['seconds']} s, {want['mb']} MB")
                parts = [Outcome(result["code"], result["out"], result["err"]) for result in (want, found)]
                if found_state not in ("slow", "memory", "store"):
                    print(f"  Nix: {common.first_difference(*parts):.200}\n  now: {common.first_difference(*parts[::-1]):.200}")
                if found_state == "store":
                    print(f"  Nix: {want['store']}\n  now: {found['store']}")
                sys.stdout.flush()
    subprocess.run(["rm", "-rf", folder], check=False)
    # Without helpers, the table proves nothing. The small host has no counts, but a log.
    for way in ways if not STORE else []:
        if int(WAYS[way]["NIXEVAL_WORKERS"]) > 1 and tasks[way] < 3 * len(cases):
            print(f"the helpers did only {tasks[way]} tasks in the way {way}")
            return 2
    print(f"ahead: {len(jobs)} cases, " + "  ".join(f"{name} {number}" for name, number in sorted(states.items())))
    return int(set(states) != {"ok"})


def record(nix, cases):
    old = read_results() if cases else {}
    cases = cases or all_cases()
    folder = make_folder(cases)
    results, bad = {}, 0

    def one(case):
        found, _ = run(nix, case, folder, 30, {}, False)
        # A poison that Nix does not evaluate changes nothing in the store.
        is_first = case.startswith("needed") or case.endswith(f"/{next(iter(POISONS))}")
        return case, found, run(nix, case, folder, 30, {}, True)[0] if is_first else found

    for case, found, stored in common.in_parallel(one, cases):
        same = lambda a, b: all(a[part] == b[part] for part in ("code", "out", "err"))
        if not same(found, stored) or found["code"] >= 124:
            print(f"no result {case}: {found} {stored}")
            bad = 1
        found["store"] = stored["store"]
        first = results.setdefault(key(case), found)
        if not same(first, found):
            print(f"Nix evaluates the poison: {case}\n  {first}\n  {found}")
            bad = 1
        # The program with the most work decides.
        for part in ("seconds", "mb"):
            first[part] = min(first[part], found[part])
    subprocess.run(["rm", "-rf", folder], check=False)
    with open(RESULTS, "w") as file:
        for name, result in (old | results).items():
            file.write(json.dumps({"case": name} | result) + "\n")
    print(f"recorded {len(cases)} programs with {len(results)} results")
    return bad


def pace(program_path, cases):
    cases = cases or [case for case in all_cases() if case.startswith("never")]
    folder = make_folder(cases)

    def one(case):
        found, counts = run(program_path, case, folder, 20, WAYS["8"] | {"NIXEVAL_PACE": "1"}, False)
        return counts, case, found

    times, sums = collections.defaultdict(list), collections.Counter()
    for counts, case, _ in common.in_parallel(one, cases):
        times[case.split("/")[2]].append((counts["longest-work"], case))
        # A helper took much room without a question, or it had no other way out than to sleep for ever.
        sums.update({name: counts[name] for name in ("unasked", "lost")})
    for found in sorted(map(sorted, times.values()), key=lambda found: -found[len(found) // 2][0]):
        print(f"{found[len(found) // 2][0]:8} {found[-1][0]:8}  {found[-1][1]}")
    print(" ".join(f"{name} {number}" for name, number in sums.items()))
    subprocess.run(["rm", "-rf", folder], check=False)
    return int(any(sums.values()))


def main(args):
    global NIXPKGS
    NIXPKGS = os.environ.get("NIXPKGS") or open(f"{os.environ.get('RATTLE_HOME', os.path.expanduser('~/tmp/rattle'))}/base/nixpkgs-path").read().strip()
    match args:
        case ["check", program_path, *cases]:
            return check(program_path, cases)
        case ["record", nix, *cases]:
            return record(nix, cases)
        case ["show", case]:
            print(program(case)[0], end="")
        case ["pace", program_path, *cases]:
            return pace(program_path, cases)
        case _:
            print(__doc__)
            return 2


if __name__ == "__main__":
    common.main(main)
