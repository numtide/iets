# All operations of the machine, for `images/main.rs`. The attributes of `fails` have an error with a trace each.
let
  inherit (builtins) concatMap genList length map;
  long = "a text that is longer than what fits in a symbol: ${toString (length [ 1 2 3 ])} ${numbers.text}";
  even = n: if n == 0 then true else odd (n - 1);
  odd = n: if n == 0 then false else even (n - 1);
  pattern =
    {
      a,
      b ? a + 1,
      c ? { inherit b; },
      ...
    }@all:
    [
      a
      b
      c.b
      (all.d or 7)
      (all ? d)
    ];
  numbers = {
    big = 123456789012;
    float = 1.5;
    small = 7;
    path = /a/b;
    text = "short";
    none = null;
  };
  many =
    a: b: c: d: e: f: g: h:
    a + b * c - d / (e + f) + g + h;
  over = rec {
    x = 1;
    y = x + 1;
    __overrides = {
      x = 5;
    };
  };
  curried = a: b: (c: d: a + b + c + d) 3 4;
  captured =
    n:
    let
      inner = m: n + m;
    in
    map inner [
      1
      n
    ];
  same = a: a;
  alias =
    let
      p = q;
      q = r;
      r = { s = 1; };
    in
    p;
  name = "dynamic";
  deep = {
    a.b.c = 1;
    a.b.d = {
      e = 2;
    };
    list = [ ];
  };
  fold = f: list: builtins.foldl' f 0 list;
  strings = x: "a${x}b" + "c" + x;
  compare = a: b: [
    (a == b)
    (a != b)
    (a < b)
    (a <= b)
    (a > b)
    (a >= b)
    (a < b && a != b)
    (a == 1 || !(b == "x"))
    (a != null -> b != [ ])
  ];
  wide = a: b: c: d: e: f: g: [
    (x: [
      a
      b
      c
      (y: [
        d
        e
        (z: [
          f
          g
          x
          y
          z
        ])
      ])
    ])
  ];
in
with numbers;
with { inherit (deep) list; };
{
  value = [
    (even 11)
    (pattern { a = 1; })
    (pattern {
      a = 1;
      d = 2;
    })
    [
      big
      float
      small
      path
      text
      none
      list
      long
    ]
    over.y
    (map
      (x: {
        ${name} = x;
        other.${name} = y: y + x;
        ${if x == 1 then null else "third"} = 3;
        "${name}4" = 4;
        "${name}5".${name} = x;
      })
      [
        1
        2
      ]
    )
    (many 1 2 3 4 5 6 7 8)
    (curried 1 2)
    (captured 5)
    (same alias.s)
    (deep.a.b.c or 5)
    (deep.a.x.c or 5)
    (deep.a.${"b"}.c or 5)
    (deep.a.${"b"}.d.${"e"})
    (deep.a.${"x"}.c or 5)
    (deep ? a.b.c)
    (deep ? a.${"x"}.c)
    ({ a = 1; } // { b = 2; } // deep)
    (deep // { a = 1; })
    ({ a = 1; } // deep)
    ([ 1 ] ++ list ++ [ 2 ])
    (compare 1 2)
    (compare "a" "b")
    (rec {
      a.b = 1;
      c = a.b;
      inherit (deep) list;
      inherit name;
    })
    (
      assert length [ ] == 0;
      "good"
    )
    (./file + "/more")
    (./. + "/${name}/x")
    /a/${name}/b
    (builtins ? currentTime)
    __curPos.line
    { }
    (fold (a: b: a + b) (genList (i: i * 2) 10))
    (strings name)
    (concatMap (x: [
      x
      (-x)
      (x * 1.5)
      (x / 2)
    ]) [
      1
      2
    ])
    (wide 1 2 3 4 5 6 7)
    (builtins.unsafeGetAttrPos "a" { a = 1; })
    (builtins.functionArgs pattern)
    (builtins.toString (./file))
    ''
      an indented text ${name}
        with two lines
    ''
    (builtins.sort (a: b: a < b) [
      3
      1
      2
    ])
    (
      let
        a = 1;
        b = a;
        c = [
          a
          b
        ];
      in
      c
    )
    (if builtins.isAttrs deep then "set" else "none")
  ];
  fails = {
    assertion =
      assert length [ 1 ] == 2;
      1;
    comparison =
      assert { a = 1; } == { a = 2; };
      1;
    missing = numbers.nothing.more;
    dynamic = numbers.${name};
    argument = pattern { b = 1; };
    more = ({ a }: a) {
      a = 1;
      b = 2;
    };
    number = 1 + { };
    division = 1 / (length [ ]);
    call = numbers 1;
    boolean = if 1 then 2 else 3;
    list = [ ] ++ numbers;
    set = numbers // 1;
    text = "a${numbers}";
    order = numbers < 1;
    endless = let x = x; in x;
    thrown = throw "text ${name}";
    inside = map (x: x.y) [ numbers ];
    set_of_name = { ${1} = 1; };
    path = import ./missing.nix;
  };
}
