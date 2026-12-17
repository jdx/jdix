{
  outputs = { self }:
    let
      targets = {
        linux = { system = "x86_64-linux"; arch = "amd64"; };
        darwin = { system = "aarch64-darwin"; arch = "arm64"; flag = "--sign"; };
      };
      perSystem = target@{ system, arch, ... }: {
        packages.${system} = {
          default = builtins.derivation {
            name = "tool-${arch}";
            inherit system;
            builder = "/bin/echo";
            args = builtins.catAttrs "flag" [
              { flag = "--release"; }
              target
              { flag = "--strip"; }
            ];
          };
          disabled = throw "disabled package";
        };
        checks = throw "unused checks";
      };
      merge = name: values:
        if name == "packages"
        then builtins.foldl' (left: right: left // right) {} values
        else throw "unused output";
    in builtins.zipAttrsWith merge (map perSystem (builtins.attrValues targets));
}
