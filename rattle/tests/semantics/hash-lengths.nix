# --strict --extra-experimental-features blake3-hashes | texts whose length is near the end of a block or of a part of a tree
let
  text = n: builtins.concatStringsSep "" (builtins.genList (i: builtins.substring (i - i / 26 * 26) 1 "abcdefghijklmnopqrstuvwxyz") n);
  short = [ 0 1 3 55 56 57 63 64 65 111 112 113 119 120 127 128 129 183 184 191 192 193 247 248 255 256 257 ];
  long = [ 1023 1024 1025 2047 2048 2049 3072 3073 4096 4097 5121 7168 7169 8192 8193 16384 16385 31745 ];
  hashes = algo: map (n: builtins.hashString algo (text n));
in
map (algo: hashes algo short) [ "md5" "sha1" "sha256" "sha512" "blake3" ]
++ map (algo: hashes algo long) [ "sha256" "blake3" ]
