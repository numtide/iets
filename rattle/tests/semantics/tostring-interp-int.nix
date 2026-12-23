# --strict | ${} with a __toString that returns an integer is an error
"${{ __toString = _: 5; }}"
