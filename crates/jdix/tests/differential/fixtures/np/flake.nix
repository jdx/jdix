{
  description = "jdix nixpkgs fixture";
  inputs.nixpkgs.url = "github:NixOS/nixpkgs/dd3cfcafd3168dacca0c76edcb40f60247041ade";
  outputs = { self, nixpkgs }:
    let pkgs = nixpkgs.legacyPackages.x86_64-linux;
    in {
      packages.x86_64-linux.default = pkgs.hello;
      devShells.x86_64-linux.default = pkgs.mkShell {
        packages = [ pkgs.hello ];
        FOO = "bar baz";
        QUOTED = "it's \"q\" $x";
        shellHook = ''
          echo hook-ran >&2
          export HOOKED=1
        '';
      };
    };
}
