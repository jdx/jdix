{
  inputs.nixpkgs.url = "github:example/pkgs";
  outputs = { self, nixpkgs }: {
    packages.x86_64-linux.default = nixpkgs.legacyPackages.x86_64-linux.greet;
    packages.x86_64-linux.imported = (import nixpkgs { system = "x86_64-linux"; }).greet;
    packages.x86_64-linux.structured = nixpkgs.legacyPackages.x86_64-linux.structured;
    legacyPackages.x86_64-linux.hello = nixpkgs.legacyPackages.x86_64-linux.hello;
    packages.x86_64-linux.meta = derivation {
      name = "meta";
      system = "x86_64-linux";
      builder = "/bin/sh";
      args = [ nixpkgs.rev nixpkgs.shortRev nixpkgs.lastModifiedDate nixpkgs.revision
               (toString nixpkgs.lastModified) nixpkgs.narHash self.narHash ];
      src = self;
    };
  };
}
