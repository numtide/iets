# --strict | or does not catch errors
{ a = throw "in a"; }.a.b or 1
