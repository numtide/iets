# a template with 300 names, one replaceStrings for each of them
# memory 176
let
  inherit (builtins) concatStringsSep foldl' genList hashString replaceStrings;
  names = genList (i: i) 300;
  template = concatStringsSep "\n" (genList (i: "Option @name${toString (i - i / 300 * 300)}@ of line ${toString i}: @other@") 12000);
  filled = foldl' (text: i: replaceStrings [ "@name${toString i}@" ] [ "value ${toString (i * 7)}" ] text) template names;
in
hashString "sha256" filled
