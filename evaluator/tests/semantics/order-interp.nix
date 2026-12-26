# --strict | string parts: evaluate and coerce one after the other
let t = builtins.trace; in "${t "a" { __toString = _: t "ca" "A"; }}-${t "b" { outPath = t "cb" "B"; }}"
