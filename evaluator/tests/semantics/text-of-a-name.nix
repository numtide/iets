# --strict | the text of a dynamic name with a space after it, in the line of a trace
let d = { }; a.b = 1; in a.${ d } or a."x${d}" == 1
