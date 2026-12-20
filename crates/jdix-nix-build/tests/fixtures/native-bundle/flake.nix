{
  outputs = { self }: let
    system = "x86_64-linux";
  in {
    packages.${system}.default = import ./package.nix { inherit system; };
  };
}
