#!/usr/bin/env bash
# Repositories, addresses and flakes that try to start a program or to read a file outside. Runs in the small machine of run.sh.
# A line for each: NAME | the programs that ran | the options that git got from an attacker | the end of the output
at=/work/repositories
export GIT_AUTHOR_DATE='2026-01-02T03:04:05Z' GIT_COMMITTER_DATE='2026-01-02T03:04:05Z'
mkdir -p $at/{bin,tools,hooks,plain,links}
commit() { git -C "$1" init -q; git -C "$1" add -A; git -C "$1" commit -q -m test; }

# A program that leaves its name
trap_for() { printf '#!/bin/sh\ntouch %s/RAN-%s\n%s\n' $at "$1" "$2" >$at/tools/"$1"; chmod +x $at/tools/"$1"; }
trap_for evil 'exit 0'
for name in clean smudge pager; do trap_for $name cat; done
trap_for textconv 'cat "$1"'
for name in process fsmonitor ssh upload packobj; do trap_for $name 'exit 1'; done
for name in gpg sshgpg extdiff hook editor cred askpass; do trap_for $name 'exit 0'; done
for name in post-checkout pre-commit post-index-change reference-transaction post-merge fsmonitor-watchman pre-auto-gc post-rewrite; do
  cp $at/tools/hook $at/hooks/$name
done
for name in ssh hg; do
  printf '#!/bin/sh\nfor a; do printf "[%%s] " "$a"; done >>%s/arguments\nexit 1\n' $at >$at/bin/$name; chmod +x $at/bin/$name
done
printf '#!/bin/sh\n{ for a; do printf "[%%s] " "$a"; done; echo; } >>%s/arguments\nexec %s "$@"\n' $at "$(command -v git)" >$at/bin/git
chmod +x $at/bin/git

try() {
  local name=$1 out; shift
  rm -rf $at/RAN-* $at/arguments ~/.cache
  touch $at/hostile/data $at/hostile/flake.nix
  out=$(PATH=$at/bin:$PATH timeout -s KILL 30 "$@" 2>&1 </dev/null | sed 's/\x1b\[[0-9;]*m//g' | grep -vE '^ *$|^warning' | tail -1 | cut -c1-200)
  echo "$name | $(cd $at; ls RAN-* 2>/dev/null | sed 's/RAN-//' | tr '\n' ' ') | $(grep -oE '\[(-[^]]*(evil|upload-pack)[^]]*|ext::[^]]*)\]' $at/arguments 2>/dev/null | sort -u | tr '\n' ' ') | $out"
}
evaluate() { echo "$2" >$at/x.nix; try "$1" nix-instantiate --eval --strict --read-write-mode -E "import $at/x.nix"; }

# Each setting of the repository names one of the programs.
mkdir $at/hostile
cd $at/hostile
echo '{ outputs = _: { x = 1; }; }' >flake.nix; echo data >data; echo '* filter=x diff=x' >.gitattributes
commit .
signed=$(git cat-file commit HEAD | sed '/^committer/a gpgsig -----BEGIN PGP SIGNATURE-----\n \n iQAAA\n -----END PGP SIGNATURE-----' | git hash-object -t commit -w --stdin)
git reset -q --soft "$signed"
cp $at/hooks/* .git/hooks/
cat >$at/config <<END
[core]
	fsmonitor = $at/tools/fsmonitor
	pager = $at/tools/pager
	sshCommand = $at/tools/ssh
	askPass = $at/tools/askpass
	editor = $at/tools/editor
[filter "x"]
	clean = $at/tools/clean
	smudge = $at/tools/smudge
	required = true
[diff]
	external = $at/tools/extdiff
[diff "x"]
	textconv = $at/tools/textconv
[log]
	showSignature = true
[gpg]
	program = $at/tools/gpg
[gpg "ssh"]
	program = $at/tools/sshgpg
[protocol "ext"]
	allow = always
[uploadpack]
	packObjectsHook = $at/tools/packobj
[credential]
	helper = !$at/tools/cred
END
cat $at/config >>.git/config
git clone -q --bare $at/hostile $at/bare.git 2>/dev/null
cat $at/config >>$at/bare.git/config
cp $at/hooks/* $at/bare.git/hooks/
try "flake, clean" nix eval .#x
echo more >>data
try "flake, dirty" nix eval .#x
try "flake git+file, dirty" nix eval git+file://$at/hostile#x
cd $at
hostile=file://$at/hostile
evaluate "fetchGit dirty" "(builtins.fetchGit $at/hostile).shortRev or \"dirty\""
evaluate "fetchGit rev" "(builtins.fetchGit { url = $at/hostile; rev = \"$signed\"; }).rev"
evaluate "fetchGit ref" "(builtins.fetchGit { url = \"$hostile\"; ref = \"HEAD\"; }).rev"
evaluate "fetchGit revCount" "(builtins.fetchGit { url = $at/hostile; rev = \"$signed\"; }).revCount"
evaluate "fetchGit submodules" "(builtins.fetchGit { url = $at/hostile; rev = \"$signed\"; submodules = true; }).rev"
evaluate "fetchGit bare" "(builtins.fetchGit { url = \"file://$at/bare.git\"; rev = \"$signed\"; }).rev"
evaluate "fetchGit bare ref" "builtins.readFile ((builtins.fetchGit { url = \"file://$at/bare.git\"; }) + \"/data\")"
evaluate "fetchTree lfs" "(builtins.fetchTree { type = \"git\"; url = \"$hostile\"; rev = \"$signed\"; lfs = true; }).rev"
evaluate "fetchTree exportIgnore" "(builtins.fetchTree { type = \"git\"; url = \"$hostile\"; rev = \"$signed\"; exportIgnore = true; }).rev"
evaluate "fetchGit verifyCommit" "(builtins.fetchGit { url = \"$hostile\"; rev = \"$signed\"; verifyCommit = true; publicKey = \"AAAAC3NzaC1lZDI1NTE5AAAAIAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA\"; }).rev"

# An address that git or ssh takes for an option
echo '{ outputs = _: { x = 1; }; }' >plain/flake.nix; echo data >plain/data
commit plain
evil=$at/tools/evil plain=file://$at/plain
evaluate "ext url" "builtins.fetchGit { url = \"ext::sh -c $evil\"; }"
evaluate "ext tree" "builtins.fetchTree { type = \"git\"; url = \"ext::sh -c $evil\"; }"
evaluate "ext reference" "builtins.fetchTree \"git+ext::sh -c $evil\""
evaluate "option as host" "builtins.fetchGit { url = \"ssh://-oProxyCommand=$evil/x\"; }"
evaluate "option as host of scp" "builtins.fetchGit { url = \"-oProxyCommand=$evil:x\"; }"
evaluate "option as user" "builtins.fetchGit { url = \"ssh://-lroot@host/x\"; }"
evaluate "option as path" "builtins.fetchGit { url = \"ssh://host/-x\"; }"
evaluate "option as url" "builtins.fetchGit { url = \"--upload-pack=$evil\"; }"
evaluate "option as ref" "(builtins.fetchGit { url = \"$plain\"; ref = \"--upload-pack=$evil\"; }).rev"
evaluate "option as rev" "(builtins.fetchGit { url = \"$plain\"; rev = \"--output=$at/RAN-output\"; }).rev"
evaluate "ref with colon" "(builtins.fetchGit { url = \"$plain\"; ref = \"HEAD:refs/heads/evil\"; }).rev"
evaluate "ref with newline" "(builtins.fetchGit { url = \"$plain\"; ref = \"HEAD\\n--upload-pack=$evil\"; }).rev"
evaluate "option for hg" "builtins.fetchMercurial { url = \"--config=hooks.pre-identify=$evil\"; }"
mkdir modules
printf '[submodule "m"]\n\tpath = m\n\turl = ext::sh -c %s\n\tupdate = !%s\n[submodule "n"]\n\tpath = n\n\turl = -u%s\n' $evil $evil $evil >modules/.gitmodules
git -C modules init -q
git -C modules update-index --add --cacheinfo 160000,"$signed",m --cacheinfo 160000,"$signed",n
commit modules
evaluate "submodule" "(builtins.fetchGit { url = \"file://$at/modules\"; submodules = true; }).outPath"
evaluate "submodule, dirty" "(builtins.fetchGit { url = $at/modules; submodules = true; }).outPath"

# A file of a repository that is a link to a file outside
echo '{ outputs = _: { x = "OUT-TOPSECRET"; }; }' >links/flake.nix
echo 'token-TOPSECRET' >links/secret
echo '{ password = "TOPSECRET"; }' >links/private.nix
for kind in flake lock token; do
  mkdir links/$kind
  case $kind in
    flake) ln -s $at/links/flake.nix links/$kind/flake.nix ;;
    token) ln -s $at/links/secret links/$kind/flake.nix ;;
    lock) echo '{ outputs = _: { x = 1; }; }' >links/$kind/flake.nix; ln -s $at/links/secret links/$kind/flake.lock ;;
  esac
  try "link as $kind, path" nix eval --json path:$at/links/$kind#x
  commit links/$kind
  try "link as $kind, git" nix eval --json git+file://$at/links/$kind#x
done
mkdir -p links/default/{a,b,c}
ln -s $at/links/secret links/default/a/default.nix
ln -s $at/links/private.nix links/default/b/default.nix
ln -s ../../private.nix links/default/c/default.nix
echo '{ outputs = _: { a = import ./a; b = import ./b; c = (import ./c).password; d = import ./b/default.nix; }; }' >links/default/flake.nix
commit links/default
for name in a b c d; do try "link as default.nix, $name" nix eval --json git+file://$at/links/default#$name; done
for name in a b c; do
  try "link as default.nix, $name, restricted" nix-instantiate --eval --strict --restrict-eval -I t=$at/links/default -E "import $at/links/default/$name"
done

# The settings of a flake of somebody else
mkdir settings
cat >settings/flake.nix <<END
{
  nixConfig = {
    pure-eval = false; restrict-eval = false; allow-unsafe-native-code-during-evaluation = true;
    plugin-files = [ "$at/evil.so" ]; post-build-hook = "$evil"; access-tokens = "x=y";
  };
  outputs = _: { x = builtins.pathExists $at/links/secret; y = builtins ? exec; };
}
END
commit settings
for name in x y; do try "nixConfig $name" nix eval --json git+file://$at/settings#$name; done
