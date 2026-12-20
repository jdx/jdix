{
  outputs = { self }:
    let
      versions = builtins.fromJSON (builtins.readFile ./versions.json);
      parts = key: builtins.splitVersion versions.${key};
      major = key: builtins.elemAt (parts key) 0;
      selected = builtins.filter (key: major key == "2") (builtins.attrNames versions);
    in {
      packages.x86_64-linux = builtins.listToAttrs (map (key: {
        name = key;
        value = builtins.derivation {
          name = key + "-" + versions.${key};
          builder = "/bin/echo";
          system = "x86_64-linux";
          args = [ "--major" (major key) "--components" ] ++ parts key;
        };
      }) selected);
    };
}
