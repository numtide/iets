# --strict | different types are not equal and not an error
[ (1 == "1") (null == false) ([ ] == { }) (./a == "/a") ("a" == ./a) (null == null) ({ } == { }) ]
