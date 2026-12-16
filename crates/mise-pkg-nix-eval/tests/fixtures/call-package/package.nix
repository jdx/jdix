{ system, version, label ? "demo-${version}", unused ? throw "unused default" }:
builtins.derivation {
  name = label;
  inherit system;
  builder = "/bin/echo";
  args = [ "build" label ];
}
