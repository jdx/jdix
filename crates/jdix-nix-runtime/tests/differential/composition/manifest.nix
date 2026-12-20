{
  outputs = { self }:
    let
      system = "x86_64-linux";
      config = { tool = "indexer"; mode = "release"; };
      flags = with config; if mode == "release" then "--strip" else "--debug";
    in {
      packages.${system}.default = builtins.derivation {
        name = config.tool;
        inherit system;
        builder = "/never/run/this";
        args = [ "--manifest" ''
          [package]
          tool = "${config.tool}"
          flags = "${flags}"
        '' ];
      };
    };
}
