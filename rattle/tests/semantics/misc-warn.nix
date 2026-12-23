# --strict | builtins.warn returns its second argument; traceVerbose is silent by default
[ (builtins.warn "w" 1) (builtins.traceVerbose "v" 2) ]
