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

  digits = key: most: text key most [ "0" "1" "2" "3" "4" "5" "6" "7" "8" "9" ];

  json =
    let
      strings = [ "a" "b" "é" "€" "😀" " " "\\n" "\\\"" "\\\\" "\\/" "\\u0041" "\\u00e9" "\\uD83D\\uDE00" "/" ];
      string = key: "\"${text key 4 strings}\"";
      exponent = key: if number key 3 == 0 then "e${pick (next key 1) [ "" "+" "-" ]}${pick (next key 2) [ "1" "05" "22" "300" ]}" else "";
      float = key: "${pick key [ "" "-" ]}${pick (next key 1) [ "0" "1" "7" "12" "90071992547409" ]}.${digits (next key 2) 18}1${exponent (next key 3)}";
      integer = key: pick key [ "0" "-1" "12" "-0" "9223372036854775807" "-9223372036854775808" "-9223372036854775809" "18446744073709551616" ];
      space = key: pick key [ "" "" "" " " "\n" "\t " ];
      list = depth: key: concatStringsSep "," (many key 3 (value (depth - 1)));
      entry = depth: key: "${space key}${string (next key 1)}${space (next key 2)}:${value (depth - 1) (next key 3)}";
      value =
        depth: key:
        let
          kind = number key 10;
          part =
            if depth > 0 && kind < 3 then
              "[${list depth (next key 1)}]"
            else if depth > 0 && kind < 6 then
              "{${concatStringsSep "," (many (next key 1) 3 (entry depth))}}"
            else if kind < 7 then
              string (next key 1)
            else if kind < 8 then
              float (next key 1)
            else if kind < 9 then
              integer (next key 1)
            else
              pick (next key 1) [ "true" "false" "null" ];
        in
        space (next key 2) + part + space (next key 3);
    in
    {
      inherit float;
      text = value 3;
    };

  # Changes a few bytes of a correct text.
  damaged =
    pieces: whole: key:
    let
      change =
        i: old:
        let
          at = number (next key (3 * i)) (builtins.stringLength old + 1);
          skipped = number (next key (3 * i + 1)) 3;
          piece = if number (next key (3 * i + 2)) 3 == 0 then "" else pick (next key (3 * i + 2)) pieces;
        in
        builtins.substring 0 at old + piece + builtins.substring (at + skipped) (-1) old;
    in
    builtins.foldl' (old: i: change i old) whole (genList (i: i) (number key 3));

  jsonPieces = [ "," ":" "[" "]" "{" "}" "\"" "\\" "u" "0" "1" "-" "." "e" "+" "x" " " "\n" "\t" "é" "nul" "true" "\\uD83D" "\\u0000" "/" ];

  toml =
    let
      name = key: pick key [ "a" "b" "c" "a" "b" "x-1" "\"é y\"" "'z'" "1" "\"\\u0061\"" ];
      path = key: if number key 3 == 0 then "${name (next key 1)}${pick (next key 2) [ "." " . " ]}${path (next key 3)}" else name (next key 1);
      numbers = [
        "0" "-7" "+12" "1_000" "0xfF_0" "0o17" "0b1_01" "1.5" "-0.25" "6.02e+23" "1e3" "inf" "-inf" "9223372036854775807" "0x8000000000000000"
      ];
      times = [
        "1979-05-27" "07:32:00" "1979-05-27T07:32:00Z" "1979-05-27 07:32:00.123" "2024-02-29t23:59:60.1234567-08:30" "2023-02-29" "24:00:00"
      ];
      string =
        key:
        let
          letters = [ "a" "é" " " "#" "=" "]" "\\n" "\\t" "\\\\" "\\\"" "\\u00e9" ];
          lines = letters ++ [ "\n" "\"" "\\\n  " ];
          plain = [ "a" "é" " " "\\" "\"" "," ];
        in
        pick key [
          "\"${text (next key 1) 5 letters}\""
          "'${text (next key 1) 5 plain}'"
          "\"\"\"${text (next key 1) 6 lines}\"\"\""
          "'''${text (next key 1) 6 (plain ++ [ "\n" "'" ])}'''"
        ];
      space = key: pick key [ "" "" " " "\n" " # c\n" "\n  " ];
      value =
        depth: key:
        let
          kind = number key 12;
          items = many (next key 1) 3 (k: space k + value (depth - 1) (next k 1) + space (next k 2));
          entries = many (next key 1) 3 (k: "${path k} = ${value (depth - 1) (next k 1)}");
        in
        if depth > 0 && kind < 3 then
          "[${concatStringsSep "," items}${if number (next key 5) 4 == 0 then "," else ""}${space (next key 6)}]"
        else if depth > 0 && kind < 5 then
          "{ ${concatStringsSep ", " entries} }"
        else if kind < 8 then
          pick (next key 1) numbers
        else if kind < 9 then
          pick (next key 1) times
        else if kind < 10 then
          pick (next key 1) [ "true" "false" ]
        else
          string (next key 1);
      line =
        key:
        let
          kind = number key 8;
        in
        if kind < 2 then
          "[${path (next key 1)}]"
        else if kind < 3 then
          "[[${path (next key 1)}]]"
        else if kind < 4 then
          pick (next key 1) [ "" "# comment" "  # é" ]
        else
          "${pick (next key 3) [ "" "" "  " ]}${path (next key 1)} = ${value 2 (next key 2)}${pick (next key 4) [ "" "" " # c" ]}";
    in
    key: concatStringsSep "\n" (many key 6 line);

  tomlPieces = [
    "=" "[" "]" "{" "}" "," "." "\n" "\n" " " "#" "\"" "'" "\"\"\"" "'''" "\\" "_" "0" "1" "x" "e" ":" "-" "T" "+" "\r" "\r\n" "\\uD800" "[["
  ];

  # Comparators that are no order, too: the result shows the algorithm.
  lists =
    let
      numbers = [ 0 1 2 3 4 5 (-1) 2.0 2.5 (-0.0) 9007199254740992 9007199254740993 9007199254740992.0 9223372036854775807 9.3e18 ];
      strings = [ "" "a" "b" "ab" "é" "B" "a" ];
      element =
        key:
        let
          kind = number key 8;
        in
        if kind < 5 then pick (next key 1) numbers else if kind < 7 then [ (pick (next key 1) numbers) ] else [ ];
      comparators = [
        builtins.lessThan
        (a: b: a > b)
        (a: b: a <= b)
        (a: b: mod (a * 7 + b * 3) 5 < 2)
        (a: b: mod (a + b) 3 == 0)
        (a: b: true)
      ];
      small = most: key: many key most (k: number k 12);
      record = n: { inherit n; key = mod n 5; };
      set = key: builtins.listToAttrs (many key 6 (k: { name = pick k [ "a" "b" "c" "d" "e" "x y" ]; value = number (next k 1) 9; }));
    in
    key: rec {
      input = small 40 (next key 1);
      sorted = map (compare: builtins.sort compare input) comparators;
      stable = map (x: x.n) (builtins.sort (a: b: a.key < b.key) (map record input));
      mixed = builtins.sort builtins.lessThan (many (next key 2) 12 (k: pick k numbers));
      nested = builtins.sort builtins.lessThan (many (next key 3) 8 (k: many k 3 (n: pick n numbers)));
      texts = builtins.sort builtins.lessThan (many (next key 4) 8 (k: text k 3 strings));
      closure = map (x: x.key) (builtins.genericClosure {
        startSet = map (key: { inherit key; }) (many (next key 5) 12 (k: pick k numbers));
        operator = x: if builtins.isInt x.key && x.key < 40 then [ { key = x.key * 2 + 1; } { key = x.key + 7; } ] else [ ];
      });
      lists = map (x: x.key) (builtins.genericClosure {
        startSet = map (key: { inherit key; }) (many (next key 6) 12 (k: [ (pick k numbers) ]));
        operator = _: [ ];
      });
      groups = builtins.groupBy (x: toString (mod x 4)) input;
      parts = builtins.partition (x: mod x 3 == 0) input;
      filtered = builtins.filter (x: mod x 3 == 0) input;
      left = set (next key 7);
      right = set (next key 8);
      common = [ (builtins.intersectAttrs left right) (builtins.intersectAttrs right left) ];
      zipped = builtins.zipAttrsWith (name: values: { inherit name values; }) [ left right (left // right) ];
      removed = removeAttrs left (builtins.attrNames right);
      found = map (x: builtins.elem x input) [ 0 5 5.0 11 12 ];
      equal = map (x: map (y: x == y) numbers) (many (next key 9) 3 element);
    };

  strings =
    let
      letters = [ "a" "b" "ab" "é" "€" "x" " " "" ];
      from = key: many key 4 (k: text k 2 letters);
    in
    key: rec {
      subject = text (next key 1) 12 letters;
      old = from (next key 2);
      replaced = builtins.replaceStrings old (genList (i: "<${toString i}>") (length old)) subject;
      part = builtins.stringLength (builtins.substring (number (next key 3) 20) (number (next key 4) 20 - 2) subject);
      joined = concatStringsSep subject (from (next key 5));
      size = builtins.stringLength subject;
      json = builtins.toJSON [ subject joined ];
      names = map (s: builtins.toJSON { ${s} = s; }) (from (next key 6));
    };

  # One operation, because it can fail.
  numbers =
    let
      values = [ 0 1 (-1) 2 3 7 (-7) 1.5 (-2.5) 0.0 1.0e300 9223372036854775807 (-9223372036854775807 - 1) 4611686018427387904 (-3037000500) 3037000500 9.3e18 ];
      operators = [
        builtins.add builtins.sub builtins.mul builtins.div builtins.bitAnd builtins.bitOr builtins.bitXor builtins.lessThan
        (a: b: a + b) (a: b: a - b) (a: b: a * b) (a: b: a / b) (a: b: a == b) (a: b: a <= b) (a: b: a >= b) (a: b: [ (-a) (-b) ])
        (a: b: [ (builtins.ceil a) (builtins.floor b) ]) (a: b: "${toString a} ${toString b} ${builtins.toJSON [ a b ]}")
      ];
    in
    key: pick key operators (pick (next key 1) values) (pick (next key 2) values);
in
{ kind, seed, count }:
let
  kinds = {
    inherit regex versions lists strings numbers;
    json = key: rec {
      text = json.text (next key 1);
      value = builtins.fromJSON text;
      again = builtins.toJSON value;
    };
    floats = key: rec {
      text = json.float (next key 1);
      value = builtins.fromJSON text;
      again = builtins.toJSON value;
      string = toString value;
      sum = builtins.toJSON (value + 0.1);
      product = builtins.toJSON (value * 1.1);
      whole = if value < 1.0e18 && value > -1.0e18 then [ (builtins.ceil value) (builtins.floor value) ] else null;
    };
    damaged-json = key: builtins.fromJSON (damaged jsonPieces (json.text (next key 1)) (next key 2));
    toml = key: builtins.fromTOML (toml key);
    damaged-toml = key: builtins.fromTOML (damaged tomlPieces (toml (next key 1)) (next key 2));
  };
in
genList (i: kinds.${kind} (next (seed + i) 0)) count
