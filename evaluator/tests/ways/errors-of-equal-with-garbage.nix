# --json --strict | the errors of `==`: Nix ends at the first difference, and both sides make garbage
# often
# again order
let
  inherit (builtins) all elem elemAt genList length tryEval;
  work = k: builtins.foldl' (a: i: a + i) k (genList (i: i - i) 30);
  text = k: builtins.concatStringsSep "-" (genList (i: toString (work (i + k))) 6);
  # Two calls give equal values that share nothing. The last one differs.
  value = last: k: {
    number = work k;
    inherit (builtins) length;
    texts = [ (text k) (text (k + 1)) ];
    literal = 1;
    "name${toString k}" = { deep = [ { a = work k; b = [ (text k) ]; } { } ]; z = work (k + 2); };
    drv = derivation { name = "n${toString k}"; system = "s"; builder = "/b"; args = [ (text k) ]; };
    zz = work (k + last);
  };
  same = k: [ (removeAttrs (value 0 k) [ "length" ] == removeAttrs (value 0 k) [ "length" ]) (value 0 k == value 0 k) ];
  other = k: removeAttrs (value 0 k) [ "length" ] == removeAttrs (value 1 k) [ "length" ];
  overlay = k: genList (i: { "x${toString i}" = work i; }) 30;
  merged = k: builtins.foldl' (a: b: a // b) { } (overlay k);
  # The first line makes garbage, and nothing can free it before the comparison has begun.
  direct =
    k:
    builtins.seq (length ([ k ] ++ [ k (k + 1) ] ++ [ "${toString k}-${toString (k + 1)}-0123456789-0123456789-0123456789" ])) [
      ({ a = work k; b = [ (text k) [ (work (k + 1)) ] ]; c = 1; d = { e = work k; f = 1; }; } == { a = work k; b = [ (text k) [ (work (k + 1)) ] ]; c = 1; d = { e = work k; f = 1; }; })
      ([ { a = work k; b = text k; } (work k) [ (text k) ] ] == [ { a = work k; b = text k; } (work k) [ (text k) ] ])
      ({ a = text k; z = work k; } == { a = text k; } // { z = work (k + 1); })
    ];
  # Nix takes the names in the order of their bytes and finds the difference or the error first.
  fails = k: { a = work k; b = throw "b ${text k}"; c = work k; };
  first = k: n: { a = work (k + n); b = throw "b"; };
in
{
  caught = map (k: (tryEval (fails k == fails k)).success) [ 1 2 3 ];
  before = map (k: tryEval (first k 0 == first k 1)) [ 1 2 3 ];
  twice = genList (i: (tryEval ([ (tryEval (fails i == fails i)).success (throw "x") ] == [ false (text i) ])).success) 6;
}
