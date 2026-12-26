# --json --strict | texts and lists that grow in place and parts of them stay right while the values around them die and move
# parallel
let
  inherit (builtins) concatLists deepSeq elemAt filter foldl' genList hashString head length seq stringLength substring tail toJSON toString;
  dying = i: length (genList (k: { a = [ i k ]; b = "${toString k}-${toString i}"; }) 40);
  file = i: builtins.toFile "file-${toString i}" "text ${toString i}";
  text = n: count: foldl' (s: i: seq (dying i) (s + (if i / 50 * 50 == i then file (n + i) else "+${toString (n * i)}"))) "start of ${toString n}" (genList (i: i) count);
  front = n: count: foldl' (s: i: seq (dying i) ("${toString (n * i)}-" + s)) "" (genList (i: i) count);
  list = n: count: foldl' (l: i: seq (dying i) (l ++ [ (n * i) { v = [ i ]; } (toString i) ])) [ "first" ] (genList (i: i) count);
  before = n: count: foldl' (l: i: seq (dying i) ([ (n + i) [ i ] ] ++ l)) [ ] (genList (i: i) count);
  both = n: count: foldl' (l: i: seq (dying i) (if i / 3 * 3 == i then [ i ] ++ l else l ++ [ [ n i ] ])) [ n n n n ] (genList (i: i) count);
  # The rest of a list, and the parts of a text.
  drop = n: l: if n == 0 then l else drop (n - 1) (tail l);
  parts = s: genList (i: substring (i * 7) (3 + i * 5) s) 20;
  # A value that lives while others grow from it.
  forks = base: genList (k: foldl' (l: i: seq (dying i) (l ++ [ k i ])) base (genList (i: i) (60 + k))) 4;
  textForks = base: genList (k: foldl' (s: i: seq (dying i) (s + "${toString k}.${toString i}")) base (genList (i: i) (60 + k))) 4;
  item = n:
    let
      a = text n 160; b = front n 150; c = list n 120; d = before n 150; e = both n 200;
      f = forks c; g = textForks a;
    in {
      hashes = map (v: hashString "sha256" (toJSON v)) [ a b c d e (drop 100 d) (drop 37 c) (parts a) (parts b) f g ];
      lengths = [ (stringLength a) (stringLength b) (length c) (length d) (length e) (length (concatLists f)) ];
      context = builtins.attrNames (builtins.getContext (elemAt g 3));
      ends = [ (head e) (elemAt e (length e - 1)) (drop 445 (elemAt f 1)) ];
      few = filter (x: x == [ n 7 ] || x == 9) e;
    };
in
# The main thread is busy with the first one, so the helpers make the others.
[ (foldl' (a: i: a + dying i) 0 (genList (i: i) 6000)) ] ++ map item (genList (n: n + 1) 40)
