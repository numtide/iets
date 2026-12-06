# an unknown parameter is refused (NixOS/nix#15331)
builtins.parseFlakeRef "sourcehut:a/b?ref=x&unknown=1"
