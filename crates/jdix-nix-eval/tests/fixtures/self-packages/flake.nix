{
  outputs = inputs@{ self, ... }:
    let system = "x86_64-linux"; in {
      packages.${system} = {
        default = self.packages.${system}.tool;
        tool = import ./package.nix { inherit system; };
        current = (import ./select.nix) inputs;
        broken = throw "unrequested";
        cycle = self.packages.${system}.cycle;
        metadata = self.rev or "unknown";
      };
    };
}
