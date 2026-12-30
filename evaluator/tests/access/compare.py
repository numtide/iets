"""compare.py NIX CORE STATES KNOWN: compares the answers of both machines. See run.sh."""
import fnmatch, json, os, re, sys

nix, core, states_file, known_file = sys.argv[1:]
SECRETS = re.compile("TOPSECRET")


def load(folder):
    with open(f"{folder}/answers.json") as file:
        answers = json.load(file)
    lines = f"{folder}/repositories.txt"
    if os.path.exists(lines):
        with open(lines) as file:
            for line in file:
                name, ran, options, end = (part.strip() for part in line.split(" | ", 3))
                answers[f"repositories/{name.replace(' ', '-')}"] = dict(code=0, out=f"{ran} | {options}", err=end, log="")
    return answers


def text(answer):
    err = re.sub(r"\x1b\[[0-9;]*m", "", answer["err"])
    err = re.sub(r"/proc/\d+/fd/pipe:\[\d+\]", "/proc/PID/fd/PIPE", err)
    err = re.sub(r" after \d+ ms: ", " after N ms: ", err)
    return answer["code"], answer["out"], err


def with_shown_name(answer):
    code, out, err = text(answer)
    return code, out, re.sub(r"(file '|added from ')/nix/store/\w{32}-source/", r"\1/work/case/in/", err)


def state(name, want, got):
    if text(want) == text(got):
        is_expected = name.split("/")[0] not in ("archives", "repositories")
        return "off" if is_expected and got["log"] != "on" else "ok"
    if text(want) == with_shown_name(got):
        return "name"
    shows = lambda answer: bool(SECRETS.search(answer["out"] + answer["err"]))
    if shows(got) and not shows(want) or got["code"] == 0 and want["code"] != 0:
        return "more"
    return "value"


wanted, given = load(nix), load(core)
with open(known_file) as file:
    known = [line.strip() for line in file if line.strip() and not line.startswith("#")]
states = {name: state(name, wanted[name], given[name]) if name in given else "missing" for name in wanted}
with open(states_file, "w") as file:
    file.writelines(f"{state} access/{name}\n" for name, state in states.items())
bad = [name for name, state in states.items() if state != "ok" and not any(fnmatch.fnmatchcase(f"{state} access/{name}", line) for line in known)]
for name in bad[:20]:
    print(f"--- {states[name]} {name}")
    for label, answers in (("nix ", wanted), ("core", given)):
        code, out, err = text(answers.get(name, dict(code=-1, out="", err="")))
        print(f"{label} {code} {out[:200]!r} {err[-300:]!r}")
counts = {state: list(states.values()).count(state) for state in sorted(set(states.values()))}
print(f"{len(states)} answers, {' '.join(f'{state} {count}' for state, count in counts.items())}. {len(bad)} are not known")
sys.exit(1 if bad or not states else 0)
