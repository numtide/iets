# What each name of one set of nixpkgs is: a .drv path, the type of another value, or "throw".
# With `picked`, only these names. With `count`, a part of all names. The names in `without` are left out.
{
  nixpkgs,
  set ? "",
  from ? 0,
  count ? null,
  picked ? null,
  without ? [ ],
}:
let
  pkgs = import nixpkgs {
    system = "x86_64-linux";
    overlays = [ ];
    # More packages than with the default settings.
    config = {
      allowUnfree = true;
      allowBroken = true;
      allowUnsupportedSystem = true;
      allowInsecurePredicate = _: true;
    };
  };
  path = builtins.filter (part: builtins.isString part && part != "") (builtins.split "\\." set);
  root = builtins.foldl' (outer: name: outer.${name}) pkgs path;
  all = builtins.attrNames root;
  names =
    if picked != null then
      picked
    else if count == null then
      builtins.filter (name: !builtins.elem name without) all
    else
      builtins.genList (i: builtins.elemAt all (from + i)) (
        if from + count > builtins.length all then builtins.length all - from else count
      );
  isDerivation = value: builtins.isAttrs value && value.type or null == "derivation";
  describe =
    name:
    let
      value = root.${name};
      result = builtins.tryEval (if isDerivation value then value.drvPath else builtins.typeOf value);
    in
    if result.success then result.value else "throw";
in
if count == 0 then
  all
else
  builtins.listToAttrs (
    map (name: {
      inherit name;
      value = describe name;
    }) names
  )
