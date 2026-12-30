#!/usr/bin/env python3
"""asked.py PACKAGE [PART]    each kind of question of Nix with each kind of answer, against Nix 2.36.0

For a package that fails, Nix can say that it ignores the error (`EC_TRY` in `eval_core.h`), but only an error of `throw` or `assert`.
expected.py has random sets for this, and here each kind of error is there for sure, in each place.

kinds   `nix-env` and `nix search` with one package that fails in some way, beside others that throw
orders  the same with two errors, or with something that is printed before an error
once    a value of Nix that the evaluator gets back in a value that fails: Nix evaluates and prints it one time
again   a value that failed before, after another error. Nix does not evaluate it again: no text comes twice, and its error stays the same
files   `toFile`, `findFile` and errors of `--eval`, with and without `--readonly-mode`, and with a store that has the files
threads many long texts, and the system gives only a few threads. macOS has no such limit for one program

Each command runs with 1, 2 and 8 threads, and with a collection at each place. The output, the messages, the exit status and the paths in the
store have to be those of Nix, and the evaluator has to work in all of them. JOBS=N (default 5) is for this script."""

import concurrent.futures
import os
import re
import subprocess
import sys
import tempfile

NIX = os.path.dirname(os.environ.get("NIX_ORACLE", "/nix/store/2k0k60h2bzva1ic8smphmppq7d5fi5s3-nix-2.36.0/bin/nix-instantiate"))
# In its own user namespace, the limit counts only the threads of this command.
FEW = "import os, resource, sys; os.unshare(os.CLONE_NEWUSER); resource.setrlimit(resource.RLIMIT_NPROC, [int(sys.argv[1])] * 2); os.execv(sys.argv[2], sys.argv[2:])"
JOBS = int(os.environ.get("JOBS", "5"))
OFTEN = {"_NIX_EVAL_CORE_STRESS": "1"}
WAYS = {
    "1": {"_NIX_EVAL_CORE_THREADS": "1"},
    "2": {"_NIX_EVAL_CORE_THREADS": "2"},
    "8": {"_NIX_EVAL_CORE_THREADS": "8"},
    "1 often": {"_NIX_EVAL_CORE_THREADS": "1", **OFTEN},
    "8 often": {"_NIX_EVAL_CORE_THREADS": "8", **OFTEN},
}

FILES = {
    "work.nix": "k: builtins.foldl' (a: i: a + builtins.stringLength (toString i) - builtins.stringLength (toString i)) k (builtins.genList (i: i) 3000)",
    "mk.nix": 'let work = import ./work.nix; in name: extra: derivation ({ inherit name; system = "x86_64-linux"; builder = "/b"; w = work (builtins.stringLength name); } // extra) // { inherit name; version = "1"; }',
    "bad.nix": "{ a = ; }",
    "set.nix": '{ v = throw "inner"; w = builtins.trace "core" (throw "x"); a = assert false; 1; ok = 5; }',
    "args.nix": '{ x }: { a = x; b = x; c = { type = "derivation"; name = x; }; d = derivation { name = "d"; system = x; builder = "b"; }; e = derivation { name = "e"; system = "s"; builder = "b"; y = x; }; }',
    "long.nix": 'let long = builtins.concatStringsSep "" (builtins.genList (i: "0123456789") 4000); in builtins.genList (i: derivation { name = "p${toString i}"; system = "x86_64-linux"; builder = "/b"; x = "${long}${toString i}"; }) 1100',
    "p/one": "1",
    "p/default.nix": "{ p = 1; }",
}
SET = "let mk = import ./mk.nix; work = import ./work.nix; in builtins.listToAttrs (builtins.genList (i: { name = \"a${toString (i + 100)}\"; value = %s if i / 3 * 3 == i then throw \"third\" else mk \"a${toString i}\" { }; }) 40)"
KINDS = {
    "type": "1 + { }",
    "abort": 'abort "stop here"',
    "endless": "let x = x; in x",
    "missing": "{ }.zz",
    "division": "1 / 0",
    "no-file": "import ./not-there.nix",
    "syntax": "import ./bad.nix",
    "depth": "let f = n: 1 + f n; in f 1",
    "late": "work 5 + { }",
    "argument": "({ a }: a) { }",
    "caught": 'if (builtins.tryEval (throw "x")).success then 1 else throw "outer"',
    "traced": 'builtins.trace "seen" (throw "after a trace")',
    "context": 'builtins.addErrorContext "where" (throw "with context")',
    "throw": 'throw "plain"',
}
PLACES = {
    "whole": "({})",
    "type": '{{ type = {}; name = "n"; }}',
    "name": 'mk "ok" {{ }} // {{ name = {}; }}',
    "inside": '{{ recurseForDerivations = true; x = {}; y = mk "y" {{ }}; }}',
}
ORDERS = {
    "trace": 'builtins.trace { x = 1; } (throw "after a set")',
    "good-trace": 'builtins.trace [ 1 { } ] (mk "ok" { })',
    "both": 'builtins.deepSeq [ (if work 9000 == 1 then 1 else throw "one") (1 + { }) ] 1',
    "both-turned": 'builtins.deepSeq [ (if work 9000 == 1 then 1 else 1 + { }) (throw "one") ] 1',
    "equal": 'if [ (if work 9 == 9 then throw "one" else 1) (1 + { }) ] == [ 1 2 ] then 1 else 2',
    "equal-turned": 'if [ (if work 9 == 9 then 1 + { } else 1) (throw "one") ] == [ 1 2 ] then 1 else 2',
    "warning": 'builtins.warn "careful" (if work 9 == 9 then throw "after a warning" else 1)',
}
TURNS = {"last": "if i == 39 then ({}) else", "middle": "if i == 20 then ({}) else", "each": "if i / 2 * 2 == i then ({}) else", "inside": 'if i == 39 then mk "in" {{ x = [ ({}) ]; }} else'}
# `T` is printed as often as Nix evaluates the value.
ONCE = {
    "file": 'builtins.trace "T" (import ./set.nix).v',
    "assert": 'builtins.trace "T" (import ./set.nix).a',
    "own": 'builtins.seq (import ./set.nix).ok (builtins.trace "T" (throw "own"))',
    "loud-file": "(import ./set.nix).w",
    "good": 'builtins.trace "T" (import ./set.nix).ok',
    "call": '(x: builtins.trace "T" (import ./set.nix).v) 1',
    "chain": 'let y = builtins.trace "T" (import ./set.nix).v; in builtins.trace "U" y',
    "context": 'builtins.addErrorContext "ctx" (builtins.trace "T" (import ./set.nix).v)',
    "caught": '(builtins.tryEval (builtins.trace "T" (import ./set.nix).v)).value',
    "text": 'toString (builtins.trace "T" (import ./set.nix).v)',
    "text-inside": '"a${builtins.trace "T" (import ./set.nix).v}"',
    "attribute": '(builtins.trace "T" { v = builtins.trace "V" (import ./set.nix).v; }).v',
    "equal": 'if [ (builtins.trace "T" (import ./set.nix).v) ] == [ 1 ] then "y" else "n"',
}
READ = {
    "import": 'let f = builtins.toFile "f" "{ a = ${toString (import ./work.nix 5)}; }"; in { s = f; r = builtins.readFile f; i = import f; }',
    "one-late": 'let f = builtins.toFile "f" "{ a = 5; }"; in builtins.genList (i: if i == 7 then import f else import ./work.nix i) 12',
    "exists": 'let f = builtins.toFile "f" "abc"; in [ (builtins.pathExists f) (builtins.hashFile "sha256" f) ]',
    "many": 'let f = i: builtins.toFile "f${toString i}" "abc${toString i}"; in builtins.genList (i: { p = f i; e = builtins.pathExists (f i); n = import ./work.nix i; }) 12',
    "read-many": 'let f = i: builtins.toFile "f${toString i}" "abc${toString i}"; in builtins.genList (i: builtins.seq (import ./work.nix i) (builtins.readFile (f i))) 12',
    "used": 'let f = i: builtins.toFile "f" "abc${toString (i / 3)}"; in builtins.genList (i: { p = f i; d = (import ./mk.nix "d${toString i}" { s = f i; }).drvPath; }) 12',
    "find": 'builtins.genList (i: builtins.seq (import ./work.nix i) { a = <x>; b = <y/work.nix>; c = builtins.findFile builtins.nixPath "x"; d = (builtins.tryEval <nope>).success; e = builtins.typeOf <x>; f = toString (builtins.findFile [ { path = ./p; prefix = "q"; } ] "q/one"); }) 14',
    "find-nothing": "builtins.genList (i: builtins.seq (import ./work.nix i) (if i == 9 then <nope/a> else <x>)) 12",
    "error": 'builtins.genList (i: { n = import ./work.nix i; t = if i == 17 then throw "seventeen" else if i > 17 then abort "late ${toString i}" else if i == 4 then builtins.trace "four" 1 else 1; }) 30',
    "endless": "builtins.genList (i: if i == 12 then (let x = x; in x) else { inherit i; n = import ./work.nix i; }) 30",
}

# `h` gives work to the helpers. The names of a set come in their order, so `a` is first and `z` is last.
AGAIN_WITH = """with builtins; let work = import ./work.nix; h = i: deepSeq (genList (k: work (i + k)) 40);
  many = f: listToAttrs (genList (i: { name = "m${toString i}"; value = f i; }) 40); in """
AGAIN = {
    "caught": 'rec { x = trace "T" (throw "x"); a = h 1 (tryEval x).success; b = h 2 (throw "b"); z = [ x ]; }',
    "warned": 'rec { x = warn "T" (throw "x"); a = h 1 (tryEval x).success; b = h 2 (throw "b"); z = [ x ]; }',
    "not-caught": 'rec { s = { v = u; }; u = { w = 1; }; x = trace "T" "${s}"; a = x; b = h 2 (throw "b"); c = h 3 (throw "c"); z = [ x ]; }',
    "caught-first": 'rec { x = trace "T" (throw "x"); a = (tryEval x).success; b = h 2 (throw "b"); c = h 3 (throw "c"); z = [ x ]; }',
    "only-caught": 'rec { x = trace "T" (throw "x"); a = h 1 (tryEval x).success; b = h 2 (throw "b"); c = h 3 (throw "c"); w = (tryEval x).success; }',
    "in-a-list": 'rec { xs = map (i: trace "T${toString i}" (throw "x")) [ 1 2 3 ]; a = h 1 (map (x: (tryEval x).success) xs); b = h 2 (throw "b"); z = [ (elemAt xs 0) (elemAt xs 2) ]; }',
    "many": 'rec { x = trace "T" (throw "x"); a = h 1 (tryEval x).success; z = [ x ]; } // many (i: throw "m")',
    "many-caught": 'let xs = many (i: trace "T${toString i}" (throw "x")); in mapAttrs (n: x: h 1 (tryEval x).success) xs // { n = h 2 (throw "n"); y = attrValues xs; z = h 3 (throw "z"); }',
    "in-a-derivation": 'rec { p = work: derivation { name = "p"; system = "s"; builder = "b"; dep = trace "T" "${s}"; }; s = { v = u; }; u = { w = 1; }; a = q; q = p 1; b = h 2 (throw "b"); c = h 3 (throw "c"); z = derivation { name = "z"; system = "s"; builder = "b"; dep = q; }; }',
    "in-a-derivation-caught": 'rec { q = derivation { name = "q"; system = "s"; builder = "b"; dep = trace "T" (throw "x"); }; a = h 1 (tryEval q.drvPath).success; b = h 2 (throw "b"); z = derivation { name = "z"; system = "s"; builder = "b"; dep = q; }; }',
}


def commands(files):
    """Adds the programs to `files`. A command is its words. A number before them limits its threads."""
    parts = {"kinds": [], "orders": [], "once": [], "again": [], "files": []}
    for kind, text in KINDS.items():
        for place, whole in PLACES.items():
            file = f"kind-{kind}-{place}.nix"
            files[file] = SET % f"if i == 20 then {whole.format(text)} else"
            parts["kinds"] += [
                ["nix-env", "-f", f"./{file}", "-qaP", "--drv-path"],
                ["nix", "search", "--json", "-f", f"./{file}", "", "a"],
            ]
    for order, text in ORDERS.items():
        for turn, whole in TURNS.items():
            file = f"order-{order}-{turn}.nix"
            files[file] = SET % whole.format(text)
            parts["orders"] += [["nix-env", "-f", f"./{file}", "-qaP", "--drv-path"], ["nix-env", "-f", f"./{file}", "-qaP"]]
    for text in ONCE.values():
        values = '{ a = x; b = x; c = { type = "derivation"; name = x; }; d = { type = "derivation"; name = "d"; meta.description = x; }; }'
        parts["once"] += [
            ["nix-env", "-f", "./args.nix", *flags, "--arg", "x", text]
            for flags in (["-qaP"], ["-qaP", "--drv-path"], ["-qa", "--json", "--meta", "--out-path"], ["-qaP", "--xml", "--system"], ["-iA", "d", "--dry-run"])
        ]
        parts["once"].append(["nix", "search", "--impure", "--expr", f"let x = {text}; in {values}", "", "^"])
        parts["once"].append(["nix", "eval", "--impure", "--expr", f"let x = {text}; in [ (builtins.tryEval x).success x ]"])
    for name, text in AGAIN.items():
        files[f"again-{name}.nix"] = AGAIN_WITH + text
        parts["again"] += [["nix", "eval", *flags, "--impure", "-f", f"./again-{name}.nix"] for flags in ([], ["--show-trace"])]
    for name, text in READ.items():
        files[f"read-{name}.nix"] = text
        parts["files"] += [
            ["nix-instantiate", "--eval", "--strict", "--readonly-mode", "-E", f"import ./read-{name}.nix"],
            ["nix-instantiate", "--eval", "--strict", "--json", "--read-write-mode", "--show-trace", "-E", f"import ./read-{name}.nix"],
            ["nix", "eval", "--json", "--impure", "--expr", f"import ./read-{name}.nix"],
        ]
    if sys.platform == "linux":
        parts["threads"] = [[few, "nix-env", "-f", "./long.nix", "-qa", "--drv-path", "--readonly-mode"] for few in (2, 6, 12, 20, 40)]
    return parts


def run(folder, number, files, command, programs, way):
    place = f"{folder}/{number}-{way or 'nix'}".replace(" ", "-")
    for name, text in files.items():
        os.makedirs(os.path.dirname(f"{place}/w/{name}"), exist_ok=True)
        with open(f"{place}/w/{name}", "w") as file:
            file.write(text)
    env = {
        "PATH": "/none",
        "HOME": f"{place}/home",
        "NIX_PATH": f"x={place}/w/p:y={place}/w:z=/nonexistent",
        "NIX_REMOTE": f"local?root={place}/store",
        "NIX_CONFIG": "experimental-features = nix-command flakes\neval-cache = false\nbuild-users-group =\nfsync-metadata = false",
        "_NIX_EVAL_CORE_LOG": f"{place}/log",
        **WAYS.get(way, {}),
    }
    few = [sys.executable, "-Ic", FEW, str(command.pop(0))] if isinstance(command[0], int) else []
    try:
        done = subprocess.run([*few, f"{programs}/{command[0]}", *command[1:]], capture_output=True, cwd=f"{place}/w", env=env, timeout=120)
        result = [done.returncode, done.stdout, re.sub(rb"GC Warning: Marker thread creation failed\n", b"", done.stderr)]
    except subprocess.TimeoutExpired:
        result = ["no end", b"", b""]
    paths = f"{place}/store/nix/store"
    result.append(sorted(name for name in os.listdir(paths) if not name.startswith(".")) if os.path.isdir(paths) else [])
    log = ""
    if os.path.exists(f"{place}/log"):
        with open(f"{place}/log") as file:
            log = file.read()
    subprocess.run(["chmod", "-R", "u+w", place], check=True)
    subprocess.run(["rm", "-rf", place], check=True)
    return [part.replace(place.encode(), b"PLACE") if isinstance(part, bytes) else part for part in result], log


def main():
    if len(sys.argv) < 2:
        sys.exit(__doc__)
    package, bad, files = os.path.abspath(sys.argv[1]) + "/bin", 0, dict(FILES)
    parts = commands(files)
    with tempfile.TemporaryDirectory(prefix="asked-") as folder, concurrent.futures.ThreadPoolExecutor(JOBS) as pool:
        for part in sys.argv[2:] or parts:
            jobs = []
            for number, command in enumerate(parts[part]):
                own = files if part == "files" else {name: text for name, text in files.items() if name in FILES or f"./{name}" in command}
                jobs.append((command, [pool.submit(run, folder, f"{part}-{number}", own, [*command], *each) for each in ((NIX, None), *((package, way) for way in WAYS))]))
            wrong = off = 0
            for command, results in jobs:
                (want, _), *others = [result.result() for result in results]
                wrong += want[0] == "no end"
                for way, (got, log) in zip(WAYS, others):
                    if "on" not in log.split():
                        off += 1
                        print(f"OFF with {way}: {' '.join(map(str, command))}"[:300])
                    if got != want:
                        wrong += 1
                        print(f"WRONG with {way}: {' '.join(map(str, command))}\n  is   {got}\n  want {want}"[:3000])
            bad += bool(wrong or off or not jobs)
            print(f"{part}: {len(jobs)} commands, {wrong} wrong, {off} without the evaluator: {'BAD' if wrong or off or not jobs else 'good'}")
    sys.exit(bool(bad))


main()
