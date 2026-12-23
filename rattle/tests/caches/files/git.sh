# A repository `r` with the names a, a.txt, sub/.. and other/..
export GIT_AUTHOR_DATE='2024-01-01T00:00:00Z' GIT_COMMITTER_DATE='2024-01-01T00:00:00Z' GIT_CONFIG_NOSYSTEM=1
git init -q -b main r
mkdir -p r/sub/deep r/other/sub
for name in a a.txt sub/a sub/b.txt sub/deep/a other/sub/a other/b.txt; do echo "$name" >"r/$name"; done

# commit [RULE..]    with these lines in .gitattributes
commit() {
  [ $# = 0 ] || printf '%s\n' "$@" >r/.gitattributes
  git -C r add -A
  git -C r -c user.name=t -c user.email=t@example.org commit -q -m "x

Assisted-by: Claude Code (claude-opus-5-6)"
}

# shown [REVISION]   the files that fetchGit gives, of the work tree or of a commit
shown() {
  local url=${URL:-$PWD/r} rev=
  [ $# = 0 ] || rev="rev = \"$(git -C r rev-parse "$1")\";"
  nix --eval -E "import $files/list.nix (builtins.fetchGit { url = \"$url\"; $rev })"
}

# nix_copy URL       a copy of `r` where Nix keeps the one for the URL
nix_copy() {
  local name
  name=$(nix --eval --raw -E "builtins.convertHash { hash = builtins.hashString \"sha256\" \"$1\"; hashAlgo = \"sha256\"; toHashFormat = \"nix32\"; }")
  mkdir -p "$XDG_CACHE_HOME/nix/gitv3"
  git clone -q --bare r "$XDG_CACHE_HOME/nix/gitv3/$name"
}
