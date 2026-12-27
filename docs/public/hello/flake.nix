{
  description = "A greeting from a flake";
  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs = { self, nixpkgs }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" "aarch64-darwin" ];
      each = f: nixpkgs.lib.genAttrs systems
        (system: f nixpkgs.legacyPackages.${system});
    in {
      packages = each (pkgs: {
        hello = pkgs.hello;
        default = pkgs.hello;
      });

      apps = each (pkgs: {
        greet = {
          type = "app";
          program = "${pkgs.hello}/bin/hello";
        };
      });

      devShells = each (pkgs: {
        default = pkgs.mkShell { packages = [ pkgs.hello ]; };
      });
    };
}
