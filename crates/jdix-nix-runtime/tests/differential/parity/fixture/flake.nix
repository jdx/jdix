{
  description = "Parity fixture: a small real flake on pinned nixpkgs";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/dd3cfcafd3168dacca0c76edcb40f60247041ade";

  outputs =
    { self, nixpkgs }:
    let
      system = "x86_64-linux";
      # The usual flake idiom, rather than import nixpkgs { ... }.
      pkgs = nixpkgs.legacyPackages.${system};
    in
    {
      packages.${system} = {
        inherit (pkgs)
          hello jq zlib openssl sqlite curl git bash coreutils gnumake
          ripgrep fd bat fzf shfmt yq-go python3 nodejs go rustc
          ;

        default = pkgs.stdenv.mkDerivation {
          pname = "hello-parity";
          version = "1";
          # The same fixed-output source as nixpkgs' own hello package.
          src = pkgs.fetchurl {
            url = "mirror://gnu/hello/hello-2.12.3.tar.gz";
            hash = "sha256-DV9gFUOC/uELEUocNOeF2LH0kgc64tOm97FHaHs2aqA=";
          };
          dontConfigure = true;
          buildPhase = ''
            runHook preBuild
            printf 'hello from %s\n' "$pname" > greeting
            runHook postBuild
          '';
          installPhase = ''
            runHook preInstall
            install -Dm644 greeting "$out/share/hello-parity/greeting"
            install -Dm644 README "$out/share/hello-parity/README"
            runHook postInstall
          '';
        };

        script = pkgs.writeShellScriptBin "hello-parity-script" ''
          echo "hello from ${self.packages.${system}.default.pname}"
        '';

        # The other common idiom: import the input as a nixpkgs function.
        imported =
          let
            imported = import nixpkgs { inherit system; };
          in
          imported.writeShellScriptBin "hello-parity-imported" ''
            exec ${imported.hello}/bin/hello
          '';
      };
    };
}
