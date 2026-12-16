{
  outputs = { self }: {
    packages.x86_64-linux.default = builtins.derivation {
      name = "mise-pkg-simple-fixture";
      system = "x86_64-linux";
      builder = "/bin/sh";
      args = [ "-c" "echo mise-pkg-fixture > $out" ];
    };
    packages.x86_64-linux.fixed = builtins.derivation {
      name = "mise-pkg-fixed";
      system = "builtin";
      builder = "builtin:fetchurl";
      url = "https://example.invalid/empty";
      outputHashMode = "flat";
      outputHashAlgo = "sha256";
      outputHash = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
    };
  };
}
