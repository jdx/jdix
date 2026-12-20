{
  outputs = { self }:
    let
      linux = "x86_64-linux";
      darwin = "aarch64-darwin";
      common = { name = "platform"; builder = "/bin/sh"; };
      make = system: builtins.derivation {
        inherit system;
        inherit (common) name builder;
        args = [ "-c" "printf '%s' '${system}' > $out" ];
      };
    in {
      packages.${linux}.default = make linux;
      packages.${darwin}.default = make darwin;
    };
}
