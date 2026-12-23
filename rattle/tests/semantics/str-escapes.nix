# --strict | string escapes, $$, indented strings
[ "a\tb\qc\$\${x" "$$" "$" "\${a}" "$$$" ''
    a
      b ''${x} $${y} ''\n ''' ''\x
  '' ''  x'' ''
	tab
  '' '' ${"a"}
    b'' ''
   a
  
     b
  '' ''$'' ''$$'' ''a'''b'' ]
