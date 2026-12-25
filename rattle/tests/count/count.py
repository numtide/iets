#!/usr/bin/env python3
"""Exact instruction counts of a program, without the noise of samples.

  count.py run COUNTS PROGRAM [ARGUMENT..]     runs it in qemu-user, and writes the count of each address to COUNTS
  count.py functions COUNTS PROGRAM [N]        its functions by their own instructions
  count.py diff COUNTS PROGRAM COUNTS2 PROGRAM2 [N]   the functions whose counts differ most
  count.py asm COUNTS PROGRAM FUNCTION [LEAST] the machine code of a function with the counts of at least LEAST

QEMU is the folder of qemu-user with `bin` and `include`. The PATH needs cc, nm, readelf and objdump.
A NixOS system needs about 15 s. The whole count agrees with `perf stat -e instructions:u` within 1 %."""
import bisect, collections, os, re, subprocess, sys, tempfile

HERE = os.path.dirname(os.path.realpath(__file__))


def output(*command):
    return subprocess.run(command, capture_output=True, text=True, check=True).stdout


def run(counts, program, *arguments):
    qemu = os.environ["QEMU"]
    machine = re.search(r"Machine:\s+(.*)", output("readelf", "-h", program))[1]
    arch = "aarch64" if "AArch64" in machine else "x86_64"
    with tempfile.TemporaryDirectory() as folder:
        plugin = folder + "/count.so"
        # The header of QEMU includes it only for the names of these types.
        with open(folder + "/glib.h", "w") as file:
            file.write("typedef struct GArray GArray; typedef struct GByteArray GByteArray;")
        subprocess.run(["cc", "-O2", "-shared", "-fPIC", f"-I{folder}", f"-I{qemu}/include", HERE + "/count.c", "-o", plugin], check=True)
        command = [f"{qemu}/bin/qemu-{arch}", "-cpu", "max", "-plugin", f"{plugin},out={counts}", program, *arguments]
        return subprocess.run(command).returncode


def load(counts, program):
    """The counts by address in the file, and the functions as (address, size, name)."""
    lines = (line.split() for line in open(counts))
    start = int(next(lines)[0], 16)
    by_address = collections.Counter()
    for at, n in lines:
        by_address[int(at, 16)] += int(n)
    text = re.search(r"LOAD\s+\S+ (0x\S+).* R E ", output("readelf", "-lW", program))[1]
    is_fixed = "EXEC" in output("readelf", "-h", program)
    bias = 0 if is_fixed else start - int(text, 16) & ~0xFFF
    names = re.findall(r"^(\S+) (\S+) [tTwW] (.*)$", output("nm", "-CSn", "--defined-only", program), re.M)
    functions = [(int(at, 16), int(size, 16), re.sub(r"::h[0-9a-f]{16}", "", name)) for at, size, name in names]
    return collections.Counter({at - bias: n for at, n in by_address.items()}), functions


def by_function(counts, program):
    by_address, functions = load(counts, program)
    starts = [at for at, _, _ in functions]
    result = collections.Counter()
    for at, n in by_address.items():
        i = bisect.bisect_right(starts, at) - 1
        is_inside = i >= 0 and at < functions[i][0] + functions[i][1]
        result[functions[i][2] if is_inside else "(libraries)"] += n
    return result


def asm(counts, program, wanted, least=1):
    by_address, functions = load(counts, program)
    own = lambda f: sum(n for at, n in by_address.items() if f[0] <= at < f[0] + f[1])
    at, size, name = max((f for f in functions if wanted in f[2]), key=own)
    print(name)
    code = output("objdump", "-dC", "--no-show-raw-insn", f"--start-address={at}", f"--stop-address={at + size}", program)
    for line in re.findall(r"^\s*([0-9a-f]+):\s*(.*)$", code, re.M):
        n = by_address[int(line[0], 16)]
        if n >= int(least):
            print(f"{n:12} {line[0]}: {line[1]}")


def main():
    what, *rest = sys.argv[1:] or ["help"]
    if what == "run":
        sys.exit(run(*rest))
    elif what == "asm":
        asm(*rest)
    elif what == "functions":
        found = by_function(*rest[:2])
        print(f"{sum(found.values()) / 1e6:10.2f} M")
        for name, n in found.most_common(int(rest[2]) if rest[2:] else 40):
            print(f"{n / 1e6:10.2f} {name}")
    elif what == "diff":
        old, new = by_function(*rest[:2]), by_function(*rest[2:4])
        print(f"{sum(old.values()) / 1e6:10.2f} {sum(new.values()) / 1e6:10.2f} M")
        names = sorted(old | new, key=lambda name: -abs(new[name] - old[name]))
        for name in names[: int(rest[4]) if rest[4:] else 40]:
            print(f"{old[name] / 1e6:10.2f} {new[name] / 1e6:10.2f} {(new[name] - old[name]) / 1e6:+9.2f} {name}")
    else:
        print(__doc__)


main()
