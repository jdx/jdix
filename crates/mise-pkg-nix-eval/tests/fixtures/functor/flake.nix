{
  outputs = { self }:
    let
      build = import ./lib;
      debug = build // { profile = "debug"; flags = [ "--symbols" ]; };
    in {
      packages.x86_64-linux = {
        default = build { name = "search"; };
        debug = debug { name = "search"; };
      };
    };
}
