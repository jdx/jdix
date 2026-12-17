{
  outputs =
    { self }:
    let
      system = "x86_64-linux";
      tool = derivation {
        inherit system;
        name = "parity-tool";
        builder = "/no-builder";
      };
      shell = name: derivation {
        inherit name system;
        builder = "/no-builder";
        nativeBuildInputs = [ tool ];
        shellHook = "exit 99";
      };
    in
    {
      devShells.${system} = {
        default = shell "parity-default";
        tools = shell "parity-tools";
      };
      packages.${system}.tools = tool;
    };
}
