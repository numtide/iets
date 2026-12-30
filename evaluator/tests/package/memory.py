#!/usr/bin/env python3
"""memory.py PACKAGE [programs|jobs|full|shared]    little free memory, in a small control group, against Nix 2.36.0

First another process has most of the memory for one second, or pages of a file fill it. Nix goes on, so the evaluator has to do so, too: no
new start without it, and no job without its result. `full`: the evaluator really cannot go on. Then nix-eval-jobs may not look successful.
`shared`: two jobs with the same failed value. The first three need systemd-run, and the last three need NIX_EVAL_JOBS, a nix-eval-jobs
with the libraries of PACKAGE."""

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
ROOM = {"other": 700 * MB, "file": 450 * MB, "nothing": 6 << 30}
SECONDS = 1.0
JOBS = 300

# About 100 MB live from the start to the end, and much garbage.
PROGRAM = """
let
  inherit (builtins) concatLists foldl' genList length listToAttrs toString;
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
      input = drv "input" (builtins.fetchurl "https://example.invalid/a");
    in
    { a = drv "job-a" input; b = drv "job-b" input; };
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


def run(before, command, **more):
    """@return the exit status, stdout, stderr and the log of the evaluator"""
    with tempfile.TemporaryDirectory() as folder:
        env = {name: value for name, value in os.environ.items() if not name.startswith(("NIX_", "_NIX_"))}
        env |= dict(HOME=folder, XDG_CACHE_HOME=f"{folder}/cache", NIX_REMOTE=f"{folder}/root", NIX_CONF_DIR="/var/empty",
                    NIX_USER_CONF_FILES="/dev/null", _NIX_EVAL_CORE_LOG=f"{folder}/log", NO_COLOR="1") | more
        scope = ["systemd-run", "--user", "--scope", "-q", "--expand-environment=no", "-p", f"MemoryMax={ROOM[before]}", "-p", "MemorySwapMax=0",
                 "-p", "OOMPolicy=continue"]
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
    """The second job has the text of the first one: Nix keeps the text of an error that is not from the evaluation itself."""
    code, out, err, _ = run("nothing", [program, "--workers", "1", "--option", "restrict-eval", "true", "-I", os.path.dirname(file),
                                        "--expr", f"(import {file}).shared"])
    texts = [json.loads(line).get("error", "") for line in out.splitlines()]
    is_good = code == 0 and len(texts) == 2 and texts[0] == texts[1] and "job-a" in texts[0] and "restricted mode" in texts[0]
    report("jobs with the same failed value", [] if is_good else [f"status {code}, {texts} {err[-300:]}"])


def main():
    package, parts = sys.argv[1].rstrip("/"), sys.argv[2:] or ["programs", "jobs", "full", "shared"]
    if not shutil.which("systemd-run"):
        sys.exit("not run: there is no systemd-run")
    program = os.environ.get("NIX_EVAL_JOBS")
    with tempfile.TemporaryDirectory() as folder:
        file = f"{folder}/program.nix"
        with open(file, "w") as out:
            out.write(PROGRAM)
        for part in parts:
            if part == "programs":
                programs(package, file)
            elif not program:
                print(f"{part}: not run, set NIX_EVAL_JOBS")
            else:
                {"jobs": jobs, "full": full, "shared": shared}[part](program, file)
    sys.exit(bad != 0)


if sys.argv[1] == "--inside":
    inside(sys.argv[2], sys.argv[3], sys.argv[4:])
main()
