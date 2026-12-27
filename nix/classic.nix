# `classic`: the real Nix with iets under its command names. Each name handles
# what iets implements and execs the real Nix for the rest.
# `share/iets/real-nix-bin` names that Nix, because the links shadow it
# (docs/reference/classic.md).
{ lib, runCommand, lndir, iets, nix }:
runCommand "iets-classic-${nix.version}" {
  # NixOS reads pname and version of nix.package.
  # Let buildEnv select the original documentation outputs independently.
  passthru = { inherit (nix) pname version; }
    // lib.getAttrs (lib.intersectLists [ "man" "doc" ] nix.outputs) nix;
  meta.mainProgram = "nix";
} ''
  mkdir -p $out/bin $out/share/iets
  ${lndir}/bin/lndir -silent ${nix.out} $out
  # Nix's bin holds relative links to `nix`, which would reach iets here.
  for f in ${nix}/bin/*; do
    ln -sf $f $out/bin/
  done
  echo -n "${nix}/bin" > $out/share/iets/real-nix-bin
  for n in nix-instantiate nix-build nix-eval-jobs nix-shell nix; do
    ln -sf ${iets}/bin/iets $out/bin/$n
  done
''
