# A desktop that is not the one of bench/workloads, with other services.
((import <nixpkgs/nixos> {
  system = "x86_64-linux";
  configuration = { pkgs, lib, ... }: {
    boot.loader.systemd-boot.enable = true;
    fileSystems."/" = { device = "/dev/disk/by-label/root"; fsType = "ext4"; };
    networking.hostName = "training";
    networking.useNetworkd = true;
    system.stateVersion = "24.05";
    services.desktopManager.gnome.enable = true;
    services.displayManager.gdm.enable = true;
    services.prometheus.enable = true;
    services.prometheus.exporters.node.enable = true;
    services.redis.servers.cache.enable = true;
    services.restic.backups.home = { paths = [ "/home" ]; repository = "/backup"; passwordFile = "/key"; };
    virtualisation.podman.enable = true;
    users.users = lib.genAttrs [ "anna" "ben" "cem" ] (name: { isNormalUser = true; description = name; });
    environment.systemPackages = with pkgs; [ emacs firefox ffmpeg gimp gcc cargo go nodejs ghc texliveSmall ];
  };
}).config.system.build.toplevel).drvPath
