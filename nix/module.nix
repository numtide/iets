self:
{ config, lib, pkgs, ... }:
let
  cfg = config.iets;
in
{
  options.iets.classic.enable = lib.mkEnableOption
    "The iets classic command names in front of Nix";

  options.iets.classic.nix = lib.mkPackageOption pkgs "nix" {
    example = "nixVersions.latest";
    extraDescription = ''
      The real Nix behind the classic names. It provides the daemon, the
      store tools and the fallback. Set this instead of `nix.package`.
    '';
  };

  options.iets.package = lib.mkPackageOption self.packages.${pkgs.stdenv.hostPlatform.system} "default" {
    pkgsText = "self.packages.\${pkgs.stdenv.hostPlatform.system}";
  };

  options.iets.direnv.enable = lib.mkEnableOption
    "iets's `use flake` (nix/direnvrc) in direnv, in place of nix-direnv's"
    // {
      default = config.programs.direnv.enable;
      defaultText = lib.literalExpression "config.programs.direnv.enable";
    };

  config = {
    environment.systemPackages = [ cfg.package ];

    # nixos-rebuild only sees nix.package.
    nix.package = lib.mkIf cfg.classic.enable (self.lib.mkClassic pkgs cfg.package cfg.classic.nix);

    # direnv itself stays the host's choice. direnvrcExtra is sourced after
    # nix-direnv, so iets's use_flake wins even where a host keeps nix-direnv.
    programs.direnv = lib.mkIf cfg.direnv.enable {
      nix-direnv.enable = lib.mkDefault false;
      direnvrcExtra = builtins.readFile ./direnvrc;
    };

    warnings = lib.optional (cfg.direnv.enable && !config.programs.direnv.enable)
     "iets.direnv.enable does nothing while programs.direnv.enable is false.";
  };
}
