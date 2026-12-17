{ system }:
builtins.derivation {
  name = "tool-1.2";
  inherit system;
  builder = "/bin/echo";
  args = [ "build" system ];
}
