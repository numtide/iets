# --strict | indented string: antiquotation at the start of a line counts for the indent
let x = " 1\n   2"; in [ ''
    ${x}
      a
     b${x}
  c'' ''
      a
    ${""}  b
  '' ]
