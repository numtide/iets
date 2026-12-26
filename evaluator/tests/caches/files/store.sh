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

# large NUMBER: a set that is too large for one read
large() {
  echo '{ a = 1;'
  seq 1 4000 | sed "s/.*/name& = { long = [ $1 & ] ++ [ 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 22 23 24 25 ]; };/"
  echo '}'
}
