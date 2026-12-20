{
  outputs = { self }:
    let
      system = "x86_64-linux";
      package = request@{ name, release ? false, debug ? false, features ? [] }:
        assert debug -> !release;
        let
          supported = feature:
            (feature.enabled or true)
            && (!(feature ? system) || feature.system == system);
          flags = map (f: "--enable-${f.name}") (builtins.filter supported features);
        in builtins.derivation {
          inherit name system;
          builder = "/bin/echo";
          args = flags ++ (if release && !(request ? debug) then [ "--strip" ] else []);
        };
    in {
      packages.${system} = {
        default = package {
          name = "editor";
          release = true;
          features = [
            { name = "history"; }
            { name = "linux"; inherit system; }
            { name = throw "foreign"; system = "aarch64-darwin"; }
            { enabled = false; system = throw "disabled"; }
          ];
        };
        invalid = package { name = "bad"; release = true; debug = true; };
      };
    };
}
