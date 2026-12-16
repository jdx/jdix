{
  outputs = { self }: let
    system = "x86_64-linux";
  in {
    packages.${system}.default = builtins.derivation {
      name = "answer";
      inherit system;
      builder = "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-tool/bin/sh";
      args = [ "-eu" "-c" "
        test ! -e /bin/sh
        test ! -e /nix/store
        test \"$HOME\" = /homeless-shelter
        test \"$outputs\" = out
        answer=$((40 + 2))
        printf '%s\\n' \"$answer\" > \"$out\"
      " ];
    };
  };
}
