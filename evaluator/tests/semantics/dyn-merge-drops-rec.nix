# --strict | a plain first part removes 'rec' from the second part
{ b = { x = 1; }; b = rec { y = 2; z = y; }; }
