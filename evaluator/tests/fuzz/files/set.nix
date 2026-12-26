rec {
  name = "set";
  value = [ 1 name ];
  nested.a.b = value;
  nested.a.c = nested.a.b;
  id = x: x;
}
