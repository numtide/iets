#!/usr/bin/env python3
"""edits.py SEED COUNT BIN        random projects with files, folders, links and variables, and random edits of them
edits.py nixos SEED COUNT BIN  random edits of the configuration of a NixOS system
edits.py show SEED             prints the first state of a project and its edits

After each edit, BIN runs with the cache of the runs before, and the result has to be the one of a new evaluation. For a project,
that is Nix. For a system it is BIN with an empty cache, and Nix for each tenth edit. COUNT is the number of edits; a project
has EDITS=8 of them, one after the other.

FIRST, NEXT and NEED are those of ../edits/run.sh: options for the first run and for the others, with @ for the folder of the cache,
and what NIXEVAL_COUNTS has to show.
"""

import os
import sys
import re
import shutil

sys.dont_write_bytecode = True
import common
import programs

EDITS = int(os.environ.get("EDITS", "8"))
FIRST, NEXT = (os.environ.get(name, "").split() for name in ("FIRST", "NEXT"))
NEED = common.Way("edits " + os.environ.get("NEED", ""))


class Text(programs.Program):
    """An expression that reads files, folders and variables."""

    def __init__(self, seed, project, index):
        super().__init__(seed)
        self.budget = self.pick([10, 30, 80])
        self.project = project
        self.index = index

    def forms(self):
        return super().forms() | {self.outside: 40, self.effect: 5}

    def effect(self, type, scope, depth):
        words = f"text {self.random.randint(0, 99)}"
        return f'(builtins.{self.pick(["trace", "warn"])} "{words}" {self.expr(type, scope, depth)})'

    def outside(self, type, scope, depth):
        files = [f"(import ./m{i}.nix)" for i, other in enumerate(self.project.types) if i > self.index and other == type]
        if files and self.chance(0.7):
            return self.pick(files)
        number = self.random.randrange(3)
        if type == "str":
            return self.pick(
                [
                    f"(builtins.readFile ./t{number})",
                    f'(builtins.getEnv "V{number}")',
                    f'"${{./d{number}}}"',
                    f'"${{./t{number}}}"',
                    f'(builtins.hashFile "sha256" ./t{number})',
                    f"(builtins.toJSON (builtins.readDir ./d{number}))",
                    f'(toString (builtins.unsafeGetAttrPos "a" {{ a = {self.expr("int", scope, 1)}; }}).column)',
                    f"(builtins.readFileType ./d{number}/a)",
                    "(builtins.readFile ./l/a)",
                    f'"${{builtins.path {{ path = ./d{number}; name = "n"; filter = p: t: baseNameOf p != (import ./name.nix); }}}}"',
                    "(import ./name.nix)",
                    "(builtins.substring 11 40 (toString ./t0))",
                ]
            )
        if type == "int":
            return self.pick(
                [
                    f"(builtins.fromJSON (builtins.readFile ./j{number}.json)).n",
                    f"(builtins.stringLength (builtins.readFile ./t{number}))",
                    f"(scopedImport {{ k = {self.expr('int', scope, 1)}; }} ./scoped.nix)",
                    "__curPos.line",
                    "(import <q>)",
                    "(builtins.fromTOML (builtins.readFile ./c.toml)).n",
                    "(import ./l)",
                ]
            )
        if type == "bool":
            return self.pick(
                [
                    f"(builtins.pathExists ./d{number}/b)",
                    "(builtins.pathExists ./no/such)",
                    f"(builtins.pathExists ./m{number}.nix)",
                ]
            )
        return self.expr(type, scope, depth)


class Project:
    """The state of a folder. `types` has the type of each file m0.nix, m1.nix, .."""

    def __init__(self, seed, folder):
        self.random = programs.random.Random(f"project {seed}")
        self.seed = seed * 1000
        self.folder = folder
        self.is_flake = self.random.random() < 0.25
        self.variables = {"V0": "zero", "V1": "one", "NIX_PATH": f"q={folder}/m-q1.nix"}
        maker = programs.Program(seed)
        self.types = [maker.set_type(2), *(maker.type(2) for _ in range(self.random.randint(3, 9)))]
        self.output = [] if "function" in str(self.types[0]) else ["--json"]
        self.history = []
        self.log = []
        self.make()

    def path(self, name):
        return f"{self.folder}/{name}"

    def write(self, name, text):
        with open(self.path(name), "w") as file:
            file.write(text)

    def read(self, name):
        with open(self.path(name)) as file:
            return file.read()

    def make(self):
        for i in range(3):
            self.write(f"t{i}", f"text of {i}")
            self.write(f"j{i}.json", '{ "n": %d }' % i)
            os.mkdir(self.path(f"d{i}"))
            self.write(f"d{i}/a", str(i))
        for name, number in ("l1", 11), ("l2", 12):
            os.mkdir(self.path(name))
            self.write(f"{name}/default.nix", str(number))
            self.write(f"{name}/a", name)
        os.symlink("l1", self.path("l"))
        self.write("name.nix", '"b"')
        self.write("scoped.nix", "k + 1")
        self.write("c.toml", "n = 5")
        self.write("m-q1.nix", "21")
        self.write("m-q2.nix", "22")
        for i in range(len(self.types)):
            self.new_module(i)
        if self.is_flake:
            self.write(
                "flake.nix",
                '{ outputs = { self }: { v = import ./m0.nix; s = "${self}"; less = "${self}" < "/nix/store/h"; }; }',
            )

    def new_module(self, i):
        self.seed += 1
        type = self.types[i]
        self.write(f"m{i}.nix", Text(self.seed, self, i).expr(type, {}, self.random.randint(2, 6)) + "\n")

    def arguments(self):
        if self.is_flake:
            expression = f'(builtins.getFlake "path:{self.folder}").outputs'
            return ["--extra-experimental-features", "flakes nix-command", "-E", expression]
        return ["m0.nix"]

    # Edits. Each returns a text for the report, or None if it cannot be done now.

    def module(self):
        return f"m{self.random.randrange(len(self.types))}.nix"

    def another_module(self):
        i = self.random.randrange(len(self.types))
        self.new_module(i)
        return f"a new m{i}.nix"

    def another_number(self):
        name = self.module()
        text = self.read(name) if os.path.exists(self.path(name)) else ""
        numbers = list(re.finditer(r"(?<![\w.\"])\d+(?![\w.\"])", text))
        if not numbers:
            return None
        match = self.random.choice(numbers)
        self.write(name, text[: match.start()] + str(self.random.randint(0, 9)) + text[match.end() :])
        return f"a number in {name}"

    def another_place(self):
        name = self.module()
        if not os.path.exists(self.path(name)):
            return None
        text = self.read(name)
        self.write(name, self.random.choice(["\n\n", "# comment\n", "  ", "/* a */ "]) + text)
        return f"all of {name} moves"

    def text_file(self):
        name, text = self.random.choice(
            [
                (f"t{self.random.randrange(3)}", "new"),
                ("c.toml", "n = %d"),
                ("name.nix", '"a"'),
                (f"j{self.random.randrange(3)}.json", '{ "n": %d }'),
                ("scoped.nix", "k * %d"),
            ]
        )
        self.write(name, text.replace("%d", str(self.random.randint(0, 99))))
        return f"the text of {name}"

    def same_size_and_time(self):
        name = f"t{self.random.randrange(3)}"
        old = os.stat(self.path(name))
        self.write(name, self.read(name).swapcase())
        os.utime(self.path(name), ns=(old.st_atime_ns, old.st_mtime_ns))
        return f"{name} with the same size and time"

    def folder_entry(self):
        name = f"d{self.random.randrange(3)}/{self.random.choice('abc')}"
        path = self.path(name)
        kind = self.random.choice(["none", "file", "folder", "link", "program"])
        if os.path.isdir(path) and not os.path.islink(path):
            shutil.rmtree(path)
        elif os.path.lexists(path):
            os.remove(path)
        if kind == "folder":
            os.mkdir(path)
        elif kind == "link":
            os.symlink("a", path)
        elif kind != "none":
            self.write(name, str(self.random.randint(0, 9)))
            os.chmod(path, 0o755 if kind == "program" else 0o644)
        return f"{name} becomes: {kind}"

    def link(self):
        to = "l2" if os.readlink(self.path("l")) == "l1" else "l1"
        os.remove(self.path("l"))
        os.symlink(to, self.path("l"))
        return f"l leads to {to}"

    def variable(self):
        name = f"V{self.random.randrange(3)}"
        if self.random.random() < 0.2:
            self.variables.pop(name, None)
        else:
            self.variables[name] = f"value {self.random.randrange(100)}"
        return f"the variable {name}"

    def search_path(self):
        self.variables["NIX_PATH"] = f"q={self.folder}/m-q{self.random.randint(1, 2)}.nix"
        return "NIX_PATH"

    def broken(self):
        name = self.module()
        if self.random.random() < 0.5:
            self.write(name, "{ a = ; }")
            return f"{name} is no Nix"
        if os.path.exists(self.path(name)):
            os.remove(self.path(name))
        return f"{name} is gone"

    def swapped(self):
        same = [(i, k) for i, a in enumerate(self.types) for k, b in enumerate(self.types) if 0 < i < k and a == b]
        same = [(i, k) for i, k in same if all(os.path.exists(self.path(f"m{n}.nix")) for n in (i, k))]
        if not same:
            return None
        i, k = self.random.choice(same)
        first, second = self.read(f"m{i}.nix"), self.read(f"m{k}.nix")
        # A file may read only files with a higher number, or it could import itself.
        if any(int(n) <= k for n in re.findall(r"\./m(\d+)\.nix", first)):
            return None
        self.write(f"m{i}.nix", second)
        self.write(f"m{k}.nix", first)
        return f"m{i}.nix and m{k}.nix change their places"

    def touched(self):
        name = self.random.choice(["t0", "m0.nix", "d0", "c.toml"])
        if os.path.exists(self.path(name)):
            os.utime(self.path(name))
        return f"only the time of {name}"

    def undone(self):
        """An older state comes back. Its files are new ones."""
        if not self.history:
            return None
        old, self.variables = self.random.choice(self.history)
        self.variables = dict(self.variables)
        for name in os.listdir(self.folder):
            path = self.path(name)
            shutil.rmtree(path) if os.path.isdir(path) and not os.path.islink(path) else os.remove(path)
        shutil.copytree(old, self.folder, symlinks=True, dirs_exist_ok=True)
        return "an older state"

    def edit(self, keep):
        """One edit, or some at once. `keep` is a folder for the state before."""
        shutil.copytree(self.folder, keep, symlinks=True)
        before = (keep, dict(self.variables))
        kinds = {
            self.another_module: 5,
            self.another_number: 6,
            self.another_place: 3,
            self.text_file: 5,
            self.same_size_and_time: 2,
            self.folder_entry: 5,
            self.link: 2,
            self.variable: 3,
            self.search_path: 1,
            self.broken: 1,
            self.swapped: 1,
            self.touched: 1,
            self.undone: 3,
        }
        # A broken file stays broken until another edit, and then most results are errors.
        missing = [
            i
            for i in range(len(self.types))
            if not os.path.exists(self.path(f"m{i}.nix")) or self.read(f"m{i}.nix") == "{ a = ; }"
        ]
        done = []
        if missing:
            self.new_module(missing[0])
            done.append(f"a new m{missing[0]}.nix")
        while len(done) < self.random.choice([1, 1, 1, 2, 4]):
            text = self.random.choices(list(kinds), kinds.values())[0]()
            if text:
                done.append(text)
        self.history.append(before)
        self.log.append(", ".join(done))


def flags(words, cache):
    return [word.replace("@", cache) for word in words]


def evaluate(program, options, project, variables):
    command = [program, *options, "--eval", "--strict", *project.output, *project.arguments()]
    return common.run(command, project.folder, {**project.variables, **variables})


def test_project(seed, binary):
    """[(label, wanted, found), ..], with the log of the edits in the label."""
    results = []
    with common.Folder() as root:
        os.mkdir(f"{root}/w")
        cache = f"{root}/cache"
        os.mkdir(cache)
        project = Project(seed, f"{root}/w")
        # Nix copies a flake to its store, so that store must be one that can be written.
        store = f"{root}/store" if project.is_flake else "dummy://"
        for step in range(EDITS + 1):
            if step > 0:
                project.edit(f"{root}/old{step}")
            wanted = evaluate(common.NIX, [], project, {"XDG_CACHE_HOME": f"{root}/cache-nix", "NIX_REMOTE": store})
            for turn in range(2):
                options = flags(FIRST if (step, turn) == (0, 0) else NEXT, cache)
                found = evaluate(binary, options, project, {"XDG_CACHE_HOME": cache, "NIX_REMOTE": store})
                results.append(
                    (
                        f"{seed}, edit {step}{', again' if turn else ''}: {project.log[-1] if step else 'the first state'}",
                        wanted,
                        found,
                    )
                )
    return results


# A system. Each line of the configuration sets its own option.
LINES = [
    'networking.hostName = "h%d";',
    "services.openssh.enable = true;",
    "services.nginx.enable = true;",
    "services.fail2ban.enable = true;",
    'environment.etc."e1".text = "t%d";',
    "networking.firewall.allowedTCPPorts = [ %d ];",
    'boot.kernelParams = [ "x=%d" ];',
    "users.users.u1 = { isNormalUser = true; uid = 10%d; };",
    "users.groups.g%d = { };",
    "security.sudo.enable = false;",
    'systemd.services.s1 = { wantedBy = [ "multi-user.target" ]; script = "echo %d"; };',
    'time.timeZone = "Europe/Zurich";',
    "programs.zsh.enable = true;",
    "networking.useDHCP = false;",
    "nix.settings.max-jobs = %d;",
    'warnings = [ "number %d" ];',
    'assertions = [ { assertion = %d < 80; message = "too large"; } ];',
    "environment.systemPackages = with pkgs; [ hello jq tmux ];",
    'environment.variables.N = lib.mkForce "%d";',
    "services.postgresql.enable = true;",
    'networking.hosts."10.0.0.%d" = [ "a" ];',
    "imports = [ ./extra.nix ];",
    "boot.loader.timeout = %d;",
    "nixpkgs.config.allowUnfree = true;",
    "documentation.nixos.enable = false;",
    'nixpkgs.overlays = [ (final: prev: { hello = prev.hello.overrideAttrs (old: { pname = "hello%d"; }); }) ];',
    'security.acme = { acceptTerms = true; defaults.email = "a%d@example.org"; };',
    "zramSwap.enable = true;",
    'swapDevices = [ { device = "/s%d"; } ];',
]
SYSTEM = """{ lib, pkgs, ... }: {
  boot.loader.grub.enable = false;
  fileSystems."/" = { device = "none"; fsType = "tmpfs"; };
  system.stateVersion = "25.11";
%s
}
"""
EXTRA = 'let n = %d; in { lib, ... }: { options.extra.value = lib.mkOption { type = lib.types.int; default = n; }; config.environment.etc."x".text = toString n; }\n'


class System:
    output = ["--json"]

    def __init__(self, seed, folder):
        self.random = programs.random.Random(f"system {seed}")
        self.folder = folder
        self.log = []
        self.variables = {"NIX_PATH": f"nixpkgs={nixpkgs()}"}
        self.lines = {i: self.random.randint(1, 99) for i in self.random.sample(range(len(LINES)), 8)}
        self.order = list(self.lines)
        self.extra = 1
        self.write()

    def write(self):
        lines = [LINES[i].replace("%d", str(self.lines[i])) for i in self.order]
        for name, text in (
            ("configuration.nix", SYSTEM % "\n".join(f"  {line}" for line in lines)),
            ("extra.nix", EXTRA % self.extra),
        ):
            with open(f"{self.folder}/{name}", "w") as file:
                file.write(text)
        with open(f"{self.folder}/system.nix", "w") as file:
            file.write(
                '(import <nixpkgs/nixos> { system = "x86_64-linux"; configuration = ./configuration.nix; }).config.system.build.toplevel.drvPath'
            )

    def arguments(self):
        return ["system.nix"]

    def edit(self, _):
        kind = self.random.random()
        i = self.random.randrange(len(LINES))
        if kind < 0.45:
            i = self.random.choice(self.order)
            self.lines[i] = self.random.randint(1, 99)
            self.log.append(f"a new number in: {LINES[i]}")
        elif kind < 0.6:
            self.extra += 1
            self.log.append("extra.nix")
        elif kind < 0.7:
            self.random.shuffle(self.order)
            self.log.append("the order of the lines")
        elif i in self.order:
            self.order.remove(i)
            self.log.append(f"without: {LINES[i]}")
        else:
            self.lines[i] = self.random.randint(1, 99)
            self.order.insert(self.random.randrange(len(self.order) + 1), i)
            self.log.append(f"with: {LINES[i]}")
        self.write()


def nixpkgs():
    home = os.environ.get("RATTLE_HOME", os.path.expanduser("~/tmp/rattle"))
    return os.environ.get("NIXPKGS") or open(f"{home}/base/nixpkgs-path").read().strip()


def test_system(seed, binary):
    results = []
    with common.Folder() as root:
        os.mkdir(f"{root}/w")
        cache = f"{root}/cache"
        os.mkdir(cache)
        system = System(seed, f"{root}/w")
        for step in range(EDITS + 1):
            if step > 0:
                system.edit(None)
            wanted = evaluate(binary, [], system, {"XDG_CACHE_HOME": f"{root}/empty{step}"})
            label = f"{seed}, edit {step}: {system.log[-1] if step else 'the first state'}"
            if step % 10 == 1:
                results.append((f"{label}, against Nix", evaluate(common.NIX, [], system, {}), wanted))
            options = flags(NEXT if step else FIRST, cache)
            results.append((label, wanted, evaluate(binary, options, system, {"XDG_CACHE_HOME": cache})))
    return results


def show(seed):
    with common.Folder() as root:
        os.mkdir(f"{root}/w")
        project = Project(seed, f"{root}/w")
        for i, type in enumerate(project.types):
            print(f"# m{i}.nix: {type}\n{project.read(f'm{i}.nix')}")
        for step in range(EDITS):
            project.edit(f"{root}/old{step}")
            print(f"edit {step + 1}: {project.log[-1]}")
    return 0


def main(arguments):
    if arguments[0] == "show":
        return show(int(arguments[1]))
    test = test_project
    if arguments[0] == "nixos":
        test, arguments = test_system, arguments[1:]
    first, count, binary = int(arguments[0]) * 100_000, int(arguments[1]), arguments[2]
    report, values = common.Report(), 0
    seeds = range(first, first + -(-count // EDITS))
    for results in common.in_parallel(lambda seed: test(seed, binary), seeds):
        for label, wanted, found in results:
            values += wanted.code == 0
            # A helper finds this error while the program runs, so a text can come before it.
            if "error: undefined variable" in wanted.err or "error: syntax error" in wanted.err:
                continue
            report.add(common.state(wanted, found), "edits", label, wanted, found)
    return report.finish(f"{len(seeds) * EDITS} edits, {values} of all runs give a value", [NEED])


if __name__ == "__main__":
    common.main(main)
