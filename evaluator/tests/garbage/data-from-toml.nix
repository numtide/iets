# fromTOML of a lock file with 6,000 packages
# memory 38
let
  inherit (builtins) concatStringsSep elemAt foldl' fromTOML genList stringLength;
  package = i: ''
    [[package]]
    name = "crate-${toString i}"
    version = "1.${toString i}.0"
    source = "registry+https://github.com/rust-lang/crates.io-index"
    checksum = "${builtins.hashString "sha256" (toString i)}"
    dependencies = [ "crate-${toString (i + 1)}", "crate-${toString (i + 2)}" ]
  '';
  text = concatStringsSep "\n" (genList package 6000);
  one = sum: i: sum + stringLength (elemAt (fromTOML text).package i).checksum;
in
foldl' one 0 (genList (i: i) 4)
