{
  profile = "release";
  flags = [ "--strip" ];
  __functor = config: { name, system ? "x86_64-linux" }:
    builtins.derivation {
      name = "${name}-${config.profile}";
      inherit system;
      builder = "/bin/echo";
      args = [ (import ./version.nix) ] ++ config.flags;
    };
}
