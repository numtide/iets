((import <nixpkgs/nixos> {
  system = "aarch64-linux";
  configuration = {
    boot.isContainer = true;
    system.stateVersion = "25.05";
    services.caddy = { enable = true; virtualHosts."a.example".extraConfig = "respond 200"; };
    services.mysql = { enable = true; package = (import <nixpkgs> { system = "aarch64-linux"; }).mariadb; };
  };
}).config.system.build.toplevel).drvPath
