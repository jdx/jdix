{ system, config ? { } }:
let
  mk = name: script: extra: derivation ({
    inherit name system;
    builder = "/bin/sh";
    args = [ "-c" script ];
  } // extra);
in rec {
  hello = mk "hello" "echo hello > $out" { };
  setup = mk "setup" "cp ${./setup.sh} $out" { };
  greet = mk "greet" "${hello} > $out" { inherit setup; data = ./data; };
  fetched = derivation {
    name = "fetched.txt";
    inherit system;
    builder = "builtin:fetchurl";
    url = "https://example.invalid/fetched.txt";
    outputHash = "sha256-47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU=";
    outputHashMode = "flat";
  };
  structured = mk "structured" "true" {
    __structuredAttrs = true;
    outputs = [ "out" "doc" ];
    deps = [ hello fetched ];
    flags = { strip = true; level = 2; };
  };
}
