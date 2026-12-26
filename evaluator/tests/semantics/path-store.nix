# --strict | path interpolation, builtins.path with name, filter; filterSource
let f = ./. + "/run.sh"; in map (x: builtins.match "/nix/store/[0-9a-z]{32}-(run.sh|x|semantics)" x != null) [ "${f}" (builtins.path { path = f; name = "x"; }) (builtins.path { path = f; recursive = false; }) (builtins.filterSource (p: t: t == "regular" && baseNameOf p == "run.sh") ./.) ]
