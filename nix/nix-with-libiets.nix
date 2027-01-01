# Nix with libiets as its evaluator (evaluator/docs/package.md): the packages and
# tests of nixpkgs, from a source with the changes of evaluator/nix.
{
  lib,
  stdenv,
  applyPatches,
  fetchFromGitHub,
  runCommand,
  nixVersions,
  mimalloc,
  libiets,
}:
let
  version = lib.fileContents ../evaluator/nix/version;
  # not the source of nixpkgs: it gets a new 2.36.x before evaluator/nix does
  nixSource = fetchFromGitHub {
    # without the version in the name, an old hash gives the old source
    name = "nix-${version}";
    owner = "NixOS";
    repo = "nix";
    tag = version;
    hash = "sha256-dAZ9r19Uly7v21BFV4oZvHo3cLCXIRlkDCzVhQJ+M+A=";
  };
  series = "nixComponents_${lib.replaceStrings [ "." ] [ "_" ] (lib.versions.majorMinor version)}";
  stock =
    nixVersions.${series}
      or (throw "evaluator/nix has the changes for Nix ${version}, and this nixpkgs has no nixVersions.${series}");
  patches = ../evaluator/nix/patches;
  source = applyPatches {
    name = "source";
    # for macOS, this is a copy of the source in which nixpkgs turned off some tests
    src = if stock.src ? src then stock.src.overrideAttrs { src = nixSource; } else nixSource;
    patches = map (name: patches + "/${name}") (lib.attrNames (builtins.readDir patches));
    # a text that is only similar is an error
    patchFlags = [
      "-p1"
      "--fuzz=0"
    ];
    # the header is not that of `libiets`: then each change of the evaluator
    # would build all of Nix again. Meson compares both
    postPatch = ''
      cp -R ${../evaluator/nix/files}/. .
      chmod -R u+w .
      install -m644 ${../evaluator/crates/embed/eval_core.h} src/libexpr/eval-core/eval_core.h
    '';
  };
  components = (stock.overrideSource source).overrideScope (
    final: prev:
    {
      inherit version;

      nix-expr = prev.nix-expr.overrideAttrs (old: {
        mesonFlags = old.mesonFlags ++ [
          (lib.mesonOption "evaluator-core" "${libiets}/lib/libnixcore.a")
        ];
      });

      # a Nix that never uses libiets passes all other tests
      libiets-works =
        runCommand "nix-libiets-works"
          {
            nativeBuildInputs = [ final.nix-cli ];
          }
          ''
            export HOME=$PWD NIX_STATE_DIR=$PWD NIX_REMOTE=dummy:// _NIX_EVAL_CORE_LOG=$PWD/log
            echo 'builtins.length (builtins.genList (i: i) 100)' > file.nix
            [[ $(nix-instantiate --eval -E 'import ./file.nix') = 100 ]]
            cat log
            grep -qx on log
            touch $out
          '';

      nix-everything = prev.nix-everything.overrideAttrs (old: {
        checkInputs = old.checkInputs ++ [ final.libiets-works ];
        passthru = old.passthru // {
          # for programs with the libraries of Nix, such as nix-eval-jobs
          components = final;
        };
      });
    }
    // lib.optionalAttrs stdenv.hostPlatform.isLinux {
      # Huge pages make a program slow when the memory has no free areas of
      # 2 MiB. MI_NO_THP is not the way: it sets a flag of the process, which
      # each builder and each program that Nix starts would inherit.
      nix-cli = prev.nix-cli.override {
        mimalloc = mimalloc.overrideAttrs (old: {
          cmakeFlags = old.cmakeFlags ++ [ (lib.cmakeFeature "MI_ALLOW_THP" "ON") ];
          postPatch = (old.postPatch or "") + ''
            substituteInPlace src/prim/unix/prim.c --replace-fail \
              'unix_madvise(p, size, MADV_HUGEPAGE)' 'unix_madvise(p, size, MADV_NOHUGEPAGE)'
          '';
        });
      };
    }
  );
in
components.nix-everything
