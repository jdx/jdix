{
  outputs = { self }:
    let
      provided = {
        system = "x86_64-linux";
        version = "1.0";
        unrelated = throw "unrequested input";
      };
      callPackage = target: overrides:
        let
          f = if builtins.isPath target then import target else target;
          inputs = builtins.intersectAttrs (builtins.functionArgs f) provided;
        in f (inputs // overrides);
    in {
      packages.x86_64-linux = {
        default = callPackage ./package.nix {};
        next = callPackage (import ./package.nix) { version = "2.0"; };
        extra = callPackage ./package.nix { typo = true; };
      };
    };
}
