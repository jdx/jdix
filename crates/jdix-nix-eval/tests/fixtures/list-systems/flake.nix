{
  outputs = { self }:
    let
      forSystems = systems: make:
        if systems == [] then {}
        else let system = builtins.head systems; in
          { ${system} = make system; } // forSystems (builtins.tail systems) make;
      commands = {
        x86_64-linux = [ "/bin/echo" "--arch" "amd64" ];
        aarch64-darwin = [ "/bin/echo" "--arch" "arm64" ];
      };
      package = system: profile:
        let command = commands.${system}; in
        builtins.derivation {
          name = "search-${profile}";
          inherit system;
          builder = builtins.head command;
          args = builtins.tail command ++ [ "--profile" profile ];
        };
    in {
      packages = forSystems [ "x86_64-linux" "aarch64-darwin" "unused" ] (system: {
        default = package system "release";
        debug = package system "debug";
      });
    };
}
