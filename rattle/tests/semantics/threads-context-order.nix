# --strict | the text of an error context comes after the names that Nix evaluates again, also if the text has an error itself
let no = { }.${builtins.trace "name of the text" "a"};
in [
  (builtins.tryEval (builtins.addErrorContext "${no}" (throw "caught")))
  (builtins.addErrorContext "${builtins.trace "text" "a"}" ({ }.${builtins.trace "first name" "a"}.${builtins.trace "second name" "b"}))
]
