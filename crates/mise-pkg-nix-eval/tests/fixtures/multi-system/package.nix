{ system, arch, version ? "1" }:
builtins.derivation {
  name = "tool-${version}-${arch}";
  inherit system;
  builder = "/bin/echo";
  args = [ "--target" system "--arch" arch ];
}
