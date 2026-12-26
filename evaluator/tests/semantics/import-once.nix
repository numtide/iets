# --strict | a file is evaluated once, also through another path form
let a = import ./once.data; b = import (./. + "/once.data"); c = import "${toString ./.}/tree/../once.data"; in builtins.seq a (builtins.seq b (builtins.seq c (a == b)))
