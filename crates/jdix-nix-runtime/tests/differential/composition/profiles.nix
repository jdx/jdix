{
  outputs = { self }:
    let
      system = "x86_64-linux";
      selected = "release";
      profiles = {
        development = { suffix = "dev"; args = [ "--optimize" "0" ]; };
        minimal = { suffix = "lean"; args = [ "--strip" ]; };
      };
      profile = profiles.${selected} or profiles.minimal;
      base = {
        inherit system;
        builder = "/never/run/this";
        args = throw "overridden";
      };
    in {
      packages.${system}.default = builtins.derivation (base // {
        name = "reporter-${profile.suffix}";
        inherit (profile) args;
      });
    };
}
