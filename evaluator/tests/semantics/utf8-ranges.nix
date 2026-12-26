# --strict --json | the first and the last character of each range of UTF-8 in JSON, TOML and texts
let
  json = builtins.fromJSON (builtins.readFile ./utf8-ranges.json);
  toml = builtins.fromTOML (builtins.readFile ./utf8-ranges.toml);
in
{
  inherit json toml;
  same = [ (json.raw == json.escaped) (toml.raw == toml.escaped) (json.raw == toml.raw) ];
  lengths = map builtins.stringLength json.escaped;
  again = builtins.fromJSON (builtins.toJSON json) == json;
  xml = builtins.toXML json.raw;
  names = builtins.attrNames (json // toml);
  parts = map (builtins.substring 0 2) (builtins.filter (text: builtins.stringLength text == 2) json.raw);
}
