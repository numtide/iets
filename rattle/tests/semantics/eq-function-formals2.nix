# --strict | source order dd, cc: the parser sees cc (in the default) first, so the cell is shared
({ dd ? cc, cc }: [ cc ] == [ dd ]) { cc = x: x; }
