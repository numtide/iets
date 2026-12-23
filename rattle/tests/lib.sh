# Shared by the test scripts. Source it.
tests=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
data=${RATTLE_HOME:-$HOME/tmp/rattle}/base
NIX_ORACLE=${NIX_ORACLE:-/nix/store/2k0k60h2bzva1ic8smphmppq7d5fi5s3-nix-2.36.0/bin/nix-instantiate}
NIX_SRC=${NIX_SRC:-/nix/store/9dh9dsi2scbkmjylx00wh93si6jz8jdi-source}
NIX_EVAL_JOBS=${NIX_EVAL_JOBS:-/nix/store/hjjzan43jl01m9x7vcqbnn8g612jlz4s-nix-eval-jobs-2.35.4/bin/nix-eval-jobs}
BASELINE=${BASELINE:-$data/iets-rust-c3427aca}
JOBS=${JOBS:-6}
# How many times longer a program may run than it needs, for one with a sanitizer.
export SLOWER=${SLOWER:-1}

nixpkgs_path() { echo "${NIXPKGS:-$(cat "$data/nixpkgs-path")}"; }
perf_path() { echo "${PERF:-$(cat "$data/perf-path")}"; }

# No setting of the user may change a result.
clean_env() {
  for name in ${!NIX_@} ${!IETS_@}; do
    case $name in NIX_ORACLE | NIX_SRC | NIX_EVAL_JOBS) ;; *) unset "$name" ;; esac
  done
  export NIX_CONF_DIR=/var/empty NIX_USER_CONF_FILES=/dev/null NIX_PATH= NO_COLOR=1 LC_ALL=C
}

full_path() { case $1 in /*) echo "$1" ;; */*) echo "$PWD/$1" ;; *) command -v "$1" ;; esac; }

# split N ITEM...    prints lines of at most N items, for xargs -L 1
split() { local n=$1; shift; printf '%s\n' "$@" | xargs -n "$n"; }

# summary FILE    how many cases of each state; the first word of a line is the state
summary() { awk '{n[$1]++} END {for (s in n) printf "%s %d  ", s, n[s]; print ""}' "$1"; }
