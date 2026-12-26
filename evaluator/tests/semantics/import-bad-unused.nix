# --strict | an import that is not evaluated does not read the file
let x = import ./bad-syntax.data; y = import ./does-not-exist; in 1
