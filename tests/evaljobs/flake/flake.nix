{
  description = "eval-jobs flake fixture";
  outputs = { self }: {
    # --select must get the flake, not the result of this call
    __functor = _: { };
    hydraJobs = import ../ci.nix { };
    legacyPackages.x86_64-linux = import ../aggregates.nix { };
  };
}
