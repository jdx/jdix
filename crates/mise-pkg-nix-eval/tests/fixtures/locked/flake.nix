{
  description = "Offline package plan";
  outputs = { self }:
    let
      release = "2.4";
      tool = "sample-${release}";
      flags = [ "-c" ];
    in {
      packages.x86_64-linux.default = builtins.derivation {
        name = tool;
        system = "x86_64-linux";
        builder = "/bin/sh";
        args = flags ++ [ "printf '%s' '${tool}' > $out" ];
      };
      packages.x86_64-linux.other = throw "unselected";
    };
}
