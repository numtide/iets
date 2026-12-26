# --strict -A a0.big -A a0.v -A a1.big -A a1.v -A a2.big -A a2.v -A a3.big -A a3.v -A a4.big -A a4.v -A a5.big -A a5.v -A a6.big -A a6.v -A a7.big -A a7.v -A a8.big -A a8.v -A a9.big -A a9.v -A a10.big -A a10.v -A a11.big -A a11.v -A a12.big -A a12.v -A a13.big -A a13.v -A a14.big -A a14.v -A a15.big -A a15.v -A a16.big -A a16.v -A a17.big -A a17.v -A a18.big -A a18.v -A a19.big -A a19.v -A a20.big -A a20.v -A a21.big -A a21.v -A a22.big -A a22.v -A a23.big -A a23.v -A a24.big -A a24.v -A a25.big -A a25.v -A a26.big -A a26.v -A a27.big -A a27.v -A a28.big -A a28.v -A a29.big -A a29.v -A a30.big -A a30.v -A a31.big -A a31.v -A a32.big -A a32.v -A a33.big -A a33.v -A a34.big -A a34.v -A a35.big -A a35.v -A a36.big -A a36.v -A a37.big -A a37.v -A a38.big -A a38.v -A a39.big -A a39.v | a collection inside of a small result moves what the loop of the results has a copy of
# often
let
  inherit (builtins) foldl' genList listToAttrs;
  work = i: foldl' (a: b: a + b) i (genList (x: x) 5);
  sum = foldl' (a: b: a + b) 0;
  shared = genList (i: { a = work i; t = "some text that is long enough ${toString (work i)}"; l = genList (x: x + i) (i + 1); }) 4;
  one = k: {
    v = map (s: s.a + k) shared;
    big = [ (map (s: "${s.t} ${toString k}") shared) (map (s: sum s.l * k) shared) (genList (x: { y = work (x + k); }) 3) ];
  };
in listToAttrs (genList (k: { name = "a${toString k}"; value = one k; }) 40)
