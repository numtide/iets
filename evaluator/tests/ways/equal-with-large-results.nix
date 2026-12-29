# --strict --json | results that need much memory until their end, while the main thread asks if a set is equal to itself
# parallel
# memory threads 2600
let
  inherit (builtins) foldl' genList length listToAttrs toString;
  options = i: listToAttrs (genList (k: { name = "option${toString k}"; value = foldl' (a: b: a + b * k) i (genList (x: x) 300); }) 40);
  # Such a value lives until the end of its result.
  part = i: k: genList (x: { name = x + i; value = [ (x * k) ]; }) 6000;
  sum = foldl' (a: { name, value }: a + name + builtins.head value) 0;
  result = i:
    let parts = genList (part i) 40; in
    {
      sums = map sum parts;
      same = options i == options i;
      different = options i == options (i + 1);
      last = sum (map (part: builtins.elemAt part 7) parts);
    };
in
listToAttrs (genList (i: { name = "result${toString i}"; value = result i; }) 110)
