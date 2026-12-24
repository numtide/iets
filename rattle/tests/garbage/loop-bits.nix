# a checksum with numbers of 32 bits, as programs for sha256 or crc32 have it
# memory 68
let
  inherit (builtins) bitAnd bitXor elemAt foldl' genList;
  half = n: n / 2;
  table = genList (i: foldl' (c: _: if bitAnd c 1 == 1 then bitXor (half c) 3988292384 else half c) i (genList (i: i) 8)) 256;
  crc = foldl' (c: byte: bitXor (elemAt table (bitAnd (bitXor c byte) 255)) (c / 256)) 4294967295;
  bytes = genList (i: bitAnd (i * 31 + i / 7) 255) 400000;
in
bitXor (crc bytes) 4294967295
