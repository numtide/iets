# --strict | infinity and NaN
let big = 1.0e308 * 10; nan = big - big; l = [ big (-big) nan ]; in { print = l; str = map toString l; json = map builtins.toJSON l; }
