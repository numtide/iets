# --strict | merge into a 'rec' first part: later parts are inside the rec
let x = "outer"; in { a = rec { x = 1; }; a.y = x; }
