root:
let
  below = prefix: folder:
    builtins.concatMap
      (name: [ "${prefix}${name}" ] ++ (if folder.${name} == "directory" then list "${prefix}${name}/" else [ ]))
      (builtins.attrNames folder);
  list = prefix: below prefix (builtins.readDir "${root}/${prefix}");
in
builtins.concatStringsSep " " (list "")
