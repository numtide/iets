# --strict | context of drvPath and of outputs, addDrvOutputDependencies, unsafeDiscardOutputDependency, appendContext merge
let b = builtins; d = derivation { name = "d"; system = "x"; builder = "b"; outputs = [ "out" "dev" ]; }; in {
  drv = b.getContext d.drvPath; out = b.getContext d.outPath; dev = b.getContext "${d.dev}${d.out}"; disc = b.getContext (b.unsafeDiscardOutputDependency d.drvPath);
  add = b.getContext (b.addDrvOutputDependencies (b.unsafeDiscardOutputDependency d.drvPath)); merge = b.getContext (b.appendContext d.outPath { ${b.unsafeDiscardStringContext d.drvPath} = { outputs = [ "dev" ]; allOutputs = true; }; }); json = b.getContext (b.toJSON d);
}
