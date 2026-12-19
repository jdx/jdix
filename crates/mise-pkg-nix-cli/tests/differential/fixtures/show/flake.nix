{
  outputs = { self }:
    let
      system = "x86_64-linux";
      d = name: builtins.derivation { inherit name system; builder = "/bin/sh"; args = [ "-c" "echo > $out" ]; } // { meta.description = "desc of ${name}"; };
    in {
      packages.${system}.a = d "a-1";
      packages.aarch64-darwin.a = d "a-2";
      legacyPackages.${system}.b = d "b";
      checks.${system}.c = d "c";
      formatter.${system} = d "fmt";
      overlays.default = final: prev: { };
      nixosModules.default = { };
      nixosConfigurations = { };
      templates.default = { path = ./.; description = "a template"; };
      apps.${system}.x = { type = "app"; program = "/bin/sh"; meta.description = "app desc"; };
      hydraJobs = { };
      other = 1;
    };
}
