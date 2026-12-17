{
  outputs = { self }:
    let
      package = import ./package.nix;
      targets = builtins.listToAttrs [
        { name = "x86_64-linux"; value = { arch = "amd64"; }; }
        { name = "aarch64-linux"; value = { arch = "arm64"; version = "2"; }; }
        { name = "x86_64-linux"; value = throw "duplicate target"; }
        { name = "aarch64-darwin"; value = throw "disabled"; }
        { name = "riscv64-linux"; value = throw "unconfigured"; }
      ];
      perSystem = system: config:
        let
          inputs = config // { inherit system; internal = throw "not a parameter"; };
        in {
          default = package (builtins.intersectAttrs (builtins.functionArgs package) inputs);
        };
    in {
      packages = removeAttrs (builtins.mapAttrs perSystem targets) [ "aarch64-darwin" ];
    };
}
