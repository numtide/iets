#!/usr/bin/env python3
"""starts.py PACKAGE    a new start of the program with strange arguments, and an output that has no room, against Nix 2.36.0

A value that the evaluator cannot give to Nix makes the program start again without it. This start gets the same arguments, variables and
files. On macOS, the test makes a small disk in a file, and Nix fills it: there the system writes nothing of a text that has no room."""

import os
import shutil
import subprocess
import sys
import tempfile

NIX = os.path.dirname(os.path.dirname(os.environ.get("NIX_ORACLE", "/nix/store/2k0k60h2bzva1ic8smphmppq7d5fi5s3-nix-2.36.0/bin/nix-instantiate")))
MAC = sys.platform == "darwin"
AGAIN = '{ a ? "none", b ? 1 }: builtins.trace "one time" [ a b (builtins.getEnv "X") (builtins.getEnv "E") "${<nix/fetchurl.nix>}" ]'
MUCH = 'builtins.genList (i: if i == 60000 then "${<nix/fetchurl.nix>}" else "a long text ${toString i}") 70000'
LARGE = "builtins.genList (i: { a = i; b = toString i; }) 900000"


def cases(package, folder):
    """The name, the program, its arguments and more variables."""
    instantiate, nix = f"{package}/bin/nix-instantiate", f"{package}/bin/nix"
    whole = ["--eval", "--strict", "-E", f"import {folder}/again.nix {{ }}"]
    text = ["--eval", "--strict", "-E", f"import {folder}/again.nix", "--argstr", "a"]
    command = ["eval", "--impure", "--expr", f"import {folder}/again.nix {{ }}"]
    shell = lambda line: ["bash", "-c", line.replace("RUN", f"{instantiate} --eval --strict -E")]
    yield "plain", instantiate, [instantiate, *whole], {}
    yield "an empty argument", instantiate, [instantiate, *text, ""], {}
    yield "empty arguments at the end", instantiate, [instantiate, *text, "", "--arg", "b", "2", "--argstr", "a", ""], {}
    yield "no UTF-8", instantiate, [instantiate, *text, b"\xff\xfe\n\t="], {}
    yield "900 KB of arguments", instantiate, [instantiate, *text, "y" * 100000] + ["--argstr", "a", "z" * 100000] * 8, {}
    yield "a large variable", instantiate, [instantiate, *whole], {"E": "v" * 100000}
    yield "an empty name", nix, ["", *command], {}
    yield "a name that Nix does not know", nix, ["another", *command], {}
    yield "the name of another program", nix, ["nix-instantiate", *whole], {}
    yield "a path that does not exist", nix, ["/none/nix-instantiate", *whole], {}
    yield "closed files", None, shell(f"RUN 'import {folder}/again.nix {{ }}' <&- >&-"), {}
    yield "a reader that ends", None, shell(f"RUN 'import {folder}/much.nix' | head -c 100"), {}
    yield "more at the end of a file", None, shell(f"echo start > {folder}/x; RUN 'import {folder}/much.nix' >> {folder}/x; cksum < {folder}/x"), {}


def run(package, folder, program, words, more):
    log = f"{folder}/log"
    if os.path.exists(log):
        os.unlink(log)
    settings = {"PATH": os.environ["PATH"], "HOME": folder, "NIX_CONF_DIR": folder, "NIX_REMOTE": "dummy://", "NIX_PATH": "", "X": "x y\nz", "_NIX_EVAL_CORE_LOG": log, "NIX_CONFIG": "experimental-features = nix-command"}
    done = subprocess.run(words, executable=program, env=settings | more, cwd=folder, stdin=subprocess.DEVNULL, capture_output=True, timeout=300)
    state = open(log).read() if os.path.exists(log) else ""
    return (done.returncode, done.stdout, done.stderr.replace(package.encode(), b"NIX")), state


def bytes_on_a_full_disk(package, folder):
    """How much of 40 MB of JSON is on a disk of 24 MB, and the status."""
    disk, image = f"{folder}/disk", f"{folder}/disk.dmg"
    os.makedirs(disk)
    subprocess.run(["/usr/bin/hdiutil", "create", "-quiet", "-size", "24m", "-fs", "APFS", image], check=True)
    subprocess.run(["/usr/bin/hdiutil", "attach", "-quiet", "-nobrowse", "-noautoopen", "-mountpoint", disk, image], check=True)
    try:
        (status, _, _), state = run(package, folder, None, ["bash", "-c", f"{package}/bin/nix-instantiate --eval --strict --json -E 'import {folder}/large.nix' > {disk}/x"], {})
        return os.path.getsize(f"{disk}/x"), status, state
    finally:
        subprocess.run(["/usr/bin/hdiutil", "detach", "-quiet", "-force", disk])
        os.unlink(image)
        os.rmdir(disk)


def main(package):
    package = os.path.realpath(package)
    folder = os.path.realpath(tempfile.mkdtemp(prefix="starts"))
    for name, text in {"again": AGAIN, "much": MUCH, "large": LARGE}.items():
        with open(f"{folder}/{name}.nix", "w") as file:
            file.write(text)
    bad = 0
    names = [case[0] for case in cases(NIX, folder)]
    for name, *one in zip(names, cases(NIX, folder), cases(package, folder)):
        (right, _), (found, state) = run(NIX, folder, *one[0][1:]), run(package, folder, *one[1][1:])
        problem = "" if right == found else f"DIFFERENT: {str(right)[:300]}\n  {str(found)[:300]}"
        if "again" not in state:
            problem += f" NOT PROVEN: there was no new start: {state[:80]!r}"
        bad += problem != ""
        print(f"{name}: {problem or 'same'}")
    if MAC:
        (right, right_status, _), (found, status, state) = bytes_on_a_full_disk(NIX, folder), bytes_on_a_full_disk(package, folder)
        # Nix fills the disk and says nothing. The free room of a new disk is not always the same.
        is_good = status == right_status and right > 1 << 24 and abs(right - found) < 1 << 20 and state.startswith("on")
        bad += not is_good
        print(f"a full disk: {'same' if is_good else 'DIFFERENT'}, {right} bytes and {found}, status {right_status} and {status}")
    else:
        full = ["bash", "-c", f"PACKAGE/bin/nix-instantiate --eval --strict --json -E 'import {folder}/large.nix' > /dev/full"]
        (right, _), (found, state) = (run(p, folder, None, [word.replace("PACKAGE", p) for word in full], {}) for p in (NIX, package))
        bad += right != found or not state.startswith("on")
        print(f"a full disk: {'same' if right == found and state.startswith('on') else 'DIFFERENT'}, status {right[0]} and {found[0]}")
    shutil.rmtree(folder)
    print(f"starts: {len(names) + 1} cases, {bad} different")
    return bad != 0


if __name__ == "__main__":
    if len(sys.argv) != 2:
        sys.exit(__doc__)
    sys.exit(main(sys.argv[1]))
