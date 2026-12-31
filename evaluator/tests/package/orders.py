#!/usr/bin/env python3
"""orders.py PACKAGE [PART..]    results of PACKAGE, a Nix with the evaluator, that depend on the order of the evaluation, against Nix 2.36.0

answers  a second pass gets the answers of Nix from the first one. A wrong one gives another error, or a value in place of an error
printed  a value without --strict: which parts have a value
results  more output after a new start of the program, for commands with several results, and the objects in the store
numbers  the code of Nix visits a set whose names it got in another order than its parser would have made them
repeated empty sets in a printed value: the second one of the same set is «repeated», and another one is not
reload   `nix repl`: a file with an error keeps this error until `:r`
stack    the stack of Nix is full at each place of the change between the two evaluators
stop     Ctrl-C while Nix works between two questions: the program ends
busy     many questions while other programs use the processors: at most 1.3 times the time of Nix. It needs NIXPKGS
limits   work that must not grow with the square of the number of values, against the time of Nix

Each command runs with 1, 2 and 8 threads. The output, the messages and the exit status have to be those of Nix. It is good only if the
evaluator worked, and if some commands began again.
JOBS=N (default 5) is for this script, ROUNDS=N (default 2) runs each command so many times. NIXPKGS=FOLDER prints packages, too."""

import collections
import concurrent.futures
import contextlib
import ctypes
import math
import os
import platform
import re
import resource
import shutil
import signal
import struct
import subprocess
import sys
import tempfile
import time

NIX = os.path.dirname(os.environ.get("NIX_ORACLE", "/nix/store/2k0k60h2bzva1ic8smphmppq7d5fi5s3-nix-2.36.0/bin/nix-instantiate"))
JOBS = int(os.environ.get("JOBS", "5"))
ROUNDS = int(os.environ.get("ROUNDS", "2"))
THREADS = ("1", "2", "8")

# The helpers have work, so an error needs a second pass. `p` is ready then, and only the second call of the function runs again.
WORK = """work = i: builtins.foldl' (a: b: a + b) i (builtins.genList (x: x) 3000); id = x: x;
  many = builtins.stringLength (builtins.toJSON (map work (builtins.genList (i: i) 3000)));"""
FILES = {
    "other-error.nix": "f: let %s in rec { p = f (throw \"A\"); q = builtins.seq many (builtins.seq p (f (throw \"B\")).get); }",
    "value-for-error.nix": "f: let %s in rec { p = f (id 1); q = builtins.seq many (builtins.seq p (let r = f (id 2); in if r.get == 2 then throw \"right\" else 5)); }",
    "other-text.nix": "f: let %s in rec { p = f (id 1); q = builtins.seq many (builtins.seq p (let r = f (id 2); in if r.get == 2 then throw \"right\" else throw \"wrong ${toString r.get}\")); }",
    "unneeded.nix": "g: let %s in rec { p = g { a = id 1; k = true; }; q = builtins.seq many (builtins.seq p (builtins.seq (g { a = throw \"nobody needs this\"; k = false; }) (throw \"right\"))); }",
    # A helper stops at `g`, so it does not try the endless value.
    "endless.nix": """g: let %s endless = i: let l = builtins.genList (x: x) 10000; f = builtins.foldl'; in f (a: b: f (a: b: f (a: b: a + b) a l) a l) i l; in rec {
      p = g { a = id 1; k = true; }; q = builtins.seq many (builtins.seq p (builtins.seq (g { a = endless (g { a = 1; k = true; }); k = false; }) (throw "right"))); }""",
    "recursion.nix": """n: let %s v = n.self (n.same 1 2); in { q = builtins.seq many (n.same v v); r = builtins.seq many (n.same v 1);
      s = builtins.seq many (n.hold (n.same v 1)).get; t = builtins.seq many (n.pass v); }""",
    # Two calls whose arguments have the same text and another context.
    "context.nix": """f: let %s text = "/nix/store/00000000000000000000000000000000-x"; other = "/nix/store/00000000000000000000000000000000-y";
      one = builtins.appendContext text { ${text} = { path = true; }; }; two = builtins.appendContext text { ${other} = { path = true; }; };
      in rec { p = builtins.seq one (f one); q = builtins.seq many (builtins.seq p.get (builtins.seq two (let r = f two; in
      if builtins.getContext r.get ? ${other} then throw "right" else 5))); }""",
    "same-list.nix": """f: let %s in rec { p = f [ (id 1) 2 { a = id 3; } ]; q = builtins.seq many (builtins.seq p.get (let r = f [ (id 1) 2 { a = id 4; } ]; in
      if (builtins.elemAt r.get 2).a == 4 then throw "right" else 5)); }""",
    # In the second pass, the comparison of arguments calls functions of Nix, and the log of the calls gets shorter.
    "long-log.nix": """{ f, g, n, m }: let %s slow = k: c: builtins.foldl' (a: i: a + f (i + k)) 0 (builtins.genList (i: i) c); ready = slow 1 n; in rec {
      p = g { a = id 1; k = true; }; q = builtins.seq many (builtins.seq ready (builtins.seq p (builtins.seq (g { a = slow 1000000 m; k = false; }) (throw "right")))); }""",
    "many-calls.nix": """{ f, g, n }: let %s slow = k: builtins.foldl' (a: i: a + f (i + k)) 0 (builtins.genList (i: i) n); ready = slow 1; in rec {
      q = builtins.seq many (builtins.seq ready (builtins.seq (g { a = slow 2; }) (builtins.seq (g { a = slow 3; }) (throw "end")))); }""",
    # The names in `c` read the sets that a helper has evaluated, after so many errors that one thread goes on alone.
    "shared-sets.nix": """let %s named = letter: value: builtins.listToAttrs (builtins.genList (i: { name = "${letter}${toString i}"; value = value i; }) 50);
      sets = named "c" (i: if work i > 0 then { n = i; } else { }); new = name: derivation { inherit name; system = "x"; builder = "/b"; };
      deep = n: if n == 0 then builtins.stringLength (toString n) else 1 + deep (n - 1); look = s: i: if i == 0 then with s; n + 0 else 1 + look s (i - 1); in
      { a = new "a-${toString (many + builtins.stringLength (builtins.toJSON (map (s: work s.n) (builtins.attrValues sets))))}"; }
      // named "b" (i: throw "b${toString i}") // builtins.mapAttrs (_: s: new "c-${toString (deep 5 + look s 9)}") sets""",
    # Only a helper evaluates these texts before so many errors that one thread goes on alone. The values do not name them.
    "new-objects.nix": """let %s named = letter: value: builtins.listToAttrs (builtins.genList (i: { name = "${letter}${toString i}"; value = value i; }) 50);
      size = i: builtins.stringLength (builtins.unsafeDiscardStringContext (builtins.toFile "text-${toString i}" "x")); texts = named "c" (i: work i + size i); in
      { a = builtins.deepSeq [ (work 4 + many) (throw "a") (builtins.attrValues texts) ] 1; } // named "b" (i: throw "b${toString i}") // builtins.mapAttrs (_: n: n + 1) texts""",
    "names.nix": "n: let %s t = builtins.genList (i: { v = work i; }) n; f = x: x; b = f 5; a = b; in builtins.deepSeq t { inherit a; inherit (builtins.elemAt t 0) v; }",
    "early.nix": "n: let %s t = builtins.genList (i: { v = work i; u = i + 1; }) n; in builtins.deepSeq (map (p: p.v) t) t",
    "early-values.nix": "n: let %s t = builtins.genList (i: { v = work i; }) n; in builtins.deepSeq (map (p: p.v) t) t",
    "unused.nix": "n: let %s t = builtins.genList work n; in builtins.deepSeq t { x = 1 + 1; y = [ (2 + 2) t ]; z = work 5; }",
    # A message and a caught error in one deep walk. The text of `shown` needs the order of one thread, because helpers make a part of `t`.
    "loud.nix": """let %s each = f: s: builtins.mapAttrs (n: v: f v) s; t = builtins.genList (i: { v = work i; }) 40; in {
      other = 5; shown = builtins.seq many (builtins.deepSeq (map (p: p.v) t) (builtins.trace t 1)); q = builtins.seq many (builtins.deepSeq
      (each (x: if x == 4 then throw "x" else x) { a = 5; b = builtins.trace "loud" 5; k = 4; }) 1); }""",
    "results.nix": """let x = import ./loud.nix; new = name: derivation { inherit name; system = "x"; builder = "/b"; }; is = builtins.seq x.shown (builtins.tryEval x.q).success; in {
      a = "first"; b = is; d = new "d${toString x.other}"; e = new (if is then "n" else "e"); long = builtins.genList (i: "a long text ${toString i}") 3000; }""",
    "place.nix": "n: { r = n.json [ 1 (throw \"x\") ]; s = n.json { a.b = [ 1 (throw \"x\") ]; }; }",
    "caught.nix": """let self = { a = throw "x"; }; f = x: throw x; b = f "y"; e = (import ./throws.nix); in {
      a = [ (builtins.tryEval self.a).success self.a ]; b = [ (builtins.tryEval b).success b ]; e = [ (builtins.tryEval e).success e ]; }""",
    "throws.nix": 'throw "in a file"',
    "many-lists.nix": "builtins.genList (i: let l = [ i { } ]; in { a = l; b = { c = l; d = i; }; e = { f = { g = l; }; }; }) 30000",
    "empty.nix": """{ a = { }; b = { ${null} = 1; }; c = builtins.intersectAttrs { x = 1; } { y = 1; }; d = builtins.mapAttrs (n: v: v) { }; e = removeAttrs { a = 1; } [ "a" ];
      f = x: removeAttrs x [ "a" ]; id = x: x; two = x: [ x x ]; wrong = x: x + 1; }""",
    # The parser of Nix makes `a1` first. `a2` is in the outer set, so Nix gets it first.
    "numbers.nix": """let unused = { a1 = 1; type = 1; }; two = x: { a2 = throw "e2"; a1 = throw "e1"; }; drv = derivation { name = "x"; system = "x"; builder = "b"; }; in {
      a2 = "x"; bad = two 1; same = [ (two 1) (two 2) ]; loud = { a2 = builtins.trace "t2" 2; a1 = builtins.trace "t1" 1; }; other = { a2 = 1; a1 = 1; };
      lists = { type = "path"; path = "/none"; a2 = [ ]; a1 = { }; }; f = { a2, a1 }: 1; b = drv // { meta.r = two 1; };
      c = drv // { meta.s = { a2 = builtins.trace "t2" 2; a1 = builtins.trace "t1" (x: x); }; }; }""",
    "broken.nix": "{ v = 3; ",
    "holder.nix": "{ x = import ./broken.nix; }",
    "nested.nix": """n: let f = n: if n == 0 then 1 else [ (f (n - 1)) ]; v = builtins.listToAttrs (builtins.genList (i: { name = "a${toString i}"; value = i; }) 5) // { z = f n; }; in
      builtins.deepSeq v v""",
    "json.nix": """n: { r = n.json [ 1 (throw "x") ]; deep = n.json [ [ [ [ [ (throw "x") ] ] ] ] ]; many = [ [ [ [ [ (throw "x") ] ] ] ] ]; text = { outPath = [ (throw "x") ]; };
      wrong = { a = [ { b = [ (throw "x") ]; } ]; }; }""",
    "both.nix": "g: let f = n: if n == 0 then 0 else 1 + g f (n - 1); in f",
    "parts.nix": """{ n, f, g }: builtins.foldl' (a: i: a + builtins.length (g (f i))) 0 (builtins.genList (i: i) n)""",
    "held.nix": "n: builtins.genList (i: { x = i; }) n",
}
HOLD, WHEN = "(x: { get = x; })", "(x: if x.k then builtins.seq x.a 1 else 2)"
OF_NIX = "{ self = s: s // { inherit s; }; same = a: b: a == b; hold = x: { get = x; }; pass = x: x; json = x: builtins.toJSON x; }"
STRICT, LAZY = ["nix-instantiate", "--eval", "--strict"], ["nix-instantiate", "--eval"]
NEW = ["nix", "eval", "--impure", "--expr"]


def answers():
    for name, function in (("other-error", HOLD), ("value-for-error", HOLD), ("other-text", HOLD), ("context", HOLD), ("same-list", HOLD), ("unneeded", WHEN), ("endless", WHEN)):
        yield [*STRICT, "-E", f"(import ./{name}.nix {function}).q"]
    yield from ([*STRICT, "-E", f"(import ./recursion.nix {OF_NIX}).{part}"] for part in "qrst")
    items = "x = import ./shared-sets.nix; each = f: letter: builtins.genList (i: f x.${letter + toString i}) 50;"
    yield [*STRICT, "-E", f"let {items} in [ x.a.name (each (v: (builtins.tryEval v).success) ''b'') (each (v: v.name) ''c'') ]"]
    yield [*LAZY, "-E", f"(import ./long-log.nix {{ n = 55000; m = 2000; f = x: x + 1; g = {WHEN}; }}).q"]
    yield from ([*STRICT, "--show-trace", "-E", f"(import ./place.nix {OF_NIX}).{part}"] for part in "rs")
    yield [*NEW, f"(import ./value-for-error.nix {HOLD}).q"]
    yield from ([*STRICT, "--show-trace", "-E", f"(import ./{name}.nix {HOLD}).q"] for name in ("other-error", "context"))
    # A list in a JSON text has the place that Nix gave with the question, or none.
    yield from ([*STRICT, "--show-trace", "-E", f"(import ./json.nix {{ json = x: builtins.toJSON x; }}).{part}"] for part in ("r", "deep"))
    yield from ([*STRICT, "--json", "-E", f"(import ./json.nix null).{part}"] for part in ("text", "wrong", "many"))
    # The lines of a caught error come when the same thunk fails again.
    yield from ([*STRICT, "--show-trace", "-E", f"(import ./caught.nix).{part}"] for part in "abe")


def printed():
    for text in ("import ./names.nix 2000", "import ./early.nix 300", "import ./early-values.nix 300", "import ./unused.nix 300"):
        yield from ([*LAZY, *form, "-E", text] for form in ([], ["--xml"], ["--json"]))
        yield [*NEW, text]
        yield [*LAZY, "-E", f"1 + {text}" if "[" in text else f"1 + (builtins.head (let r = {text}; in if builtins.isList r then r else [ r ]))"]
    if nixpkgs := os.environ.get("NIXPKGS"):
        yield from ([*LAZY, nixpkgs, "-A", name] for name in ("hello", "python3", "stdenv", "lib.systems.examples", "nodejs"))
        yield [*LAZY, "--xml", nixpkgs, "-A", "hello"]


def numbers():
    for form in ([], ["--xml"], ["--json"]):
        yield from ([*STRICT, *form, "-E", "import ./numbers.nix", "-A", part] for part in ("bad", "same", "loud"))
    for text in ("builtins.deepSeq x.bad 1", "builtins.elemAt x.same 0 == builtins.elemAt x.same 1", "x.f { }", "({ a0 }: 1) x.other", "builtins.fetchurl x.other",
                 "fetchGit (x.lists // { url = 1; })", "fetchTarball x.other", "builtins.path x.other", 'builtins.appendContext "x" x.other'):
        yield [*NEW, f"let x = import ./numbers.nix; in {text}"]
    yield ["nix", "eval", "-f", "numbers.nix", "", "--apply", "x: builtins.deepSeq x.bad 1"]
    yield ["nix", "eval", "-f", "numbers.nix", "", "--apply", "x: builtins.deepSeq { b2 = throw \"b2\"; b1 = throw \"b1\"; inherit (x.bad) a2 a1; } 1"]
    yield from (["nix-env", "-f", "numbers.nix", "-qaP", form, "--meta"] for form in ("--json", "--xml"))


def repeated():
    forms = [f"[ e.{a} e.{b} e.{a} {{ }} ]" for a in "abcde" for b in "abe"] + ["e", "[ (e.f { a = 1; }) (e.f { a = 1; }) ]", "[ e.b (import ./empty.nix).b ]"]
    for empty in ("{ }", "{ ${null} = 1; }", 'removeAttrs { a = 1; } [ "a" ]'):
        forms += [f"let x = {empty}; in [ (e.id x) x {{ }} (e.two x) e.a ]", f"e.wrong [ {{ }} ({empty}) ]", f"e.wrong (let x = {empty}; in [ x x ])"]
    yield from ([*NEW, f"let e = import ./empty.nix; in {form}"] for form in forms)
    # So many values that Nix gives numbers back between the first and the second time that it prints a list.
    yield from ([*form, "import ./many-lists.nix"] for form in (NEW, [*STRICT, "-E"]))


def results():
    for form in ([], ["--xml"], ["--json"]):
        yield [*STRICT, *form, "results.nix", "-A", "a", "-A", "b"]
        yield [*STRICT, *form, "results.nix", "-A", "long", "-A", "b", "-A", "long"]
    yield [*STRICT, "--xml", "-E", "let x = import ./loud.nix; in [ 1 2 (builtins.tryEval x.q).success 3 ]"]
    yield ["nix-instantiate", "--store", "STORE", "results.nix", "-A", "d", "-A", "e"]
    items = "x = import ./new-objects.nix; each = f: letter: builtins.genList (i: f x.${letter + toString i}) 50; fails = v: (builtins.tryEval v).success;"
    yield ["nix", "eval", "--impure", "--store", "STORE", "--expr", f"let {items} in [ (fails x.a) (each fails ''b'') (each (v: v) ''c'') ]"]
    # Calls through both evaluators, below and above the limit. Each side finds the last call in one of the two forms.
    yield from ([*STRICT, "--show-trace", "-E", f"import ./both.nix ({function}) {count}"] for function in ("f: n: f n", "f: n: 1 + f n") for count in (3000, 4900, 20000))
    # The text of a small value has the limit for nested values.
    deep = 'let v = import ./nested.nix 20; g = n: if n == 0 then builtins.stringLength (builtins.toJSON v) else 0 + g (n - 1); in builtins.seq v (g 30)'
    yield from ([*STRICT, "--option", "max-call-depth", most, "-E", deep] for most in ("45", "54", "60", "200"))
    yield ["nix-instantiate", "--readonly-mode", "results.nix", "-A", "d", "-A", "e"]


# The time of the processor, as a number of times that of Nix. A square is far above it: 95 and 43 times or more.
LIMITS = [
    ("many-calls", lambda n: f"(import ./many-calls.nix {{ n = {n}; f = x: x + 1; g = x: builtins.seq x.a x.a; }}).q", 56000, 5),
    ("held values", lambda n: f"let l = import ./held.nix {n}; in builtins.seq (builtins.foldl' (a: x: a + x.x) 0 l) (builtins.length l)", 2000000, 30),
]


def count_of_kept(package, folder):
    """The numbers that Nix still has after CALLS answers with parts that nothing uses, and CALLS."""
    calls, log = 300000, f"{folder}/log-kept"
    part = "let y = { a = i; b = i + 1; c = i + 2; d = [ i ]; }; in builtins.seq y [ y ]"
    text = f"import ./parts.nix {{ n = {calls}; f = i: {part}; g = x: x; }}"
    subprocess.run([f"{package}/nix-instantiate", "--eval", "-E", text], cwd=folder, env=environment(folder, "2", log), check=True, stdout=subprocess.DEVNULL, timeout=300)
    with open(log) as file:
        return int(re.search(r" numbers (\d+)", file.read())[1]), calls


def environment(folder, threads, log):
    config = "experimental-features = nix-command\nfsync-metadata = false\nbuild-users-group =\nsandbox = false"
    env = {"PATH": "/none", "HOME": f"{folder}/home", "NIX_REMOTE": "dummy://", "NIX_CONFIG": config, "NIX_PATH": "", "TERM": "dumb", "GC_MARKERS": "1"}
    return env | ({"_NIX_EVAL_CORE_THREADS": threads, "_NIX_EVAL_CORE_LOG": log} if threads else {})


def run(program, command, folder, threads=None, number=0):
    log, store = f"{folder}/log{number}-{threads}", f"{folder}/store{number}-{threads}"
    env = environment(folder, threads, log)
    try:
        arguments = [store if part == "STORE" else part for part in command[1:]]
        result = subprocess.run([f"{program}/{command[0]}", *arguments], capture_output=True, cwd=folder, env=env, timeout=120, stdin=subprocess.DEVNULL)
    except subprocess.TimeoutExpired:
        return ("no end",), ""
    text = ""
    if threads and os.path.exists(log):
        with open(log) as file:
            text = file.read()
        os.remove(log)
    objects = sorted(os.listdir(f"{store}/nix/store")) if "STORE" in command else []
    return (result.returncode, result.stdout, result.stderr, objects), text


def is_other_output_found(package, folder):
    """Starts the program as after a first run that wrote another output: with other bytes, or with more."""
    statuses = []
    for size, code in ((0, 0), (5, 1), (100000, 1)):
        with tempfile.TemporaryFile() as file:
            file.write(struct.pack("<QQ", size, 1))
            file.seek(0)
            env = environment(folder, "8", f"{folder}/log") | {"_NIX_EVAL_CORE_MODE": f"in-order {file.fileno()}"}
            result = subprocess.run([f"{package}/nix-instantiate", "--eval", "--strict", "-E", "import ./early.nix 3"], capture_output=True, cwd=folder, env=env, pass_fds=[file.fileno()])
        statuses.append(result.returncode == code and (b"not the same as before" in result.stderr) == bool(code) and bool(result.stdout) != bool(code))
    return all(statuses)


def has_error_until_reload(program, folder):
    """What a session says while a file with an error becomes right. Nix does not keep the error of a file that is not there."""
    changes = ("{ v = 3; ", None), ("{ v = 7; w = 1; }", "7")
    def change(texts):
        for name, text in zip(("broken.nix", "absent.nix"), texts):
            if text is None:
                with contextlib.suppress(FileNotFoundError):
                    os.remove(f"{folder}/{name}")
            else:
                with open(f"{folder}/{name}", "w") as file:
                    file.write(text)
    change(changes[0])
    log = f"{folder}/log-reload"
    repl = subprocess.Popen([f"{program}/nix", "repl", "--impure"], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, cwd=folder, env=environment(folder, "2", log))
    shown = []
    for number, step in enumerate((":l ./holder.nix", "x.v", "(import ./absent.nix)", None, "(import ./broken.nix).v", "x.v", "(import ./absent.nix)", ":r", "(import ./broken.nix).v", "x.v")):
        if step is None:
            change(changes[1])
            continue
        repl.stdin.write(f'{step}\n"end" + "{number}"\n'.encode())
        repl.stdin.flush()
        for line in repl.stdout:
            if f"end{number}".encode() in line:
                break
            line = re.sub(rb"\x1b\[[0-9;]*m", b"", line).strip()
            shown += [line] if line.startswith((b"error: ", b"warning")) or line == b"7" else []
    repl.stdin.close()
    repl.wait(timeout=60)
    change(changes[0])
    return shown


def count_of_wrong_ends(package, folder):
    """The stack of Nix is full at each place of the change between the two evaluators: no random addresses, and an environment that gets longer."""
    system = ctypes.CDLL(None)
    ADDR_NO_RANDOMIZE = 0x0040000
    command = [f"{package}/nix-instantiate", "--option", "max-call-depth", "100000", "--eval", "-E", "import ./both.nix (f: n: f n) 20000"]

    def prepare():
        system.personality(ADDR_NO_RANDOMIZE)
        resource.setrlimit(resource.RLIMIT_STACK, (1 << 20, resource.getrlimit(resource.RLIMIT_STACK)[1]))

    # Python cannot set this limit on macOS.
    is_linux = sys.platform == "linux"
    if not is_linux:
        command = ["/bin/sh", "-c", 'ulimit -s 1024; exec "$@"', "sh", *command]

    def is_good(longer):
        env = environment(folder, "1", f"{folder}/log-full-{longer}") | {"LONGER": "x" * longer}
        try:
            result = subprocess.run(command, capture_output=True, cwd=folder, env=env, preexec_fn=prepare if is_linux else None, timeout=30)
        except subprocess.TimeoutExpired:
            return False
        # Nix finds the address of the stack only on x86-64.
        if platform.machine() != "x86_64":
            return result.returncode == -signal.SIGSEGV
        return result.returncode == 1 and b"stack overflow (possible infinite recursion)" in result.stderr

    with concurrent.futures.ThreadPoolExecutor(JOBS) as pool:
        return list(pool.map(is_good, range(1, 4097, 16))).count(False)


def count_without_end(package, folder):
    """Nix alone does not stop in a long evaluation, so this has no comparison. The work of Nix here is between the questions."""
    text = "let c = import ./both.nix (f: n: f n); in builtins.foldl' (a: i: a + c 1 + builtins.length (builtins.sort builtins.lessThan (builtins.genList (x: -x) 200))) 0 (builtins.genList (i: i) 2000000)"

    def has_end(i):
        log = f"{folder}/log-stop-{i}"
        with subprocess.Popen([f"{package}/nix-instantiate", "--eval", "-E", text], stderr=subprocess.PIPE, env=environment(folder, "2", log), cwd=folder) as program:
            time.sleep(.3 + i * .013)
            program.send_signal(signal.SIGINT)
            try:
                _, message = program.communicate(timeout=5)
            except subprocess.TimeoutExpired:
                program.kill()
                return False
        return program.returncode == 1 and b"interrupted by the user" in message

    with concurrent.futures.ThreadPoolExecutor(JOBS) as pool:
        return list(pool.map(has_end, range(20))).count(False)


@contextlib.contextmanager
def busy_processors(count):
    """Two other programs want each of these processors, and the work inside may use only them."""
    own = os.sched_getaffinity(0)
    os.sched_setaffinity(0, sorted(own)[:count])
    others = [subprocess.Popen([sys.executable, "-I", "-c", "while True: pass"]) for _ in range(2 * count)]
    try:
        yield
    finally:
        for other in others:
            other.kill()
            other.wait()
        os.sched_setaffinity(0, own)


def is_fast_enough(package, folder):
    command = ["nix-env", "-f", os.environ["NIXPKGS"], "-qaA", "python3Packages"]
    times = {NIX: [], package: []}
    with busy_processors(4):
        for program in (NIX, package) * 2:
            start = time.monotonic()
            result, _ = run(program, command, folder, None if program == NIX else "4")
            times[program].append(time.monotonic() - start if result[0] == 0 else math.inf)
    nix, own = min(times[NIX]), min(times[package])
    is_good = own < 1.3 * nix
    print(f"{'good' if is_good else 'BAD'} busy processors: {own:.2f} s, and {nix:.2f} s with Nix")
    return is_good


def seconds(program, text, folder):
    before = resource.getrusage(resource.RUSAGE_CHILDREN)
    result, _ = run(program, [*LAZY, "-E", text], folder, "8")
    after = resource.getrusage(resource.RUSAGE_CHILDREN)
    return after.ru_utime + after.ru_stime - before.ru_utime - before.ru_stime if result[0] != "no end" else math.inf


def main(arguments):
    package = f"{os.path.realpath(arguments[0])}/bin"
    parts = arguments[1:] or ["answers", "printed", "numbers", "repeated", "results", "reload", "stack", "stop", "busy", "limits"]
    folder = tempfile.mkdtemp(prefix="orders-")
    for name, text in FILES.items():
        with open(f"{folder}/{name}", "w") as file:
            file.write(text.replace("%s", WORK))
    counts, bad = collections.Counter(), 0
    makers = {"answers": answers, "printed": printed, "numbers": numbers, "repeated": repeated, "results": results}
    commands = [command for part in parts if part in makers for command in makers[part]()]
    if "limits" in parts:
        for name, text, count, most in LIMITS:
            nix, own = (min(seconds(program, text(count), folder) for _ in range(2)) for program in (NIX, package))
            is_good = own < most * nix
            bad += not is_good
            print(f"{'good' if is_good else 'BAD'} {name}: {count} need {own:.2f} s of the processor, and {nix:.2f} s with Nix. The limit is {most} times")
        kept, calls = count_of_kept(package, folder)
        bad += kept > calls
        print(f"{'good' if kept <= calls else 'BAD'} parts that nothing uses: Nix keeps {kept} numbers after {calls} calls")
    if "stack" in parts:
        wrong = count_of_wrong_ends(package, folder)
        bad += wrong > 0
        print(f"{'BAD' if wrong else 'good'} a full stack at 256 places: {wrong} programs did not end with the error of Nix")
    if "stop" in parts:
        wrong = count_without_end(package, folder)
        bad += wrong > 0
        print(f"{'BAD' if wrong else 'good'} Ctrl-C between two questions: {wrong} of 20 programs did not end")
    if "busy" in parts and not hasattr(os, "sched_setaffinity"):
        print("not run: this system cannot keep programs on some processors")
    elif "busy" in parts:
        bad += not is_fast_enough(package, folder)
    if "reload" in parts:
        want, got = (has_error_until_reload(program, folder) for program in (NIX, package))
        if got != want or sum(b"syntax error" in line for line in want) != 3 or len(want) != 7:
            bad += 1
            print(f"BAD: a file with an error in `nix repl`\n  Nix: {want}\n  now: {got}")
    if "results" in parts and not is_other_output_found(package, folder):
        bad += 1
        print("BAD: after a new start, another output is not an error")
    with concurrent.futures.ThreadPoolExecutor(JOBS) as pool:
        wanted = [pool.submit(run, NIX, command, folder, number=i) for i, command in enumerate(commands)]
        found = [(i, threads, pool.submit(run, package, commands[i], folder, threads, f"{i}-{k}")) for i in range(len(commands)) for threads in THREADS for k in range(ROUNDS)]
        shown = set()
        for i, threads, result in found:
            (want, _), (got, log) = wanted[i].result(), result.result()
            counts["runs"] += 1
            counts["worked"] += bool(re.search("^on$", log, re.M))
            counts["again in order"] += "again in order" in log
            counts["again without"] += "again without" in log
            if got != want:
                counts["different"] += 1
                if i not in shown:
                    shown.add(i)
                    print(f"BAD with {threads} threads: {' '.join(commands[i])}\n  Nix: {str(want)[:300]} .. {str(want)[-200:]}\n  now: {str(got)[:300]} .. {str(got)[-200:]}")
    shutil.rmtree(folder)
    print(f"{len(commands)} commands, {counts['runs']} runs, {counts['different']} different. The evaluator worked in {counts['worked']}, "
          f"it began again in order in {counts['again in order']} and without the evaluator in {counts['again without']}")
    has_starts = counts["again in order"] > 0 or not {"printed", "results"} & set(parts)
    return bool(bad or counts["different"] or counts["worked"] < counts["runs"] or not has_starts)


if __name__ == "__main__":
    if len(sys.argv) < 2:
        sys.exit(__doc__)
    sys.exit(main(sys.argv[1:]))
