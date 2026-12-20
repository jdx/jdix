{
  outputs = { self }:
    let
      system = "x86_64-linux";
      makePackage = { name, format ? "text", file ? "${name}.${format}", ... }:
        builtins.derivation {
          inherit name system;
          builder = "/never/run/this";
          args = [ "--format" format "--output" file ];
        };
    in {
      packages.${system} = {
        default = makePackage { name = "reporter"; format = "json"; debug = false; };
        diagnostics = throw "unselected";
      };
    };
}
