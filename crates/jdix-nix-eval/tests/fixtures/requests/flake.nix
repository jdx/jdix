{
  outputs = { self }:
    let
      systems = [ "x86_64-linux" "aarch64-darwin" ];
      build = system: request@{ name, mode ? "release", features ? [] }:
        let
          enabled = builtins.filter (f: f.enabled) features;
          labels = map (f: f.name) enabled;
          source = if request ? mode then "caller" else "preset";
          metadata = { inherit system mode; };
          banner = with metadata; ''
            target=${system}
            profile=${mode} (${source})
          '';
        in builtins.derivation {
          name = "${name}-${mode}";
          inherit system;
          builder = "/bin/echo";
          args = [ banner (builtins.concatStringsSep "," labels) ]
            ++ (if mode == "release" then [ "--strip" ] else []);
        };
      packagesFor = system: {
        name = system;
        value = {
          default = build system {
            name = "search";
            features = [
              { enabled = true; name = "index"; }
              { enabled = false; name = throw "unselected"; }
              { enabled = true; name = "tls"; }
            ];
          };
          debug = build system { name = "search"; mode = "debug"; };
        };
      };
    in {
      packages = builtins.listToAttrs (map packagesFor systems);
    };
}
