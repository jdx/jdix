{
  outputs = { self }:
    let
      manifest = builtins.fromJSON ''
        {
          "x86_64-linux": {
            "search": { "version": "1.2", "args": ["--fast"] },
            "index": { "version": "2", "args": [] }
          },
          "aarch64-darwin": {
            "search": { "version": "1.2", "args": ["--portable"] },
            "render": { "version": "3", "args": ["--color", "auto"] }
          }
        }
      '';
      package = system: name: metadata: builtins.derivation {
        name = name + "-" + metadata.version;
        inherit system;
        builder = "/bin/echo";
        inherit (metadata) args;
      };
    in {
      packages = builtins.mapAttrs (system: builtins.mapAttrs (package system)) manifest;
    };
}
