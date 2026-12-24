#!/usr/bin/env nu
# Usage: bench/run.nu [workload...]   (default: nixos-server nixos-plasma)
# Compares nix-instantiate, Lix, fix, Brix, and iets with hyperfine; fix and iets
# run at 1 and 4 workers.
# COLD=1 drops the page cache before each run (needs root); results get a
# -cold suffix. LIX is the path to Lix's nix-instantiate; Lix is skipped when
# it is unset, and fix and Brix when their binary is absent (FIX, BRIX). Every
# eval cache is off: iets --no-cache, fix --no-compile-cache, brix
# --no-compiled-inputs; Nix and Lix have none.
# Each run writes the tool versions and the machine to bench/results/env.txt;
# set IETS_COMMIT, FIX_COMMIT and BRIX_COMMIT to record the commits the binaries
# came from.
use ../scripts/lib.nu [require-real-nix]

def ver [cmd: string]: nothing -> string {
  try { ^$cmd --version | lines | first } catch { "not found" }
}

def write-pins [np: string, iets: string, fix: string, brix: string] {
  let rev = ([$np .git-revision] | path join)
  let v = ([$np .version] | path join)
  [
    $"date: (date now | date to-timezone UTC | format date '%Y-%m-%dT%H:%M:%SZ')"
    $"host: (sys host | get hostname), (sys cpu | length) cores, (sys cpu | first | get brand), kernel (sys host | get kernel_version)"
    $"nix: (ver nix-instantiate)"
    $"lix: (if ($env.LIX? | is-empty) { 'not run' } else { ver $env.LIX })"
    $"fix: (if ($fix | path exists) { $'(ver $fix), ($env.FIX_COMMIT? | default "commit unknown")' } else { 'not run' })"
    $"brix: (if ($brix | path exists) { $'(ver $brix), ($env.BRIX_COMMIT? | default "commit unknown")' } else { 'not run' })"
    $"iets: ($env.IETS_COMMIT? | default 'commit unknown'), sha256 (open --raw $iets | hash sha256 | str substring 0..15)"
    $"nixpkgs: (if ($v | path exists) { open --raw $v | str trim } else { '' }) (if ($rev | path exists) { open --raw $rev | str trim } else { $np })"
    $"hyperfine: (ver hyperfine)"
    $"load: (open --raw /proc/loadavg | str trim)"
  ] | str join "\n" | save -f bench/results/env.txt
}

def main [...workloads: string] {
  require-real-nix nix-instantiate
  cd ($env.FILE_PWD | path join "..")
  let np = ($env.NIXPKGS? | default "/nix/store/ah3pxz4xa52hd6vhbx17vcsci0b8bmbr-source" | path expand)
  let fix = ($env.FIX? | default $"($env.HOME)/tmp/fix-result/bin/fix")
  let brix = ($env.BRIX? | default $"($env.HOME)/tmp/brix-result/bin/brix")
  let iets = ($env.IETS? | default "./target/release/iets")
  let cold = ($env.COLD? | default "" | is-not-empty)
  mkdir bench/results
  let ws = if ($workloads | is-empty) { [nixos-server nixos-plasma] } else { $workloads }
  if not ($fix | path exists) { print -e $"fix: ($fix) not found, skipped" }
  if not ($brix | path exists) { print -e $"brix: ($brix) not found, skipped" }
  # brix evaluates in pure mode only, where <nixpkgs> does not resolve: it gets
  # a copy of each workload with the path written in.
  let pure = (mktemp -d)
  write-pins $np $iets $fix $brix
  for w in $ws {
    let f = $"($env.PWD)/bench/workloads/($w).nix"
    let out = $"bench/results/($w)(if $cold { '-cold' } else { '' })"
    let prepare = if $cold { [--prepare "sh -c 'sync; echo 3 > /proc/sys/vm/drop_caches'"] } else { [] }
    let lixcmd = if ($env.LIX? | is-empty) { [] } else { [-n lix $"($env.LIX) --eval --strict --option pure-eval false -I nixpkgs=($np) ($f)"] }
    let fixcmd = if ($fix | path exists) { [1 4] | each {|n| [-n $"fix w($n)" $"($fix) eval --strict --no-progress --no-compile-cache --workers ($n) --option pure-eval false -I nixpkgs=($np) ($f)"] } | flatten } else { [] }
    let brixcmd = if ($brix | path exists) {
      open --raw $f | str replace -a "<nixpkgs>" $np | save -f $"($pure)/($w).nix"
      [-n brix $"($brix) eval --no-compiled-inputs -I nixpkgs=($np) --file ($pure)/($w).nix"]
    } else { [] }
    (^hyperfine --shell=none --warmup 1 --runs ($env.RUNS? | default "5") ...$prepare
      --export-markdown $"($out).md" --export-json $"($out).json"
      -n nix $"nix-instantiate --eval --strict --option pure-eval false -I nixpkgs=($np) ($f)"
      ...$lixcmd
      ...$fixcmd
      ...$brixcmd
      -n "iets w1" $"($iets) eval --impure --strict --no-cache --workers 1 -I nixpkgs=($np) ($f)"
      -n "iets w4" $"($iets) eval --impure --strict --no-cache --workers 4 -I nixpkgs=($np) ($f)")
  }
}
