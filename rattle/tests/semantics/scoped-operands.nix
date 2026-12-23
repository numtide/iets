# --strict | a value of scopedImport that is not evaluated yet is an operand of each operator
scopedImport { k = { a = 3; }.a; l = map (x: x) [ 1 ]; b = 1 == 1; s = { a = "s"; }.a; } ./scoped-operands.data
