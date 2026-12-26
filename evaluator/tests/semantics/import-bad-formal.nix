# --strict | an error in unused code of an imported file is an error at import; tryEval does not catch it
(builtins.tryEval (import ./bad-formal.data).a)
