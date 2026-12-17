{
  outputs = { self }: {
    lib.version = "1";
    legacyPackages.x86_64-linux = import ./. { system = "x86_64-linux"; };
    revision = self.shortRev;
  };
}
