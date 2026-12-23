{ a ? 1, b ? a + 1, ... }@args:
{
  inherit a b args;
  sum = a + b;
}
