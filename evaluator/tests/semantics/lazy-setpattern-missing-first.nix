# --strict | missing argument is reported before an unexpected one
({ a, b }: 1) { a = 1; c = 3; }
