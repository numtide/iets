# --strict | dynamic names: null skips, nested paths, static strings are plain names
let n = "k"; in { ${n} = 1; ${null} = throw "no"; "${n}2" = 2; "s" = 3; a.${n}.b = 4; a.${n + "2"} = 5; ${"lit"} = 6; }
