{
  inputs.dep.url = "github:example/helpers";
  outputs = { dep, ... }:
    let local = import ./lib; in {
      labels = [
        local.label
        dep.label
        (dep.read ./label.nix)
        (import dep.path)
        (dep.local null)
        (import ./lib/../label.nix)
      ];
    };
}
