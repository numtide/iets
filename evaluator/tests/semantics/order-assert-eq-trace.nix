#  | a failed 'assert a == b' evaluates both operands two times
let t = builtins.trace; in assert (t "l" 1) == (t "r" 2); 3
