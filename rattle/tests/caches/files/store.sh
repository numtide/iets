# A store folder with an object whose file a.nix can change. No daemon looks after it.
export NIX_STORE_DIR=$PWD/s
mkdir -p s/00000000000000000000000000000000-x

# stored good|wrong    writes the file. The value of `b` is long, so that the first parse leaves it out.
stored() {
  local name=xyz file=s/00000000000000000000000000000000-x/a.nix
  [ "$1" = good ] || name=xyy
  chmod -R u+w s
  printf 'let %s = 1; in {\n  a = 1;\n  b = [\n    "a text that makes the value long, so that nobody reads it before somebody needs it"\n    xyz\n  ];\n}\n' "$name" >"$file"
  chmod a-w "$file"
  touch -d @1 "$file"
}
