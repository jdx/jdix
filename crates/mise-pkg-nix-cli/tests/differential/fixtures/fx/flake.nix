{
  description = "jdix observation fixture";
  inputs.dep.url = "git+file:///work/dep";
  outputs = { self, dep }:
    let
      system = "x86_64-linux";
      mk = name: script: builtins.derivation {
        inherit name system;
        builder = "/bin/sh";
        args = [ "-c" script ];
        PATH = "/root/.nix-profile/bin";
      };
      hello = mk "hello-1.0" ''
        mkdir -p $out/bin
        printf '#!/bin/sh\necho "hello $*"\n' > $out/bin/hello
        chmod +x $out/bin/hello
      '';
    in {
      packages.${system} = {
        default = hello;
        inherit hello;
        multi = builtins.derivation {
          name = "multi";
          inherit system;
          builder = "/bin/sh";
          outputs = [ "out" "dev" ];
          PATH = "/root/.nix-profile/bin";
          args = [ "-c" "echo out > $out; echo dev > $dev" ];
        };
        broken = mk "broken" "echo building broken; echo oops >&2; exit 1";
        fail = mk "fail" ''
          mkdir -p $out/bin
          printf '#!/bin/sh\nexit 3\n' > $out/bin/fail
          chmod +x $out/bin/fail
        '';
      };
      apps.${system} = {
        default = { type = "app"; program = "${hello}/bin/hello"; };
        fail = { type = "app"; program = "${self.packages.${system}.fail}/bin/fail"; };
      };
      devShells.${system}.default = builtins.derivation {
        name = "shell";
        inherit system;
        builder = "/root/.nix-profile/bin/bash";
        args = [ "-c" "echo > $out" ];
        PATH = "/root/.nix-profile/bin";
        FOO = "bar baz";
        MULTI = "line1\nline2";
        shellHook = "echo hook-ran";
      };
      lib = {
        answer = 42;
        greeting = "hi";
        set = { a = 1; b = [ true null "x" ]; };
        dep = dep.lib.value;
      };
    };
}
