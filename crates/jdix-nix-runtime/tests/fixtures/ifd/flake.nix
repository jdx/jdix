{
  outputs = { self }: {
    packages.x86_64-linux.default =
      let
        generated = builtins.derivation {
          name = "mise-pkg-ifd-source";
          system = "x86_64-linux";
          builder = "/bin/sh";
          args = [ "-c" "echo ifd > $out" ];
        };
        contents = builtins.readFile generated;
      in
      builtins.derivation {
        name = "mise-pkg-ifd-fixture-${contents}";
        system = "x86_64-linux";
        builder = "/bin/sh";
        args = [ "-c" "echo mise-pkg-fixture > $out" ];
      };
  };
}
