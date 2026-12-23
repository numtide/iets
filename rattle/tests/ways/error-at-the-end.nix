# --json --strict | an error after the evaluation of a system
# fails
builtins.seq (import ../../../bench/workloads/nixos-server.nix) (throw "at the end")
