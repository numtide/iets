#!/usr/bin/env python3
"""together.py PACKAGE    parts of PACKAGE, a Nix with the evaluator, that work at the same time, against Nix 2.36.0

Programs where Nix and the evaluator have values of each other, and sessions of `nix repl` that change a file and load it again. Each one
runs with collections (`_NIX_EVAL_CORE_STRESS`), with 1 and 8 threads, and with an empty and a full cache of compiled code. The output, the
messages and the exit status have to be those of Nix. It is good only if the evaluator worked, freed memory, looked for numbers that nobody
has, made JSON texts, answered for single attributes, and loaded code of an earlier run.
JOBS=N (default 5) is for this script. TOGETHER=FOLDER keeps the files."""

import collections
import concurrent.futures
import itertools
import os
import re
import shutil
import subprocess
import sys
import tempfile

NIX = os.path.dirname(os.environ.get("NIX_ORACLE", "/nix/store/2k0k60h2bzva1ic8smphmppq7d5fi5s3-nix-2.36.0/bin/nix-instantiate"))
JOBS = int(os.environ.get("JOBS", "5"))
SETTINGS = list(itertools.product((0, 1, 7), (1, 8), ("empty", "full")))
NEEDED = ("collections", "scans", "json", "attributes", "loaded")

FILES = {
    # One set, one function, one NaN and one long list with two names each
    "twice.nix": """let nan = let inf = 1.0e308 * 10; in inf - inf; s = { type = "x"; v = [ nan f ]; }; f = x: x;
      long = builtins.genList (i: { inherit i; n = [ nan ]; }) 100; h = i: { n = i; same = s; fn = f; num = nan; list = long; };
      in { inherit s f nan h long; a = { p = s; q = s; r = f; t = nan; l = [ nan f s ]; m = long; }; lists = builtins.genList h 50; new = i: builtins.genList (x: x + i) 70;
      fail = builtins.genList (i: { x = throw "e${toString (builtins.div i 2)}"; }) 40; }""",
    "parts.nix": "let nan = 1.0e308 * 10 - 1.0e308 * 10; f = x: x; s = { v = 1; }; in i: { a = [ nan ]; b = [ nan ]; c = [ f ]; d = [ f ]; e = [ s ]; g = [ s ]; inherit i; }",
    # `g` is a function of Nix. The evaluator has values of its own while it calls it.
    "calls.nix": """g: let work = i: builtins.foldl' (a: b: a + b) i (builtins.genList (x: x) 200); big = i: { n = work i; s = "text ${toString i}"; l = builtins.genList (x: { inherit x i; }) 70; }; in {
      sorted = builtins.sort (a: b: g a < g b) (map big [ 7 3 9 1 4 8 2 ]); mapped = map (i: { key = g (big i); own = big i; }) (builtins.genList (i: i) 12);
      folded = builtins.foldl' (a: i: a // { "k${toString i}" = g { inherit a; b = big i; }; }) { } (builtins.genList (i: i) 8);
      grouped = builtins.groupBy (i: builtins.substring 0 9 (g (big i))) (builtins.genList (i: i) 20); }""",
    # Each result makes garbage, and leaves only a small value.
    "results.nix": """let work = i: builtins.foldl' (a: b: a + b.x) i (builtins.genList (x: { inherit x; y = [ x i ]; }) 3000); in
      builtins.listToAttrs (builtins.genList (i: { name = "r${toString i}"; value = { a = work i; b.c = [ (work (i + 1)) "t${toString (work 1)}" ]; d = "${./here.txt}"; }; }) 40)""",
    "late.nix": """let set = k: builtins.listToAttrs (builtins.genList (i: { name = "a${toString i}"; value = { v = i * k; self = set (k + 1); }; }) 40); in
      { one = set 1; two = set 2; f = s: s // { more = s.a3.v; }; drv = derivation { name = "d"; builder = "b"; system = "s"; x = (set 3).a7.v; };
        made = derivation { name = "m"; builder = "b"; system = "s"; file = ./here.txt; text = builtins.toFile "t" "text"; }; }""",
    "here.txt": "text",
}

TWICE = "let l = import ./twice.nix; noise = i: builtins.foldl' (a: x: a + (l.h x).n) 0 (builtins.genList (x: x) i); in "
CALLS = "let r = import ./calls.nix (x: builtins.toJSON x); in "
LATE = "let l = import ./late.nix; noise = i: builtins.foldl' (a: x: a + l.one.a1.self.a2.v) i (builtins.genList (x: x) 9); each = f: builtins.genList (i: builtins.seq (noise i) (f i)) 12; in "
OLD = ["nix-instantiate", "--eval", "--strict", "-E"]
JSON = ["nix-instantiate", "--eval", "--strict", "--json", "-E"]
NEW = ["nix", "eval", "--impure", "--json", "--expr"]


def rows(count, noise, *items):
    return f"builtins.genList (i: builtins.seq (noise {noise}) [ {' '.join(f'({item})' for item in items)} ]) {count}"


PROGRAMS = {
    "sets": OLD + [TWICE + rows(40, 20, "l.a.p == l.a.q", "l.a.l == l.a.l", "(builtins.elemAt l.lists i).same == l.s", "(builtins.elemAt l.lists i) == (builtins.elemAt l.lists i)")],
    "functions": OLD + [TWICE + rows(40, 20, "l.a.r == l.f", "[ l.a.r ] == [ l.f ]", "[ (builtins.elemAt l.lists i).fn ] == [ l.f ]", "(l.f i) == i", "{ x = l.f; } == { x = l.a.r; }")],
    "numbers": OLD + [TWICE + rows(40, 20, "l.a.t == l.nan", "[ l.a.t ] == [ l.nan ]", "{ x = l.nan; } == { x = l.nan; }", "l.a.l == l.a.l")],
    "long lists": OLD + [TWICE + rows(25, 20, "l.long == l.long", "l.a.m == l.long", "(l.f l.long) == l.long", "(builtins.elemAt l.lists i).list == l.long", "builtins.length (l.f l.long)",
        "[ l.long ] == [ (l.f l.a.m) ]", "(l.f { x = l.long; }).x == l.long", "(builtins.elemAt (l.f l.long) i).i")],
    "lists of Nix": OLD + [TWICE + "let own = builtins.genList (i: { inherit i; f = x: x; n = [ l.nan ]; }) 80; in " + rows(25, 20, "(l.f own) == own", "(l.h own).n == own", "(builtins.elemAt (l.f own) i).i")],
    "new long lists": OLD + [TWICE + "builtins.foldl' (a: i: a + builtins.length (l.f (l.new i))) 0 (builtins.genList (i: i) 200)"],
    "errors": OLD + [TWICE + rows(40, 20, "builtins.tryEval (builtins.elemAt l.fail i).x", "builtins.tryEval (builtins.elemAt l.fail i).x")],
    "a late error": OLD + [TWICE + 'let e = builtins.elemAt l.fail 7; in builtins.seq (builtins.tryEval e.x) (builtins.seq (noise 300) (builtins.addErrorContext "outside" e.x))'],
    "sets of Nix": OLD + [TWICE + "let g = i: { v = i; f = x: x; }; keep = g 5; in builtins.genList (i: let s = g i; r = l.f s; in builtins.seq (noise 5) [ (r == s) (r.v == i) ((l.f keep) == keep) (builtins.attrNames (l.f s)) ]) 200"],
    "parts": OLD + ["let m = import ./parts.nix; l = import ./twice.nix; noise = i: builtins.foldl' (a: x: a + (l.h x).n) 0 (builtins.genList (x: x) i); in builtins.genList (i: let k = m i; first = builtins.deepSeq "
        "[ k.a (builtins.typeOf (builtins.head k.c)) (builtins.attrNames (builtins.head k.e)) ] 1; in builtins.seq first (builtins.seq (noise 20) [ (k.a == k.b) (k.c == k.d) (k.e == k.g) ])) 30"],
    "a text in a sort": JSON + [CALLS + "{ inherit (r) sorted; }"],
    "a text in a map": JSON + [CALLS + "r.mapped"],
    "a text in a fold": NEW + [CALLS + "r.folded"],
    "a text in a group": NEW + [CALLS + "builtins.attrNames r.grouped"],
    "texts of one value": OLD + [CALLS + "builtins.genList (i: builtins.stringLength (builtins.toJSON [ r.sorted (builtins.elemAt r.mapped i) ])) 8"],
    "many results": JSON + ["import ./results.nix"],
    "many results of nix": NEW + ["import ./results.nix"],
    "a failed result": JSON + ['(import ./results.nix) // { r7 = throw "seven"; }'],
    "a failed text": NEW + ["let r = import ./results.nix; in [ r.r1 { inherit (r) r2; f = import ./twice.nix; } ]"],
    "one attribute": ["nix-instantiate", "--eval", "--strict", "-E", "import ./late.nix", "-A", "one.a7.self.a3.v"],
    "one attribute of nix": ["nix", "eval", "--impure", "--json", "--expr", "import ./late.nix", "two.a7.self.a3", "--apply", "s: [ s.v s.self.a4.v ]"],
    "three attributes": ["nix-instantiate", "--eval", "--strict", "-E", "import ./late.nix", "-A", "one.a7.self.a3.v", "-A", "two.a1.v", "-A", "drv.drvPath"],
    "a missing attribute": ["nix-instantiate", "--eval", "--strict", "-E", "import ./late.nix", "-A", "one.a7.self.a99.v"],
    "attributes of sets": OLD + [LATE + "each (i: [ l.one.a5.v (l.two.a5.self.a6.v or 0) (l.one ? a39) (l.one ? b) (l.f l.two).more (l.f { a3.v = i; }).more ])"],
    "updates of sets": OLD + [LATE + "each (i: let s = l.one // { a5 = i; } // builtins.removeAttrs l.two [ \"a7\" ]; in [ s.a5.v s.a7.v (builtins.length (builtins.attrNames s)) (builtins.attrNames (builtins.intersectAttrs { a1 = 1; a2 = 2; } s)) ])"],
    "attributes and texts": NEW + [LATE + "each (i: { d = l.drv.drvPath; t = builtins.toJSON { inherit (l.one) a1; x = l.two.a4.v; }; o = \"${l.drv}\"; })"],
}
# Nix makes the outer derivation, and the store has none of its inputs.
PROGRAMS["inputs without a store"] = OLD[:-1] + ["--readonly-mode", "-E", LATE + 'each (i: (derivation { name = "outer"; builder = "b"; system = "s"; inputs = [ l.drv l.made ]; inherit i; }).drvPath)']
# With one thread, a collection and a look for dead numbers at each question, Nix has at most so many at the end.
MOST_NUMBERS = {"new long lists": 2000}
# The names a1 have endless values.
PROGRAMS["attributes and texts"][-1] = PROGRAMS["attributes and texts"][-1].replace("inherit (l.one) a1;", "a1 = l.one.a1.v;")

EDITED = "{ a = builtins.genList (i: { x = i; y = i * 2; }) 90; f = x: x; b = %s; s = { v = 1; }; } // import ./other-%s.nix"
SESSION = [
    ("edited.nix", EDITED % ("1", "one")), ":l ./edited.nix", "builtins.length a", "b", "keep = a", "old = f", "keep == a", "old 3", "(builtins.elemAt keep 80).y", ":r", "b", "s",
    ("edited.nix", EDITED % ('"new"', "one")), ":r", "b", "keep = f a", "keep == a", "other 5",
    ("other-one.nix", "{ other = x: [ x \"changed\" ]; c = throw \"in c\"; }"), ":r", "other 6", "c", "b", "c",
    ("edited.nix", "{ a = 1; b = }"), ":r", "b", ("edited.nix", EDITED % ("3", "two")), ":r", "b", "other 1", "builtins.stringLength (builtins.toJSON a)", "(builtins.elemAt a 81).y",
    ":l ./results.nix", "r3", ":r", "r39.b", "builtins.length (builtins.attrNames (import ./results.nix))", "b", ":t a", ":p s",
]
OTHERS = {"other-one.nix": "{ other = x: [ x 1 ]; }", "other-two.nix": "{ other = x: [ x 2 ]; }"}


def environment(folder, settings, log):
    config = "experimental-features = nix-command\nfsync-metadata = false\nbuild-users-group =\nsandbox = false"
    env = {"PATH": "/none", "HOME": f"{folder}/home", "NIX_REMOTE": f"local?root={folder}/store", "NIX_CONFIG": config, "NIX_PATH": "", "TERM": "dumb"}
    if settings:
        env |= {"_NIX_EVAL_CORE_STRESS": str(settings[0]), "_NIX_EVAL_CORE_THREADS": str(settings[1]), "_NIX_EVAL_CORE_LOG": log}
    return env


def run_program(program, command, folder, env):
    result = subprocess.run([f"{program}/{command[0]}", *command[1:]], capture_output=True, cwd=folder, env=env, timeout=300)
    return result.returncode, result.stdout, result.stderr


def run_session(program, _, folder, env):
    for name, text in OTHERS.items():
        with open(f"{folder}/{name}", "w") as file:
            file.write(text)
    repl = subprocess.Popen([f"{program}/nix", "repl", "--impure"], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, cwd=folder, env=env)
    shown = []
    for number, step in enumerate(SESSION):
        if isinstance(step, tuple):
            # The same size and time would be the same file for `nix repl`, too.
            with open(f"{folder}/{step[0]}", "w") as file:
                file.write(step[1])
            continue
        end = f"end-{number}"
        repl.stdin.write(f'{step}\n"{end[:3]}" + "{end[3:]}"\n'.encode())
        repl.stdin.flush()
        for line in repl.stdout:
            if end.encode() in line:
                break
            shown.append(line)
        else:
            break
    repl.stdin.close()
    shown.append(repl.stdout.read())
    return repl.wait(timeout=60), b"".join(shown), b""


def main(package):
    top = os.environ.get("TOGETHER") or tempfile.mkdtemp(prefix="together-")
    jobs = [(name, run_program, command) for name, command in PROGRAMS.items()] + [("a session", run_session, None)]
    counts, states, bad = collections.Counter(), collections.Counter(), []

    def folder_of(name, settings):
        folder = f"{top}/{name.replace(' ', '-')}/{'-'.join(map(str, settings))}/files"
        os.makedirs(f"{folder}/../home", exist_ok=True)
        os.makedirs(folder, exist_ok=True)
        for file, text in FILES.items():
            with open(f"{folder}/{file}", "w") as out:
                out.write(text)
        return folder

    def one(job, settings):
        name, run, command = job
        folder = folder_of(name, settings)
        log = f"{folder}/../log"
        env = environment(f"{folder}/..", settings if settings != ("nix",) else None, log)
        if settings == ("nix",):
            return run(NIX, command, folder, env), ""
        if settings[2] == "full":
            # Without stress, only large files are kept.
            run(f"{package}/bin", command, folder, env | {"_NIX_EVAL_CORE_STRESS": "1", "_NIX_EVAL_CORE_LOG": "/dev/null"})
        result = run(f"{package}/bin", command, folder, env)
        return result, open(log).read() if os.path.exists(log) else ""

    with concurrent.futures.ThreadPoolExecutor(JOBS) as pool:
        wanted = {job[0]: pool.submit(one, job, ("nix",)) for job in jobs}
        results = [(job[0], settings, pool.submit(one, job, settings)) for job in jobs for settings in SETTINGS]
        for name, settings, result in results:
            (want, _), (got, log) = wanted[name].result(), result.result()
            place = lambda shown, of: [re.sub(re.escape(f"{top}/{name.replace(' ', '-')}/{'-'.join(map(str, of))}/").encode(), b"/", part) if isinstance(part, bytes) else part for part in shown]
            is_same = place(want, ("nix",)) == place(got, settings)
            is_on = log.startswith("on")
            states["again"] += bool(re.search("^again", log, re.M))
            states["on"] += is_on
            for count in NEEDED:
                counts[count] += sum(int(number) for number in re.findall(rf"\b{count} (\d+)", log))
            numbers = max((int(number) for number in re.findall(r"\bnumbers (\d+)", log)), default=0)
            has_many = settings[:2] == (1, 1) and name in MOST_NUMBERS and numbers > MOST_NUMBERS[name]
            if not is_same or not is_on or has_many:
                bad.append((name, settings, "without the evaluator" if not is_on else f"{numbers} numbers stay" if is_same else "different"))
                for which, shown, of in (("nix", want, ("nix",)), ("now", got, settings)):
                    with open(f"{top}/{name.replace(' ', '-')}/{'-'.join(map(str, settings))}/{which}", "wb") as file:
                        file.write(b"%d\n" % shown[0] + b"\n".join(place(shown, of)[1:]))
    for name, settings, why in bad:
        print(f"{name}, stress {settings[0]}, threads {settings[1]}, cache {settings[2]}: {why}")
    missing = [count for count in NEEDED if not counts[count]]
    if bad:
        print(f"the results are in {top}")
    elif "TOGETHER" not in os.environ:
        subprocess.run([shutil.which("chmod"), "-R", "u+w", top], check=True)
        shutil.rmtree(top)
    print(f"{len(jobs)} programs, {len(results)} runs, {len(bad)} different. The evaluator worked in {states['on']}, again {states['again']}: "
          + ", ".join(f"{name} {counts[name]}" for name in NEEDED) + (f". MISSING: {missing}" if missing else ""))
    return bool(bad or missing)


if __name__ == "__main__":
    if len(sys.argv) != 2:
        sys.exit(__doc__)
    sys.exit(main(os.path.realpath(sys.argv[1])))
