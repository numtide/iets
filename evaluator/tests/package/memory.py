#!/usr/bin/env python3
"""memory.py PACKAGE [programs|again|jobs|names|full|shared]    little free memory, in a small control group, against Nix 2.36.0

First another process has most of the memory for one second, or pages of a file fill it. Nix goes on, so the evaluator has to do so, too: no
new start without it, and no job without its result. `again`: the evaluator needs more memory than there is, so the program begins again
before the system ends it. `names`: a job with very many names of attributes, in the memory that Nix needs for it. `full`: the evaluator
really cannot go on. Then nix-eval-jobs may not look successful. `shared`: jobs with the same failed value. All need systemd-run, and those
with jobs need NIX_EVAL_JOBS, a nix-eval-jobs with the libraries of PACKAGE. MEMORY=6G is the limit for a program with free memory, and SLICE
names the systemd slice."""

import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time

NIX = os.path.dirname(os.environ.get("NIX_ORACLE", "/nix/store/2k0k60h2bzva1ic8smphmppq7d5fi5s3-nix-2.36.0/bin/nix-instantiate"))
MB = 1 << 20
ROOM = {"other": 700 * MB, "file": 450 * MB, "nothing": os.environ.get("MEMORY", "6G")}
SLICE = os.environ.get("SLICE")
SECONDS = 1.0
JOBS = 300

# About 100 MB live from the start to the end, and much garbage.
PROGRAM = """
let
  inherit (builtins) attrNames concatLists foldl' genList length listToAttrs toString;
  keep = genList (i: { inherit i; j = [ i i i i ]; }) 400000;
  sum = foldl' (a: x: a + x.i) 0;
  work = n: i: foldl' (a: k: a + length (concatLists (genList (x: [ x a k i ]) 300)) - 1200) i (genList (k: k) n);
  job = i: {
    name = "job${toString i}";
    value = derivation { name = "job${toString i}"; system = "x86_64-linux"; builder = "/bin/sh"; n = work 300 i + sum keep; };
  };
in
{
  value = [ (sum keep) (genList (work 5000) 16) (sum keep) ];
  jobs = listToAttrs (genList job JOBS);
  full = {
    a = (job 1).value;
    b = (job (sum (genList (i: { inherit i; j = [ i i i i i i i i ]; }) 5000000))).value;
    c = (job 2).value;
  };
  shared =
    let
      drv = name: x: derivation { inherit name x; system = "x86_64-linux"; builder = "/bin/sh"; };
      pair = name: x: { a = drv "${name}-a" (drv "${name}-input" x); b = drv "${name}-b" (drv "${name}-other" x); };
    in
    {
      forbidden = pair "forbidden" (builtins.fetchurl "https://example.invalid/a");
      json = pair "json" (builtins.fromJSON "{ bad");
      hash = pair "hash" (builtins.convertHash { hash = "zz"; hashAlgo = "sha256"; toHashFormat = "sri"; });
      thrown = pair "thrown" (throw "for each job");
    };
  # Only a collection inside of 240 open calls of `foldl'` can free something.
  nested =
    let
      go = d:
        let g = foldl' (a: k: a + length (genList (x: [ x a k d ]) 1000)) 0 (genList (k: k) 200);
        in if d == 0 then g else foldl' (a: x: a + x + go (d - 1)) g [ 1 ];
    in go 240;
  tables =
    let
      l = genList (i: {
        "a${toString i}" = i; "b${toString i}" = 2; "c${toString i}" = 2; "d${toString i}" = 2;
        "e${toString i}" = 2; "f${toString i}" = 2; "g${toString i}" = 2; "h${toString i}" = 2;
      }) 200000;
    in foldl' (a: x: a + length (attrNames x)) 0 l + length l;
  long = length (attrNames (listToAttrs (genList (i: { name = "n${toString i}"; value = i; }) 3000000)));
  names = {
    a = (job 1).value;
    b = (job (
      let l = genList (i: { "a${toString i}" = i; "b${toString i}" = 2; c = 3; }) 400000;
      in foldl' (a: x: a + x.c + length (attrNames x)) 0 l + length l)).value;
    c = (job 2).value;
    d = (job (
      let s = { a = 1; b = 2; c = 3; }; l = genList (i: s // { "a${toString i}" = i; }) 400000;
      in foldl' (a: x: a + length (attrNames x)) 0 l + length l)).value;
  };
}
""".replace("JOBS", str(JOBS))


def inside(before, folder, command):
    """In the control group: takes the memory, and becomes the program."""
    group = "/sys/fs/cgroup" + open("/proc/self/cgroup").read().split("::")[1].strip()
    count = lambda name: int(open(f"{group}/{name}").read())
    if before == "other" and os.fork() == 0:
        held = bytearray(ROOM[before] - count("memory.current") - 40 * MB)
        for at in range(0, len(held), 4096):
            held[at] = 1
        open(f"{folder}/ready", "w").close()
        time.sleep(SECONDS)
        os._exit(0)
    if before == "file":
        # The file has no blocks, but each page that somebody reads needs memory.
        with open(f"{folder}/large", "wb") as file:
            file.truncate(ROOM[before] - count("memory.current") - 40 * MB)
        with open(f"{folder}/large", "rb", buffering=0) as file:
            while file.read(4 * MB):
                pass
        open(f"{folder}/ready", "w").close()
    while before != "nothing" and not os.path.exists(f"{folder}/ready"):
        time.sleep(0.01)
    # A group above this one can take pages of files back.
    if before != "nothing" and count("memory.current") < ROOM[before] * 0.55:
        sys.exit("the memory is not full. Is TMPDIR in memory?")
    os.execv(command[0], command)


def run(before, command, room=None, **more):
    """@return the exit status, stdout, stderr and the log of the evaluator"""
    with tempfile.TemporaryDirectory() as folder:
        env = {name: value for name, value in os.environ.items() if not name.startswith(("NIX_", "_NIX_"))}
        env |= dict(HOME=folder, XDG_CACHE_HOME=f"{folder}/cache", NIX_REMOTE=f"{folder}/root", NIX_CONF_DIR="/var/empty",
                    NIX_USER_CONF_FILES="/dev/null", _NIX_EVAL_CORE_LOG=f"{folder}/log", NO_COLOR="1") | more
        scope = ["systemd-run", "--user", "--scope", "-q", "--expand-environment=no", "-p", f"MemoryMax={room or ROOM[before]}", "-p", "MemorySwapMax=0",
                 "-p", "OOMPolicy=continue", *(["--slice", SLICE] if SLICE else [])]
        itself = [sys.executable, os.path.abspath(__file__), "--inside", before, folder]
        try:
            done = subprocess.run(scope + itself + command, env=env, capture_output=True, text=True, timeout=120)
        finally:
            subprocess.run(["chmod", "-R", "u+w", folder])
        log = open(f"{folder}/log").read() if os.path.exists(f"{folder}/log") else ""
        return done.returncode, done.stdout, done.stderr, log


bad = 0


def report(name, problems, note=""):
    global bad
    bad += bool(problems)
    print(f"{name}: {'BAD, ' + '; '.join(problems) if problems else 'good'}{note}")


def programs(package, file):
    command = ["nix-instantiate", "--eval", "--strict", "-E", f"(import {file}).value"]
    want = run("nothing", [f"{NIX}/{command[0]}", *command[1:]])
    for before in ("other", "file"):
        for threads in ("1", "8"):
            got = run(before, [f"{package}/bin/{command[0]}", *command[1:]], _NIX_EVAL_CORE_THREADS=threads)
            problems = []
            if got[:3] != want[:3]:
                problems.append(f"Nix gives {want[:3]}, and this {got[:3]}"[:600])
            if not got[3].startswith("on\n") or "again" in got[3]:
                problems.append(f"the log is {got[3]!r}"[:300])
            count = re.search(r" collections (\d+)", got[3])
            report(f"a program with {threads} threads, memory full by {before}", problems, f", {count and count[1]} collections")


# The value, its room in MB, the number of threads, and how the program begins again. Nix needs less than the room, but not for `long` and
# `nested`: only the evaluator can do that. `tables` needs 240 MB, and Nix 220 MB.
AGAIN = [
    ("nested", 300, 1, ""),
    ("nested", 300, 8, ""),
    ("tables", 225, 1, "again without the core.*"),
    ("tables", 225, 8, "again in order.*again without the core.*"),
    ("tables", 400, 1, ""),
    ("tables", 300, 8, ".*"),
    ("long", 480, 8, "(again in order[^,]*)?"),
    ("long", 520, 8, "(again in order[^,]*)?"),
]


def again(package, file):
    want = {}
    for name, room, threads, how in AGAIN:
        command = ["nix-instantiate", "--eval", "--strict", "-E", f"(import {file}).{name}"]
        want[name] = want.get(name) or run("nothing", [f"{NIX}/{command[0]}", *command[1:]])
        assert want[name][0] == 0, want[name]
        got = run("nothing", [f"{package}/bin/{command[0]}", *command[1:]], room * MB, _NIX_EVAL_CORE_THREADS=str(threads))
        problems = [] if got[:3] == want[name][:3] else [f"Nix gives {want[name][:3]}, and this {got[:3]}"[:600]]
        starts = ", ".join(line for line in got[3].splitlines() if "again" in line)
        if not got[3].startswith("on\n") or not re.fullmatch(how, starts):
            problems.append(f"the log is {got[3]!r}"[:300])
        report(f"{name} with {threads} threads in {room} MB", problems, f", {starts or 'no new start'}")


def names(program, file):
    """The room is a little more than Nix 2.36.0 needs."""
    for room in (220, 240):
        code, out, err, log = run("nothing", [program, "--workers", "1", "--expr", f"(import {file}).names"], room * MB)
        lines = [json.loads(line) for line in out.splitlines()]
        good = sorted(line["attr"] for line in lines if line.get("drvPath"))
        is_good = code == 0 and good == ["a", "b", "c", "d"] and log.startswith("on\n")
        report(f"jobs with many names in {room} MB", [] if is_good else [f"status {code}, good: {good}, {lines} {err[-300:]}"[:900]])


def jobs(program, file):
    want = subprocess.run([f"{NIX}/nix-instantiate", "--readonly-mode", "--eval", "--strict", "--json", "-E",
                           f"builtins.mapAttrs (_: job: job.drvPath) (import {file}).jobs"],
                          env=os.environ | dict(NIX_REMOTE="dummy://"), capture_output=True, text=True, check=True)
    want = json.loads(want.stdout)
    assert len(want) == JOBS
    for before in ("other", "file"):
        code, out, err, log = run(before, [program, "--workers", "1", "--expr", f"(import {file}).jobs"])
        lines = [json.loads(line) for line in out.splitlines()]
        failed = [line for line in lines if line.get("error")]
        got = {line["attr"]: line.get("drvPath") for line in lines}
        problems = []
        if code or got != want:
            problems.append(f"status {code}, {len(got)} jobs of {len(want)}, {len(failed)} errors: {failed[:1]} {err[-300:]}")
        if not log.startswith("on\n"):
            problems.append(f"it does not use the evaluator, the log is {log[:300]!r}")
        report(f"jobs, memory full by {before}", problems)


def full(program, file):
    code, out, err, log = run("nothing", [program, "--workers", "1", "--expr", f"(import {file}).full"],
                              _NIX_EVAL_CORE_BYTES=str(300 * MB))
    problems = []
    if not log.startswith("on\n") or "heap is full" not in log:
        problems.append(f"the heap is not full, the log is {log[:300]!r}")
    if code == 0:
        problems.append(f"status 0 with {out.count(chr(10))} lines, {out.count('error')} errors")
    if "cannot go on" not in err or "NIX_EVAL_CORE=off" not in err:
        problems.append(f"the text is {err[-300:]!r}")
    report("jobs with a full heap", problems, f", status {code}")


def shared(program, file):
    """The second job has the text of the first one if the error is not from the evaluation itself: then Nix keeps the text."""
    code, out, err, _ = run("nothing", [program, "--workers", "1", "--force-recurse", "--option", "restrict-eval", "true", "-I",
                                        os.path.dirname(file), "--expr", f"(import {file}).shared"])
    texts = {line["attr"]: line.get("error", "") for line in map(json.loads, out.splitlines())}
    for name, part in [("forbidden", "restricted mode"), ("json", "json.exception"), ("hash", "wrong length"), ("thrown", "for each job")]:
        first, second = texts.get(f"{name}.a", ""), texts.get(f"{name}.b", "")
        is_same = name != "thrown"
        is_good = code == 0 and f"{name}-a" in first and part in first and part in second and (first == second) == is_same
        report(f"jobs with the same failed value, {name}", [] if is_good else [f"status {code}, {first!r} {second!r} {err[-300:]}"])


def main():
    package, parts = sys.argv[1].rstrip("/"), sys.argv[2:] or ["programs", "again", "jobs", "names", "full", "shared"]
    if not shutil.which("systemd-run"):
        sys.exit("not run: there is no systemd-run")
    program = os.environ.get("NIX_EVAL_JOBS")
    with tempfile.TemporaryDirectory() as folder:
        file = f"{folder}/program.nix"
        with open(file, "w") as out:
            out.write(PROGRAM)
        for part in parts:
            if part in ("programs", "again"):
                {"programs": programs, "again": again}[part](package, file)
            elif not program:
                print(f"{part}: not run, set NIX_EVAL_JOBS")
            else:
                {"jobs": jobs, "names": names, "full": full, "shared": shared}[part](program, file)
    sys.exit(bad != 0)


if sys.argv[1] == "--inside":
    inside(sys.argv[2], sys.argv[3], sys.argv[4:])
main()
