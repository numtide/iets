# --strict | string + path copies the path to the store
builtins.match "/nix/store/[0-9a-z]{32}-run.sh" ("" + ./run.sh) != null
