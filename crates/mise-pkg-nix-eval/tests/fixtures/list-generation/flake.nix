{
  outputs = { self }:
    let
      shards = builtins.genList (i: i + 1) 3;
      flags = builtins.concatMap (n: [ "--shard" (toString n) ]) shards;
    in {
      packages.x86_64-linux.default = builtins.derivation {
        name = "sharded-job";
        system = "x86_64-linux";
        builder = "/bin/echo";
        args = [ "build" ] ++ flags;
      };
    };
}
