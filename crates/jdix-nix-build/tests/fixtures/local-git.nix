{
  outputs = { self }: let
    values = {
      rev = self.rev or null;
      shortRev = self.shortRev or null;
      revCount = self.revCount or null;
      lastModified = self.lastModified or null;
      lastModifiedDate = self.lastModifiedDate or null;
      dirtyRev = self.dirtyRev or null;
      dirtyShortRev = self.dirtyShortRev or null;
      submodules = self.submodules or null;
      infoRev = self.sourceInfo.rev or null;
      infoShortRev = self.sourceInfo.shortRev or null;
      infoDirtyRev = self.sourceInfo.dirtyRev or null;
      infoDirtyShortRev = self.sourceInfo.dirtyShortRev or null;
      infoCount = self.sourceInfo.revCount or null;
      infoModified = self.sourceInfo.lastModified or null;
      infoModifiedDate = self.sourceInfo.lastModifiedDate or null;
      infoSubmodules = self.sourceInfo.submodules or null;
      selectedPath = self.outPath;
      rootPath = self.sourceInfo.outPath;
      narHash = self.narHash;
    };
  in {
    inherit values;
    packages.x86_64-linux.default = derivation {
      name = "revision-fixture";
      system = "x86_64-linux";
      builder = "/ignore";
      metadata = builtins.toJSON values;
    };
  };
}
