# --strict | __curPos and lambda positions in messages
let f = x: __curPos; in [ (f 1).line (f 1).column __curPos.column (baseNameOf __curPos.file) ]
