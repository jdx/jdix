{
  description = "Synthetic jq derivation fixture for mise-pkg-nix-build";

  inputs = { };

  outputs = { self }:
    let
      system = "x86_64-linux";
      pkgs = import ./nixpkgs { inherit system; };
      jq = pkgs.jq.bin;
    in
    {
      packages.${system}.default = builtins.derivation {
        name = "mise-pkg-answer";
        inherit system;
        builder = "${pkgs.bashNonInteractive}/bin/bash";
        args = [
          "-eu"
          "-c"
          ''
            [[ ! -e /nix && ! -e /usr && ! -e /etc/passwd ]]
            [[ -z "''${TEST_SECRET+x}" ]]
            [[ ! -w "${jq}/bin/jq" ]]
            [[ -w "$NIX_BUILD_TOP" ]]

            answer=$(printf '%s\n' '{"a":40,"b":2}' | ${jq}/bin/jq -r '.a + .b')
            [[ "$answer" == 42 ]]

            ${jq}/bin/jq -n \
              --argjson answer "$answer" \
              --arg output "$out" \
              --arg jq "${jq}/bin/jq" \
              '{answer: $answer, output: $output, jq: $jq}' > "$out"
          ''
        ];
      };
    };
}
