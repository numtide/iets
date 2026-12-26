# --strict | Nix evaluates a dynamic name again for its line in a trace, and that writes the text of its error context
{ }.name.${builtins.addErrorContext "${builtins.trace "text" "a"}" (0 + { })}
