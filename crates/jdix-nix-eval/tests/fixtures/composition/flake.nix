{
  description = "Package variants with shared derivation attributes";
  outputs = { self }:
    let
      system = "x86_64-linux";
      common = { inherit system; builder = "/bin/sh"; };
      package = { name, config ? {}, message ? config.greeting or name }:
        builtins.derivation (common // {
          inherit name;
          args = [ "-c" "printf '%s' '${message}' > $out" ];
        });
      base = { name = "hello"; };
    in {
      packages.${system} = {
        default = package base;
        french = package (base // {
          name = "bonjour";
          config.greeting = "salut";
        });
      };
    };
}
