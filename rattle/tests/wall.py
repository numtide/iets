#!/usr/bin/env python3
"""wall.py ROUNDS WORKLOAD[,WORKLOAD..] BIN..    time and memory with all cores: iets, then each BIN

For each mode, it prints medians: wall time, processor time and peak RSS. The runs of the modes alternate. Each program runs with
each number of workers in WORKERS (default: "1 4"; 4 is the default of iets). The other modes of iets are without a cache and with
its compiled files. Those of BIN are `none` (--check helpers), `empty` (a new check cache for each run) and `warm` (one from an
earlier run).
taskset -c 0-7,16-23 wall.py ..    keeps all of them on some cores
"""
import os
import pathlib
import statistics
import subprocess
import sys
import tempfile
import time

TESTS = pathlib.Path(__file__).resolve().parent
DATA = pathlib.Path(os.environ.get("RATTLE_HOME", pathlib.Path.home() / "tmp/rattle")) / "base"
BASELINE = os.environ.get("BASELINE", str(DATA / "iets-rust-c3427aca"))
WORKERS = os.environ.get("WORKERS", "1 4").split()
NIXPKGS = os.environ.get("NIXPKGS") or (DATA / "nixpkgs-path").read_text().strip()


def modes(folder, binaries):
    """The name, the command and the cache folder of each mode. Without a folder, each run gets a new one."""
    for workers in WORKERS:
        command = [BASELINE, "eval", "--impure", "--workers", workers]
        yield f"iets, {workers} workers", [*command, "--no-cache"], folder
        yield f"iets, {workers} workers, files", [*command, "--no-tracing-cache", "--cache-dir", f"{folder}/files"], folder
    for binary in binaries:
        name, command = os.path.basename(binary), [os.path.realpath(binary), "--eval", "--readonly-mode"]
        for workers in WORKERS:
            own = ["env", f"NIXEVAL_WORKERS={workers}", *command]
            yield f"{name}, {workers} workers, none", [*own, "--check", "helpers"], folder
            yield f"{name}, {workers} workers, empty", own, None
            yield f"{name}, {workers} workers, warm", own, f"{folder}/{name}"


def run(command, workload, cache, folder):
    """Wall milliseconds, processor milliseconds, peak MB, and the result."""
    environment = {
        "PATH": os.environ["PATH"], "HOME": folder, "NIX_PATH": f"nixpkgs={NIXPKGS}", "NIX_REMOTE": "dummy://",
        "NIX_CONF_DIR": "/var/empty", "NIX_USER_CONF_FILES": "/dev/null",
        "XDG_CACHE_HOME": cache or tempfile.mkdtemp(dir=folder),
    }
    with tempfile.TemporaryFile() as errors:
        start = time.perf_counter()
        process = subprocess.Popen([*command, f"{workload}.nix"], stdout=subprocess.PIPE, stderr=errors, env=environment)
        result = process.stdout.read()
        _, status, usage = os.wait4(process.pid, 0)
        wall = time.perf_counter() - start
        process.returncode = status
        if status != 0:
            errors.seek(0)
            sys.exit(f"{command}: {errors.read()[-500:].decode(errors='replace')}")
    return (wall * 1e3, (usage.ru_utime + usage.ru_stime) * 1e3, usage.ru_maxrss * 1024 / 1e6), result.strip(b'"\n')


def measure(rounds, workload, all_modes, folder):
    for _, command, cache in all_modes:
        run(command, workload, cache, folder)
    numbers, results = {name: [] for name, _, _ in all_modes}, set()
    for i in range(rounds):
        for name, command, cache in all_modes if i % 2 else reversed(all_modes):
            own, result = run(command, workload, cache, folder)
            numbers[name].append(own)
            results.add(result)
    print(workload if len(results) == 1 else f"{workload}: THE RESULTS DIFFER")
    for name, own in numbers.items():
        walls = [it[0] for it in own]
        wall, processor, memory = (statistics.median(column) for column in zip(*own))
        spread = f"({min(walls):.0f} - {max(walls):.0f})"
        print(f"  {name:28} {wall:6.0f} ms {spread:15} cpu {processor:6.0f} ms  rss {memory:5.0f} MB", flush=True)


def main():
    if len(sys.argv) < 4:
        sys.exit(__doc__)
    rounds, workloads, binaries = int(sys.argv[1]), sys.argv[2].split(","), sys.argv[3:]
    binaries = [os.path.realpath(binary) for binary in binaries]
    with tempfile.TemporaryDirectory() as folder:
        os.chdir(TESTS / "../../bench/workloads")
        for workload in workloads:
            measure(rounds, workload, list(modes(folder, binaries)), folder)


if __name__ == "__main__":
    main()
