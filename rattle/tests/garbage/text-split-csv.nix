# a table of 100,000 lines with 7 fields, such as passwd
# memory 104
let
  inherit (builtins) concatStringsSep elemAt filter foldl' genList isString split;
  row = i: "user${toString i}:x:${toString (1000 + i)}:100:User number ${toString i}:/home/user${toString i}:/bin/sh";
  table = concatStringsSep "\n" (genList row 100000);
  fields = separator: text: filter isString (split separator text);
  users = map (line: let f = fields ":" line; in { name = elemAt f 0; uid = elemAt f 2; home = elemAt f 5; }) (fields "\n" table);
in
foldl' (sum: user: sum + builtins.fromJSON user.uid + builtins.stringLength user.home) 0 users
