# Builds for the import-from-derivation workloads. `nonce` makes every run
# cold. `bash` and `coreutils` are store paths that are already there, so a
# build costs the sandbox and its `sleep`, and nothing is fetched.
{ nonce, bash, coreutils, sleep }:
rec {
  mk = mkFor sleep;
  mkFor = sleep: name: script: derivation {
    inherit name nonce;
    system = builtins.currentSystem;
    builder = "${builtins.storePath bash}/bin/bash";
    PATH = "${builtins.storePath coreutils}/bin";
    args = [ "-c" "sleep ${sleep}; ${script}; :" ];
    preferLocalBuild = true;
    allowSubstitutes = false;
  };
  # an import whose value is `v`
  ifd = name: v: import (mk name "echo '${toString v}' > $out");
}
