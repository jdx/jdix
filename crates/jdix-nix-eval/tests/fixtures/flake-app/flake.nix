{
  outputs = { self }:
    let
      system = "x86_64-linux";
      mk = name: derivation {
        inherit name system;
        builder = "/never-built";
      };
      data = mk "sample-data";
      tool = derivation {
        name = "my-tool-3.4";
        inherit system data;
        builder = "/never-built";
      };
    in {
      apps.${system} = {
        default = self.apps.${system}.inspect;
        inspect = {
          type = "app";
          program = "${tool}/libexec/inspect";
        };
        unused = throw "not selected";
      };
      packages.${system} = {
        default = throw "not selected";
        tool = tool;
        custom = tool // { pname = "override"; };
        main = tool // { meta.mainProgram = "chosen"; pname = throw "unused"; };
      };
    };
}
