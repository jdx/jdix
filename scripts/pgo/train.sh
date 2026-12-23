#!/usr/bin/env bash
# Evaluate the Nix code beside this script with the given jdix binary, so a
# profiler can record what an evaluation spends its time on.
#
# Runs offline in a temporary home. The caller configures the profiler, for
# example by setting LLVM_PROFILE_FILE.
#
# Keep this compatible with macOS's Bash 3.2.
set -euo pipefail

if (($# != 1)) || [[ ! -x $1 ]]; then
  echo "usage: $0 <jdix-binary>" >&2
  exit 1
fi
bin=$(cd "$(dirname "$1")" && pwd)/$(basename "$1")
source_dir=$(cd "$(dirname "$0")" && pwd)

work=$(mktemp -d "${TMPDIR:-/tmp}/jdix-train.XXXXXX")
trap 'rm -rf "$work"' EXIT
mkdir -p "$work/home" "$work/flake/pkgs"
cp "$source_dir"/*.nix "$work/flake/"

# Many small package files, so that reading and parsing get their real share.
for ((i = 0; i < 240; i++)); do
  dep=$((i / 2))
  other=$((i / 3))
  cat > "$work/flake/pkgs/pkg$i.nix" <<NIX
# Package $i. A comment, because real packages have them.
{
  lib,
  mkDerivation,
  fetchurl,
  platform,
  base,
  pkg$dep,
  pkg${other}x ? null,
  enableShared ? true,
  enableTests ? !platform.isDarwin,
}:

mkDerivation rec {
  pname = "package-$i";
  version = "1.$i.$((i % 7))";

  src = fetchurl {
    url = "https://example.org/releases/\${pname}-\${version}.tar.gz";
    hash = "$(printf '%064x' "$((i + 1))")";
  };

  outputs = [
    "out"
    "dev"
  ];

  nativeBuildInputs = [ base ];
  buildInputs = [ base ]$([[ $dep == "$i" ]] || echo " ++ lib.optional enableShared pkg$dep");

  flags = [
    "--prefix=/usr"
    "--with-name=\${lib.escapeShellArg "it's \${pname}"}"
    (if enableShared then "--enable-shared" else "--disable-shared")
  ]
  ++ lib.optionals (lib.versionAtLeast version "1.$((i / 2))") [ "--new" ]
  ++ lib.optional enableTests "--enable-tests";

  env.CFLAGS = "-O2 -DVERSION=\"\${version}\"";

  postInstall = ''
    # Install the extra files.
    mkdir -p \$out/share/\${pname} \$dev/lib/pkgconfig
    for f in *.txt; do
      cp "\$f" "\$out/share/\${pname}/''\${f%.txt}"
    done
    substituteInPlace \$dev/lib/pkgconfig/\${pname}.pc \\
      --replace-fail "@version@" "\${version}"
  ''
  + lib.optionalString platform.isLinux ''
    patchelf --set-rpath \$out/lib \$out/bin/\${pname}
  '';

  meta = {
    description = "Package number $i";
    homepage = "https://example.org/\${pname}";
    license = [ "mit" ];
    platforms = [
      "x86_64-linux"
      "aarch64-linux"
      "aarch64-darwin"
    ];
  };
}
NIX
done

run() {
  env -i PATH="$PATH" HOME="$work/home" TMPDIR="$work" \
    LLVM_PROFILE_FILE="${LLVM_PROFILE_FILE:-}" "$bin" "$@"
}

run --version > /dev/null
run --help > /dev/null
for system in x86_64-linux aarch64-linux aarch64-darwin; do
  run eval --offline --raw "path:$work/flake#packages.$system.all.drvPath" > /dev/null
  run eval --offline --raw "path:$work/flake#packages.$system.system.drvPath" > /dev/null
done
# Fails the build if the workload stops evaluating.
run eval --offline --raw "path:$work/flake#training"
echo
