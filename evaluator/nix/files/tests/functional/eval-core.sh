#!/usr/bin/env bash

# A Nix with an evaluator core must behave like the same Nix without it.

source common.sh

TODO_NixOS

export _NIX_EVAL_CORE_LOG=${_NIX_EVAL_CORE_LOG:-$TEST_ROOT/core.log}
cd "$TEST_ROOT"

cat > values.nix <<'EOF'
builtins.trace "same" (builtins.trace "same" (builtins.warn "careful" rec {
  list = [ 1 "two" { three = 3.5; } null ];
  f = { a, b ? 2 }: a + b;
  thrown = throw "bad";
  missing = { }.nothing;
  assertion = assert false; 1;
  lazy = builtins.trace "late" 5;
  same = list == list && list == [ 1 "two" { three = 3.5; } null ];
}))
EOF
cat > user.nix <<'EOF'
let v = import ./values.nix; in {
  call = v.f { a = 1; };
  wrong = v.f { c = 1; };
  caught = (builtins.tryEval v.thrown).success;
  inherit (v) lazy same;
}
EOF

nix eval -f values.nix list
grepQuiet '^on$' "$_NIX_EVAL_CORE_LOG" || skipTest "This Nix has no evaluator core"

# compare COMMAND...: the same output, messages and status with and without the core
compare() {
    local status=0 expected=0
    NIX_EVAL_CORE=off "$@" > out.exp 2> err.exp || expected=$?
    "$@" > out 2> err || status=$?
    diff -u out.exp out
    diff -u err.exp err
    [[ $status == "$expected" ]] || fail "status $status in place of $expected: $*"
}

for attr in list f thrown missing assertion lazy same nothing; do
    compare nix eval -f values.nix "$attr"
    compare nix eval --show-trace --json -f values.nix "$attr"
    compare nix-instantiate --eval --xml -E "(import ./values.nix).$attr"
done
compare nix-instantiate --eval -E 'import ./values.nix'

compareUser() {
    local attr
    for attr in call wrong caught lazy; do
        compare nix eval --log-format internal-json -f user.nix "$attr"
    done
    compare nix-instantiate --eval --strict -E '(import ./user.nix).same'
}

compareUser

# A value from a variable that nobody knows is no value.
_NIX_EVAL_CORE_MODE=nonsense compareUser
_NIX_EVAL_CORE_MODE="off 999" compareUser

# Values and errors that go through both evaluators more than once.
cat > both.nix <<'EOF'
rec {
  same = a: b: a == b;
  list = [ same ];
  call = f: f 1;
  bad = x: throw "bad";
}
EOF
for expr in \
    'both.same [ both.same ] both.list' \
    'both.same both.list both.list' \
    'both.call (x: both.bad x)' \
    'both.call ({ a }: a)' \
    'both.call (x: { y = x; }.z)' \
    'builtins.map (both.call (x: both.bad)) [ 1 ]'
do
    compare nix-instantiate --eval --strict --show-trace -E "let both = import ./both.nix; in $expr"
done

# The repl reads a file again, and keeps the old values.
cat > session.sh <<'EOF'
echo '{ v = 1; f = x: { inherit x; }; }' > changing.nix
{
    printf '%s\n' ':l ./changing.nix' 'old = f 5' 'v'
    sleep 1
    echo '{ v = 2; }' > changing.nix
    printf '%s\n' ':r' 'v' 'old.x' ':te' '(import ./values.nix).thrown'
} | nix repl
EOF
compare bash session.sh

# The derivations of the core are in the store when Nix needs them.
clearStore
cat > drv.nix <<EOF
import $config_nix // rec {
  text = builtins.toFile "text" "x";
  first = (import $config_nix).mkDerivation { name = "first"; buildCommand = "echo \${text} > \$out"; };
  second = (import $config_nix).mkDerivation { name = "second"; buildCommand = "cat \${first} > \$out"; };
  read = builtins.readFile second;
  numbers = builtins.genList (i: i) 300;
  many = map (i: derivation { name = "many-\${toString i}"; system = "x"; builder = "/b"; inherit first; own = builtins.toFile "own" (toString i); }) numbers;
}
EOF
compare nix eval --read-only --impure --raw -f drv.nix second.drvPath
[[ ! -e $(cat out) ]]
clearStore
[[ $(nix eval --impure --raw -f drv.nix read) == "$(NIX_EVAL_CORE=off nix eval --impure --raw -f drv.nix read)" ]]
clearStore
[[ $(cat "$(nix-build -E 'import ./drv.nix' -A second)") == "$(nix eval --impure --raw -f drv.nix text)" ]]

# Many derivations go to the store together.
clearStore
nix-instantiate drv.nix -A many 2> /dev/null | sort > many
[[ $(wc -l < many) == 300 ]]
xargs nix-store --query --requisites < many | sort -u > requisites
nix-store --verify --check-contents
clearStore
NIX_EVAL_CORE=off nix-instantiate drv.nix -A many 2> /dev/null | sort > many.exp
xargs nix-store --query --requisites < many.exp | sort -u > requisites.exp
diff -u many.exp many
diff -u requisites.exp requisites

sameStore() {
    diff -u many.exp many
    xargs nix-store --query --requisites < many | sort -u > requisites
    diff -u requisites.exp requisites
    nix-store --verify --check-contents
}

# Processes that write the same derivations at the same time. Nix itself can fail if two of them make the store:
# one reads the number of its schema before the other one has written it.
clearStore
nix-store --init
pids=()
for i in 1 2 3 4; do
    (nix-instantiate drv.nix -A many 2> /dev/null | sort > "many.$i") & pids+=($!)
done
for pid in "${pids[@]}"; do wait "$pid"; done
for i in 1 2 3 4; do
    cp "many.$i" many
    sameStore
done

# A process that dies leaves a good store.
clearStore
for i in 0.05 0.1 0.15 0.2 0.3 0.4; do
    timeout -s KILL "$i" nix-instantiate drv.nix -A many &> /dev/null || true
    nix-store --verify --check-contents
done
nix-instantiate drv.nix -A many 2> /dev/null | sort > many
sameStore

if [[ -z ${NIX_REMOTE-} ]]; then
    clearStore
    startDaemon
    nix-instantiate drv.nix -A many 2> /dev/null | sort > many
    killDaemon
    sameStore
fi

# The locks for many of them do not need more files than there can be.
clearStore
(ulimit -n 128; nix-instantiate drv.nix -A many 2> /dev/null | sort > many)
diff -u many.exp many

# A store that cannot be written gives the error of Nix.
if [[ $(id -u) != 0 && -z ${NIX_REMOTE-} ]]; then
    clearStore
    chmod a-w "$NIX_STORE_DIR"
    compare nix-instantiate drv.nix -A second
    compare nix-instantiate drv.nix -A many
    compare nix-instantiate -E '{ inherit (import ./drv.nix) second; ok = 1; }' -A second
    chmod u+w "$NIX_STORE_DIR"
fi

# An object that the store cannot take is an error only for the values that need it.
clearStore
mkdir -p tree/sub
echo "text" > tree/file
echo '{ sum = 1 + 1; big = "${./tree}"; }' > lost.nix
echo '40 + 2' > other.nix
cat > session.sh <<'EOF'
printf '%s\n' '(import ./lost.nix).sum' '(import ./lost.nix).big' 'import ./other.nix' ':r' '(import ./lost.nix).sum' 'import ./other.nix' |
    nix repl --store dummy://
EOF
compare bash session.sh
grepQuiet "error:" err

# The list of the store has what the same evaluation made.
cat > listed.nix <<'EOF'
let new = builtins.path { path = ./tree; name = "listed-${builtins.getEnv "NAME"}"; };
in builtins.seq new ((builtins.readDir builtins.storeDir) ? ${builtins.unsafeDiscardStringContext (baseNameOf new)})
EOF
[[ $(NAME=1 nix-instantiate --eval --read-write-mode -E 'import ./listed.nix') == true ]]
[[ $(NAME=2 NIX_EVAL_CORE=off nix-instantiate --eval --read-write-mode -E 'import ./listed.nix') == true ]]

# The places after an empty file.
: > empty.nix
printf '# line 1\n{ bad =\n  throw "x"; }\n' > bad.nix
cat > session.sh <<'EOF'
printf '%s\n' 'import ./empty.nix' '(import ./bad.nix).bad' | nix repl
EOF
compare bash session.sh
grepQuiet "bad.nix:3" err

# The core needs the order of one thread here, so the program begins again.
cat > order.nix <<'EOF'
let
  inherit (builtins) deepSeq genList foldl' trace;
  busy = k: foldl' (a: i: a + i) k (genList (i: i) 100000);
  warm = deepSeq (genList busy 100) 0;
  set = i: { "b${toString i}" = trace "b" 1; "a${toString i}" = trace "a" 2; };
in deepSeq warm (deepSeq (genList busy 40) (deepSeq (map set (genList (i: i) 20)) 1))
EOF
TMPDIR=/nonexistent compare nix eval -f order.nix
compare nix eval -f order.nix

# So a program that the evaluation starts would run two times.
cat > exec.nix <<'EOF'
let ran = builtins.exec [ "bash" "-c" "echo ran >> $TEST_ROOT/ran; echo 1" ]; in builtins.seq ran (ran + import ./order.nix)
EOF
nix-instantiate --eval --option allow-unsafe-native-code-during-evaluation true -E 'import ./exec.nix'
[[ $(cat ran) == ran ]]

# In restricted mode, the core itself reads a store path that is allowed. Nothing in it leads out of it.
if [[ -z ${NIX_REMOTE-} ]]; then
    clearStore
    mkdir -p outer inner/sub late
    echo "a secret in the store" > outer/secret
    echo "a secret elsewhere" > hidden
    outer=$(nix-store --add outer)
    echo "good" > inner/sub/file
    echo "1 + 1" > inner/default.nix
    ln -s sub/file inner/here
    ln -s sub/../sub inner/folder
    ln -s "$TEST_ROOT/hidden" inner/abs
    ln -s "$(realpath --relative-to="$NIX_STORE_DIR/x" "$TEST_ROOT")" inner/rel
    ln -s "$outer" inner/other
    ln -s "../$(basename "$outer")/secret" inner/beside
    ln -s .. inner/up
    ln -s loop inner/loop
    ln -s nowhere inner/none
    inner=$(nix-store --add inner)
    # The text of the allowed path is the start of this one.
    cp -r outer "$inner-more"
    echo "allowed later" > late/file
    late=$(nix-store --add late)
    cat > allowed.nix <<EOF
{ op, file }:
let
  path = "$inner/\${file}";
  ops = {
    inherit (builtins) pathExists readDir readFile readFileType import;
    hash = builtins.hashFile "sha256";
    copy = path: builtins.path { inherit path; name = "copy"; };
  };
in ops.\${op} path
EOF
    cat > later.nix <<EOF
let before = builtins.pathExists "$late/file";
in builtins.seq before (builtins.seq "\${<late>}" [ before (builtins.pathExists "$late/file") (builtins.readFile "$late/file") (builtins.pathExists "$outer/secret") ])
EOF
    restricted() {
        compare nix-instantiate --eval --strict --read-write-mode --restrict-eval -I "$inner" -I code="$TEST_ROOT/allowed.nix" -I "$TEST_ROOT/later.nix" -I late="$TEST_ROOT/late" -E "$1"
    }
    for file in . default.nix sub/file sub/none sub/file/none here folder/file abs rel/hidden other other/secret beside up \
        "up/$(basename "$outer")/secret" "sub/../../$(basename "$outer")/secret" "../$(basename "$inner")-more/secret" \
        "../$(basename "$inner")/here" ../../hidden loop none; do
        for op in pathExists readDir readFile readFileType import hash copy; do
            restricted "import <code> { op = \"$op\"; file = \"$file\"; }"
            grepInverse secret out
        done
    done
    for threads in 1 8; do
        _NIX_EVAL_CORE_THREADS=$threads restricted "import $TEST_ROOT/later.nix"
        grepQuiet 'false true "allowed later\\n" false' out
    done
    chmod -R u+w "$inner-more"
    rm -r "$inner-more"
fi

# Texts and places of errors and warnings
mkdir -p copied
echo "text" > copied/file
echo '{ read = builtins.readFile "${./copied}/none"; import = import "${./copied}"; list = builtins.readDir "${./copied}/file"; }' > copy.nix
for attr in read import list; do
    compare nix eval --impure --expr "(import ./copy.nix).$attr"
done
echo '{ json = builtins.fromJSON "tru"; hash = derivation { name = "x"; system = "s"; builder = "/b"; outputHash = "zz"; outputHashAlgo = "sha256"; }; }' > colors.nix
for attr in json hash; do
    compare nix eval --log-format internal-json --impure --expr "(import ./colors.nix).$attr"
done
cat > graph.nix <<'EOF'
(derivation {
  name = "graph"; system = "s"; builder = "/b"; __structuredAttrs = true;
  exportReferencesGraph = [ "x" (builtins.toFile "in" "x") ]; allowedReferences = [ ];
}).drvPath
EOF
clearStore
NIX_EVAL_CORE=off nix-instantiate --eval --read-write-mode -E 'import ./graph.nix' 2> err.exp
clearStore
nix-instantiate --eval --read-write-mode -E 'import ./graph.nix' 2> err
diff -u err.exp err

# Nix asks the store about an object that it imports. Without a daemon, that is the error.
clearStore
mkdir -p root && echo '{ a = 1; }' > root/default.nix
echo "(import $(nix-store --add ./root)).a" > uses-store.nix
compare nix-instantiate --eval -E 'import ./uses-store.nix'
NIX_REMOTE=unix://$TEST_ROOT/nowhere compare nix-instantiate --eval -E 'import ./uses-store.nix'
grepQuiet "cannot connect to socket" err

# The cache of fetchers has no entry for a source without a fingerprint, so nobody needs its file.
rm -rf "$TEST_HOME/.cache"
for i in 1 2; do
    nix-instantiate --eval --read-write-mode -E '(import ./lost.nix).big'
    nix-instantiate --eval -E '(import ./lost.nix).big'
done
[[ ! -e $TEST_HOME/.cache/nix/fetcher-cache-v4.sqlite ]]

# A large source has its messages each time, also if it is in the store already.
for i in 1 2; do
    compare nix eval --impure --option warn-large-path-threshold 1 --expr '(import ./lost.nix).big'
    grepQuiet "copied large path" err
    compare nix-instantiate --eval --read-write-mode --option warn-large-path-threshold 1 -E '(import ./lost.nix).big'
    compare nix eval --read-only --impure --option warn-large-path-threshold 1 --expr '(import ./lost.nix).big'
done

# A value that fails again starts with the lines that Nix gave to its error the first time.
cat > again.nix <<'EOF'
let f = throw "f"; g = builtins.readFile ./none; in {
  a.q = "${f}"; b = f; c = [ f ]; d = builtins.trace "d" (throw "e"); e = "${g}"; f = g; call = fn: 1 + fn 1;
}
EOF
for trace in --show-trace --no-show-trace; do
    for lines in \
        "'builtins.deepSeq v.a 1' v.b 'builtins.deepSeq v.c 1' 'builtins.deepSeq v.c 1' v.b v.a.q v.d v.d" \
        "'v.call (x: v.a.q)' v.b v.a.q 'v.call (x: v.b)'" \
        "'v.call (x: v.call (y: v.e))' v.f v.e 'v.call (x: v.f)'"
    do
        echo "printf '%s\n' 'v = import ./again.nix' $lines | nix repl $trace" > session.sh
        compare bash session.sh
    done
done
compare nix-instantiate --eval --strict --show-trace -E 'let v = import ./again.nix; in [ (builtins.tryEval v.d).success v.d ]'
mkdir again
cat > again/flake.nix <<EOF
{
  outputs = { self }: let set.a = builtins.trace "t" (throw "e"); in {
    legacyPackages.$system = set // { recurseForDerivations = true; };
    packages.$system = set;
  };
}
EOF
for threads in 1 8; do
    _NIX_EVAL_CORE_THREADS=$threads compare nix flake show --legacy --no-eval-cache "path:$TEST_ROOT/again"
done

# A function of the command line in an endless recursion
echo 'f: let x = f x; in x' > fix.nix
compare nix-instantiate --eval -E 'import ./fix.nix (self: self + 1)'

# The source of a flake is not in the store before somebody asks for it.
if [[ -n $(type -p git) ]]; then
    clearStore
    createGitRepo repo ""
    cat > repo/flake.nix <<'EOF'
{ outputs = { self }: { own = builtins.appendContext "x" (builtins.getContext "${self}"); }; }
EOF
    git -C repo add flake.nix
    compare nix eval --no-eval-cache "git+file://$TEST_ROOT/repo#own"
fi
