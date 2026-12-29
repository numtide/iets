"""Shared by the tools for random programs: how to run a program, to compare it with Nix, and to make it small."""

import collections
import concurrent.futures
import contextlib
import ctypes
import os
import random
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time

NIX = os.environ.get("NIX_ORACLE", "/nix/store/2k0k60h2bzva1ic8smphmppq7d5fi5s3-nix-2.36.0/bin/nix-instantiate")
JOBS = int(os.environ.get("JOBS", "5"))
TESTS = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
LIMIT = int(os.environ.get("LIMIT", "0")) or 30 * int(os.environ.get("SLOWER", "1"))
# In MB. A random program can need any amount, and several of them run at the same time.
MEMORY = int(os.environ.get("MEMORY", "2000"))

# These differences are wrong results. The others are the order of texts, positions, and work that was done again.
WRONG = ("crash", "exit", "value", "message", "stderr", "test")

# The way of a tool that has no way `plain`
WITHOUT_SETTINGS = {"edits": "edits"}

Result = collections.namedtuple("Result", "code out err counts")


def outside(name, place, read):
    """A file or a folder that is not in the repository. lib.sh has the list. There is no default."""
    folder = os.environ.get("NIXEVAL_DATA")
    if found := os.environ.get(name):
        return found
    if not folder:
        print(f"not run: set {name} or NIXEVAL_DATA")
        sys.exit(3)
    return open(f"{folder}/{place}").read().strip() if read else f"{folder}/{place}"


def nixpkgs():
    return outside("NIXPKGS", "base/nixpkgs-path", True)


def references():
    return outside("REFS", "refs", False)


def environment(folder):
    """No setting of the user, and a cache that is empty. The settings NIXEVAL_* say how to test."""
    names = {name: value for name, value in os.environ.items() if name in ("PATH", "TMPDIR") or name.startswith("NIXEVAL_")}
    return names | {
        "HOME": "/fake-home",
        "NIX_REMOTE": "dummy://",
        "NIX_STATE_DIR": "/var/empty",
        "NIX_CONF_DIR": "/var/empty",
        "NIX_USER_CONF_FILES": "/dev/null",
        "NIX_PATH": "",
        "NO_COLOR": "1",
        "LC_ALL": "C",
        "XDG_CACHE_HOME": f"{folder}/cache",
    }


def run(command, folder, variables=None, text=None):
    """Runs a command in a folder. `counts` has the sums of the file NIXEVAL_COUNTS."""
    # Not in the folder: a program can read all of it, and a second time after a new start.
    counts_file = f"{tempfile.gettempdir()}/counts.{os.getpid()}.{random.getrandbits(48)}"
    env = environment(folder) | {"NIXEVAL_COUNTS": counts_file} | (variables or {})
    pipe = subprocess.PIPE
    stdin = subprocess.DEVNULL if text is None else pipe
    process = subprocess.Popen(command, stdin=stdin, stdout=pipe, stderr=pipe, env=env, cwd=folder, process_group=0)
    guard = threading.Thread(target=stop_at_limits, args=(process,), daemon=True)
    guard.start()
    try:
        out, err = process.communicate(text)
    finally:
        kill(process)
        guard.join()
        counts = read_counts(counts_file)
    code = process.returncode if process.returncode >= 0 else 128 - process.returncode
    return Result(code, out.decode(errors="replace"), err.decode(errors="replace"), counts)


def kill(process):
    """Ends the program and all that it started."""
    # macOS does not permit it for a program that has ended.
    with contextlib.suppress(ProcessLookupError, PermissionError):
        os.killpg(process.pid, signal.SIGKILL)


def resident(pid):
    """The memory of a program in bytes, or None after its end."""
    if sys.platform == "darwin":
        # `rusage_info_v0` of <sys/resource.h>: `ri_resident_size` comes after a name of 16 bytes and 6 numbers.
        numbers = (ctypes.c_uint64 * 12)()
        return numbers[8] if ctypes.CDLL(None).proc_pid_rusage(pid, 0, numbers) == 0 else None
    try:
        with open(f"/proc/{pid}/statm") as file:
            return int(file.read().split()[1]) * os.sysconf("SC_PAGE_SIZE")
    except (OSError, IndexError):
        return None


def stop_at_limits(process):
    """Such a program ends with 137, as a crash."""
    end = time.monotonic() + LIMIT
    while process.poll() is None:
        memory = resident(process.pid)
        if memory is None:
            return
        if memory > MEMORY << 20 or time.monotonic() > end:
            return kill(process)
        time.sleep(0.05)


def peak(used):
    """The most memory of a program in bytes, from what `wait4` gives."""
    return used.ru_maxrss * (1 if sys.platform == "darwin" else 1024)


def read_counts(path):
    counts = collections.Counter()
    if os.path.exists(path):
        for line in open(path):
            key, _, value = line.strip().partition(" ")
            if value.isdigit():
                counts[key] += int(value)
            elif key == "again":
                counts["again"] += 1
        os.remove(path)
    return counts


def last_error(text):
    lines = [line.strip() for line in text.splitlines() if line.strip().startswith("error:")]
    return lines[-1] if lines else text[-200:]


def state(expected, found):
    """As `state` in ../lib.sh. `order` is for the same texts in another order."""
    if found.code >= 124:
        return "crash"
    if expected.code >= 124:
        return "unknown"
    if expected.code != found.code:
        return "exit"
    if expected.out != found.out:
        return "value"
    if expected.err == found.err:
        return "ok"
    if expected.code == 0:
        return "order" if sorted(expected.err.splitlines()) == sorted(found.err.splitlines()) else "stderr"
    if last_error(expected.err) != last_error(found.err):
        return "message"
    return "place"


class Way:
    """A line of a file such as ../ways/ways: a name, settings, and what NIXEVAL_COUNTS has to show."""

    def __init__(self, line):
        self.name, *words = line.split()
        self.settings = [word for word in words if "=" in word]
        self.needs = [word.split(">") for word in words if ">" in word]

    def variables(self, seed):
        """{1..50} becomes a number of this range, which depends on the seed only."""
        numbers = random.Random(f"{self.name} {seed}")
        pick = lambda match: str(numbers.randint(int(match[1]), int(match[2])))
        return dict(re.sub(r"\{(\d+)\.\.(\d+)\}", pick, setting).split("=", 1) for setting in self.settings)


def ways(path=None):
    """All ways but those with `only=`, which are for chosen programs."""
    path = path or os.environ.get("WAYS", f"{TESTS}/ways/ways")
    return [Way(line) for line in open(path) if line.strip() and not line.startswith("#") and " only=" not in line]


class Folder:
    """A folder for one program, which ends with it."""

    def __enter__(self):
        self.path = tempfile.mkdtemp(prefix="random-")
        return self.path

    def __exit__(self, *_):
        subprocess.run(["chmod", "-R", "u+w", self.path], check=False)
        shutil.rmtree(self.path, ignore_errors=True)


def first_difference(one, other):
    """The first line of the output of `one` that is another one in `other`."""
    texts = [f"status {result.code}\n{result.out}\n{result.err}".split("\n") for result in (one, other)]
    for line, partner in zip(*texts):
        if line != partner:
            at = next((i for i, (a, b) in enumerate(zip(line, partner)) if a != b), 0)
            return line[max(0, at - 80) :]
    return "(the end)"


class Report:
    """Counts states, and prints the first programs of each kind of difference."""

    def __init__(self, most=3):
        self.states = collections.Counter()
        self.sums = collections.defaultdict(collections.Counter)
        self.most = most

    def add(self, name, way, seed, expected, found):
        self.states[f"{way} {name}"] += 1
        self.sums[way].update(found.counts)
        if name not in WRONG + ("place", "order", "again") or self.states[f"{way} {name}"] > self.most:
            return
        print(f"{name} {way}: program {seed}")
        print(f"  Nix: {first_difference(expected, found):.200}\n  now: {first_difference(found, expected):.200}")
        sys.stdout.flush()

    def finish(self, what, used):
        """The exit status: 1 for a difference, 2 if a setting had no effect. The file ../known has lines "STATE random/TOOL": this
        tool finds these differences from Nix also without a setting. The file ../starts has lines "random/TOOL/WAY"."""
        print(f"{what}. " + ", ".join(f"{name}: {number}" for name, number in sorted(self.states.items())))
        tool = os.path.basename(sys.argv[0]).removesuffix(".py")
        known = {
            f"{WITHOUT_SETTINGS.get(tool, 'plain')} {line.split()[0]}"
            for line in open(f"{TESTS}/known")
            if line.split()[1:] == [f"random/{tool}"]
        } | {f"{line.strip().rsplit('/')[-1]} again" for line in open(f"{TESTS}/starts") if line.startswith(f"random/{tool}/")}
        bad = [name for name in self.states if name.split()[-1] in WRONG + ("place", "order", "again")]
        status = int(any(name not in known for name in bad))
        for way in used:
            for key, least in way.needs:
                if self.sums[way.name][key] <= int(least):
                    print(f"unused {way.name}: {key} {self.sums[way.name][key]}")
                    status = 2
        return status


def in_parallel(function, items):
    with concurrent.futures.ThreadPoolExecutor(JOBS) as pool:
        yield from pool.map(function, items)


# A program as a tree. The generators put marks around each expression; `strip` takes them out.
OPEN, MIDDLE, CLOSE = "\x01", "\x02", "\x03"


def mark(number, text):
    return f"{OPEN}{number}{MIDDLE}{text}{CLOSE}"


def strip(text):
    return re.sub(f"{OPEN}\\d+{MIDDLE}|{CLOSE}", "", text)


def spans(text):
    """(start, end, number) of each marked expression, the outer ones first."""
    found, stack = [], []
    for match in re.finditer(f"{OPEN}(\\d+){MIDDLE}|{CLOSE}", text):
        if match[0] == CLOSE:
            start, number = stack.pop()
            found.append((start, match.end(), number))
        else:
            stack.append((match.start(), int(match[1])))
    return sorted(found, key=lambda span: span[0] - span[1])


def without_lines(text, is_bad):
    """The generators write each definition and each item on a line of its own."""
    lines = text.split("\n")
    size = max(1, len(lines) // 2)
    while size >= 1:
        at = 0
        while at < len(lines):
            candidate = lines[:at] + lines[at + size :]
            if is_bad(strip("\n".join(candidate))):
                lines = candidate
            else:
                at += size
        size //= 2
    return "\n".join(lines)


def reduce(text, simple, is_bad, steps=400):
    """Leaves out lines, and then replaces expressions by simple ones or by a part of them with the same type, while the program
    stays bad. `simple(number)` gives (type, texts) for an expression."""
    text = without_lines(text, is_bad)
    done = False
    while not done and steps > 0:
        done = True
        for start, end, number in spans(text):
            type_, texts = simple(number)
            inner = [text[start + a : start + b] for a, b, other in spans(text[start:end])[1:] if simple(other)[0] == type_]
            for other in [*texts, *inner[:4]]:
                if len(strip(other)) >= len(strip(text[start:end])):
                    continue
                steps -= 1
                candidate = text[:start] + other + text[end:]
                if is_bad(strip(candidate)):
                    text, done = candidate, False
                    break
            if not done or steps <= 0:
                break
    return strip(without_lines(text, is_bad))


def main(run_main):
    try:
        sys.exit(run_main(sys.argv[1:]))
    except KeyboardInterrupt:
        sys.exit(130)
