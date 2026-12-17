{
  outputs = { self }:
    let
      system = "x86_64-linux";
      mk = name: attrs: derivation ({
        inherit name system;
        builder = "/never-built";
      } // attrs);
      tool = mk "local-tool" {};
    in {
      packages.${system}.default = tool;
      devShells.${system} = {
        default = self.devShells.${system}.tools;
        tools = mk "tool-shell" {
          nativeBuildInputs = [ tool ];
          shellHook = "echo inert-hook-data";
        };
        broken = throw "unused shell";
      };
    };
}
