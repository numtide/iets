# Random input for the builtins that read a language of their own.
# The same seed gives the same expression, so two evaluators must print the same result.
let
  inherit (builtins) elemAt length genList concatStringsSep;
  mod = a: b: a - b * (a / b);
  next = key: i: mod (key * 1103515 + i * 7919 + 12345) 2147483648;
  number = key: n: mod (key / 4096) n;
  pick = key: list: elemAt list (number key (length list));
  many = key: most: make: genList (i: make (next key (i + 10))) (number (next key 1) (most + 1));
  text = key: most: letters: concatStringsSep "" (many key most (k: pick k letters));

  regex =
    let
      atoms = [ "a" "b" "c" "a" "b" "." "[ab]" "[^a]" "[b-c]" "[[:alpha:]]" "\\." "[]a]" "[^]b]" "[[.a.]-b]" "[[=a=]]" "[a-]" "x" ];
      counts = [ "*" "+" "?" "{2}" "{0,2}" "{1,}" "{1,3}" "{0}" "{0,}" "**" "+?" "?*" ];
      group = depth: key: "(${choice (depth - 1) (next key 2)})";
      choice = depth: key: concatStringsSep "|" ([ (sequence depth (next key 3)) ] ++ many (next key 4) 2 (sequence depth));
      sequence = depth: key: concatStringsSep "" (many key 3 (part depth));
      part =
        depth: key:
        let
          kind = number key 10;
          atom = if depth > 0 && kind < 5 then group depth key else pick (next key 5) atoms;
          count = if number (next key 6) 2 == 0 then pick (next key 7) counts else "";
        in
        if kind == 9 && number (next key 8) 3 == 0 then pick (next key 9) [ "^" "$" ] else atom + count;
    in
    key: rec {
      expression = choice 2 (next key 1);
      subject = text (next key 2) 7 [ "a" "b" "c" "." "a" "b" "x" "-" "]" ];
      match = builtins.match expression subject;
      split = builtins.split expression subject;
    };

  versions =
    let
      version = key: text key 8 [ "1" "0" "2" "." "." "-" "a" "pre" "b" "00" "9999999999" "é" "+" ];
    in
    key: rec {
      first = version (next key 1);
      second = if number (next key 3) 4 == 0 then first + version (next key 2) else version (next key 2);
      order = builtins.compareVersions first second;
      parts = builtins.splitVersion first;
      name = builtins.parseDrvName "${second}-${first}";
    };
in
{ kind, seed, count }:
genList (i: { inherit regex versions; }.${kind} (next (seed + i) 0)) count
