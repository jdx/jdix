{
  outputs = { self }:
    let
      system = "x86_64-linux";
      package = { name, version, features ? [] }:
        let flag = feature: "--enable-${feature}";
        in builtins.derivation {
          name = "${name}-${builtins.toString version}";
          inherit system;
          builder = "/never/run/this";
          args = [ "configure" ] ++ builtins.map flag features;
        };
      spec = { name = "indexer"; version = 7; };
    in {
      packages.${system}.default = package (spec // { features = [ "tables" "search" ]; });
    };
}
