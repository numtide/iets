# --strict | scopedImport: extra names, not shared, base names can be replaced
let s = scopedImport { extra = 1; map = "m"; }; in [ (s ./scoped.data) (s ./scoped.data) (scopedImport { extra = 2; } ./scoped.data).v ]
