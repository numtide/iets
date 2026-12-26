# --strict | names with quotes, dashes and underscores; 'or' after a select
let a' = 1; b-c = 2; _d = 3; a'-b-c.x = 4; in [ a' b-c _d (a'-b-c.y or 5) a'-b-c.x ]
