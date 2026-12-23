# --strict | a default that names another argument shares its cell if that argument comes first in symbol order (dd is seen before cc here)
let dd = 1; cc = 2; in [ (({ aa, bb ? aa }: [ aa ] == [ bb ]) { aa = x: x; }) (({ dd ? cc, cc }: [ cc ] == [ dd ]) { cc = x: x; }) ]
