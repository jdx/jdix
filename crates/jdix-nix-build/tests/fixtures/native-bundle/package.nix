{ system }:
builtins.derivation {
  name = "answer";
  inherit system;
  builder = "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-tool/bin/sh";
  args = [
    "-eu" "-c"
    "test ! -e /bin/sh
     test ! -e /nix/store
     printf '%s\\n' \"$(( $1 + $2 ))\" > \"$out\""
    "sh" 40 2
  ];
}
