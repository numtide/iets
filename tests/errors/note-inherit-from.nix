let s = { inherit (t) port; }; t = { port = 1; }; in s.port.x
