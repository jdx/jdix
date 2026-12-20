{
  outputs = { self }: {
    packages.x86_64-linux.default = import ./package.nix {
      system = "x86_64-linux";
      version = "1.2.3";
      unused = throw "unused input was evaluated";
    };
    packages.x86_64-linux.other = import ./missing.nix;
  };
}
