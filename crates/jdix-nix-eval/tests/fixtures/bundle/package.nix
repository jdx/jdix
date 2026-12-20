{ system, version, ... }:
let
  label = "tiny-${version}";
in
builtins.derivation {
  name = label;
  inherit system;
  builder = "/bin/echo";
  args = [ "build ${label}" ];
}
