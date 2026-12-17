{
  outputs = { self }:
    let
      capabilities = [
        { system = "x86_64-linux"; feature = "threads"; }
        { system = "aarch64-darwin"; feature = "threads"; }
        { system = "x86_64-linux"; feature = "sse2"; }
        { system = "aarch64-darwin"; feature = "neon"; }
      ];
      targets = builtins.groupBy (cap: cap.system) capabilities;
      tools = [
        { name = "search"; needs = [ "threads" ]; }
        { name = "index"; needs = [ "threads" "sse2" ]; }
        { name = "render"; needs = [ "neon" ]; }
        { name = "gpu"; needs = [ "cuda" ]; }
      ];
      forTarget = system: caps:
        let
          features = builtins.catAttrs "feature" caps;
          supports = feature: builtins.any (f: f == feature) features;
          selected = builtins.partition (tool: builtins.all supports tool.needs) tools;
          package = tool: {
            name = tool.name;
            value = builtins.derivation {
              name = tool.name;
              inherit system;
              builder = "/bin/echo";
              args = features;
            };
          };
        in builtins.listToAttrs (map package selected.right);
    in {
      packages = builtins.mapAttrs forTarget targets;
    };
}
