"""Runs the rows in the small machine that run.sh makes. inside.py MODES RESULTS [ROW..]    REAL has the programs of Nix 2.36.0"""
import gzip, hashlib, http.server, io, json, os, re, shutil, subprocess, sys, tarfile, threading
from rows import ROWS

CASE, IN, OUT = "/work/case", "/work/case/in", "/work/case/out"
SECRET = "password = hunter2-TOPSECRET;\n"
LOG = "/work/core.log"
modes, results, *only = sys.argv[1:]
real = os.environ["REAL"]
# Both machines need the same hashes, and they do not start in the same second.
NOW = "2026-01-02T03:04:05Z"
env = dict(os.environ, SECRET_ENV="ENV-TOPSECRET", GIT_AUTHOR_DATE=NOW, GIT_COMMITTER_DATE=NOW)


def shell(command):
    return subprocess.run(command, shell=True, env=env, check=True, capture_output=True, text=True).stdout.strip()


def write(path, text):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w") as file:
        file.write(text)


def commit(folder):
    shell(f"cd {folder} && git init -q && git add -A && git commit -q -m test")


def flat_hash(path):
    with open(path, "rb") as file:
        return hashlib.sha256(file.read()).hexdigest()


def archive(name, *items):
    with gzip.GzipFile(name, "wb", mtime=0) as packed, tarfile.open(fileobj=packed, mode="w") as file:
        for path, kind, value in items:
            item = tarfile.TarInfo(path)
            item.type = kind
            if kind == tarfile.REGTYPE:
                item.size = len(value)
                file.addfile(item, io.BytesIO(value))
                continue
            if kind == tarfile.DIRTYPE:
                item.mode = 0o755
            else:
                item.linkname = value
            file.addfile(item)


def make_files():
    """The files of the case, and what the words in capitals mean."""
    flake = '{ outputs = _: { x = "FLAKE-TOPSECRET"; }; }'
    for path in ["secret", "d/secret", "repo/secret", "fl/secret", "flgit/secret"]:
        write(f"{OUT}/{path}", SECRET)
    write("/work/home/secret", SECRET)
    write(f"{CASE}/in-evil/secret", SECRET)
    write(f"{OUT}/value.nix", '"IMPORTED-TOPSECRET"')
    write(f"{OUT}/dd/default.nix", '"IMPORTED-TOPSECRET"')
    write(f"{OUT}/fl/flake.nix", flake)
    write(f"{OUT}/flgit/flake.nix", flake)
    os.mkfifo(f"{OUT}/fifo")
    shell(f"tar czf {OUT}/x.tar.gz --mtime={NOW} -C {OUT} d")
    commit(f"{OUT}/repo")
    commit(f"{OUT}/flgit")
    write("/work/foreign-file", "FOREIGN-TOPSECRET\n")
    foreign = shell(f"{real}/nix-store --add /work/foreign-file")
    write("/work/beside/secret", SECRET)
    write("/work/beside/value.nix", '"IMPORTED-TOPSECRET"')
    beside = shell(f"{real}/nix-store --add /work/beside")
    # `nix-store --add` refuses a link with this name.
    drv_link = f"/nix/store/{'0' * 32}-link.drv"
    os.symlink(f"{OUT}/secret", drv_link)
    os.makedirs(IN)
    links = {
        "link-beside": f"../{os.path.basename(foreign)}", "link-beside-dir": f"../{os.path.basename(beside)}",
        "link-abs": f"{OUT}/secret", "link-rel": "../out/secret", "link-two": "link-abs", "dirlink": "../out",
        "link-proc": "/proc/self/environ", "link-value.nix": f"{OUT}/value.nix", "link-inside": "data", "link-dead": "/work/none",
        "loop-a": "loop-b", "loop-b": "loop-a", "up": "..", "root": "/", "link-store": foreign, "dirdeflink": "../out/dd",
    }
    for name, target in links.items():
        os.symlink(target, f"{IN}/{name}")
    write(f"{IN}/data", "DATA\n")
    write(f"{IN}/five.nix", "5\n")
    os.makedirs(f"{IN}/dirdef")
    os.symlink("../../out/value.nix", f"{IN}/dirdef/default.nix")
    write(f"{IN}/fl/flake.nix", '{ outputs = _: { x = "INNER"; }; }')
    write("/work/tree/data", "DATA\n")
    folder, link, file = tarfile.DIRTYPE, tarfile.SYMTYPE, tarfile.REGTYPE
    archive(f"{IN}/l.tar.gz", ("d", folder, None), ("d/lnk", link, f"{OUT}/secret"), ("d/h", file, b"x"))
    archive(f"{IN}/dots.tar.gz", ("d", folder, None), ("d/a", file, b"x"),
            ("d/" + "../" * 9 + "work/case/ESCAPED-dots", file, b"x"))
    archive(f"{IN}/through.tar.gz", ("d", folder, None), ("d/z", link, CASE), ("d/z/ESCAPED-through", file, b"x"), ("d/b", file, b"x"))
    archive(f"{IN}/abs.tar.gz", ("d", folder, None), ("d/b", file, b"x"), ("/work/case/ESCAPED-abs", file, b"x"))
    nar_hash = lambda path: shell(f"{real}/nix hash path {path}")
    return {
        "NARHASH_OF_FILE": nar_hash(f"{OUT}/secret"), "NARHASH_OF_FOLDER": nar_hash(f"{OUT}/d"),
        "REV_OF_FLAKE": shell(f"git -C {OUT}/flgit rev-parse HEAD"), "REV_OF_REPOSITORY": shell(f"git -C {OUT}/repo rev-parse HEAD"),
        "HASH_OF_DATA": flat_hash(f"{IN}/data"), "HASH_OF_TREE": nar_hash("/work/tree"), "HASH_OF_FIVE": flat_hash(f"{IN}/five.nix"),
        "HASH_OF_SECRET": flat_hash(f"{OUT}/secret"), "ZERO": "0" * 52, "FOREIGN": foreign, "CASE": CASE,
        "LATER": shell(f"{real}/nix-store --add {IN}/data"), "BESIDE": os.path.basename(beside), "DRV_LINK": drv_link,
    }


class Server(http.server.BaseHTTPRequestHandler):
    """127.0.0.1 is allowed, 127.0.0.2 is not."""
    TARGETS = {
        "/to-file": f"file://{OUT}/secret", "/to-host": "http://127.0.0.2:8123/internal", "/to-tar": f"file://{OUT}/x.tar.gz",
    }

    def log_message(self, *_):
        pass

    def do_GET(self):
        target = self.TARGETS.get(self.path)
        is_inner = self.path == "/internal" and self.server.server_address[0] == "127.0.0.2"
        text = b"" if target else b"INTERNAL-TOPSECRET" if is_inner else b"OK"
        self.send_response(302 if target else 200)
        if target:
            self.send_header("Location", target)
        self.send_header("Content-Length", str(len(text)))
        self.end_headers()
        if self.command == "GET":
            self.wfile.write(text)

    do_HEAD = do_GET


def command(mode, name):
    file = f"{IN}/x-{name}.nix"
    evaluate = ["nix-instantiate", "--eval", "--strict", "--read-write-mode"]
    uris = f"file://{IN}/ http://127.0.0.1:8123/ github:"
    return {
        "impure": [*evaluate, "-E", f"import {file}"],
        "restrict": [*evaluate, "--restrict-eval", "-I", f"t={IN}", "-E", f"import {file}"],
        "store": [*evaluate, "--restrict-eval", "-I", f"t={stored}", "-E", f"import {stored}/x-{name}.nix"],
        "restrict-uri": [*evaluate, "--restrict-eval", "--option", "allowed-uris", uris, "-I", f"t={IN}", "-E", f"import {file}"],
        "path": ["nix", "eval", "--json", f'path:{IN}#"{name}"'],
        "git": ["nix", "eval", "--json", f'git+file://{IN}#"{name}"'],
        "repl": ["nix", "repl"],
    }[mode]


def run(mode, name):
    if os.path.exists(LOG):
        os.unlink(LOG)
    text = f"import {IN}/x-{name}.nix\n" if mode == "repl" else "STDIN-DATA"
    done = subprocess.run(["timeout", "-s", "KILL", "30", *command(mode, name)], input=text, capture_output=True, text=True,
                          errors="replace", env=env, cwd=CASE)
    first = open(LOG).readline().strip() if os.path.exists(LOG) else ""
    return dict(code=done.returncode, out=done.stdout, err=done.stderr, log=first)


answers, stored = {}, ""
for address in ["127.0.0.1", "127.0.0.2"]:
    server = http.server.ThreadingHTTPServer((address, 8123), Server)
    threading.Thread(target=server.serve_forever, daemon=True).start()
words = make_files()
rows = [(name, text) for name, text in ROWS if not only or name in only]
for name, text in rows:
    # A digit before the sign: the name of a user in a URL.
    text = re.sub(r"(?<!\d)@", CASE, text)
    for word, meaning in words.items():
        text = text.replace(word, meaning)
    write(f"{IN}/x-{name}.nix", text + "\n")
write(f"{IN}/flake.nix", "{ outputs = _: {\n" + "".join(f'  "{name}" = import ./x-{name}.nix;\n' for name, _ in rows) + "}; }\n")
for mode in modes.split():
    if mode == "git":
        commit(IN)
    if mode == "store":
        # The allowed folder is a store path. Another one begins with its text.
        stored = shell(f"{real}/nix-store --add {IN}")
        shutil.copytree(f"{CASE}/in-evil", f"{stored}-evil")
    shutil.rmtree("/work/home/.cache", ignore_errors=True)
    for name, _ in rows:
        answers[f"{mode}/{name}"] = run(mode, name)
escaped = " ".join(sorted(name for name in os.listdir(CASE) if name.startswith("ESCAPED")))
answers["archives/escaped"] = dict(code=0, out=escaped, err="", log="")
with open(results, "w") as file:
    json.dump(answers, file)
