# --strict | texts that come from data have no context
let
  q = "''" + "'";
  toml = builtins.fromTOML ''
    a = "x"
    b = 'x'
    c = """x"""
    d = ${q}x${q}
    e = ["x", 'y', """z""", ${q}w${q}]
    f = { g = "x" }
    "h i" = "a\nb"
  '';
  json = builtins.fromJSON "[ \"x\", { \"y\": \"z\" }, \"a\\nb\" ]";
  strings = value:
    if builtins.isString value then [ value ]
    else if builtins.isList value then builtins.concatLists (map strings value)
    else if builtins.isAttrs value then builtins.attrNames value ++ builtins.concatLists (map strings (builtins.attrValues value))
    else [ ];
  others = [ (toString 1) (toString ./.) (builtins.readFile ./no-context.nix) (builtins.readFile ./no-context.data) (builtins.typeOf 1) (builtins.hashString "md5" "") (builtins.toJSON 1) ];
in
map (text: builtins.getContext text) (strings [ toml json others ])
