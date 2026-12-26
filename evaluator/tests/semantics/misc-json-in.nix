# --strict | fromJSON: duplicate keys, nesting, escapes, surrogates
builtins.fromJSON "{\"b\": [1, 2.5, null, true, {}], \"a\": \"\\u00e9\\ud83d\\ude00\\n\\/\", \"a\": \"last\", \"\": 0}"
