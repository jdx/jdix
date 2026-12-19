#!/usr/bin/env bash
# Runs inside a container. SIDE is nix or jdix; both see the same /work.
set -u
export HOME=/root USER=root LC_ALL=C.UTF-8 TZ=UTC
# Root-owned copies: Git refuses repositories that another user owns.
cp -a /fixtures /work && chown -R root:root /work
trap 'chown -R "$HOST_ID" /results /cache' EXIT
if [ "$SIDE" = jdix ]; then
  ln -sf /usr/local/bin/jdix /usr/local/bin/nix
  export JDIX_ROOT=/root/.jdix
  chmod 700 /root
  export NIX_CONFIG="extra-substituters = file:///cache
extra-trusted-public-keys = $(cat /cache/key.pub)"
else
  export NIX_CONFIG="experimental-features = nix-command flakes"
  # Build the synthetic packages and publish them, signed, for jdix.
  (cd /work/sx && nix key generate-secret --key-name differential-1 > /cache/key \
    && nix key convert-secret-to-public < /cache/key > /cache/key.pub \
    && nix build --no-link .#hello .#fail '.#multi^*' \
    && nix copy --to 'file:///cache?compression=none&secret-key=/cache/key' \
         .#hello .#fail '.#multi^*') > /results/prepare.log 2>&1 \
    || { echo "preparing the cache failed:"; cat /results/prepare.log; exit 1; }
  rm -f /results/prepare.log
  export NIX_CONFIG="$NIX_CONFIG
extra-substituters = file:///cache
extra-trusted-public-keys = $(cat /cache/key.pub)"
fi
shopt -s extglob
export GIT_AUTHOR_DATE=2026-12-19T19:14:45Z GIT_COMMITTER_DATE=2026-12-19T19:14:45Z
git config --global user.email t@example.invalid
git config --global user.name t
n=0
case_() { # name cwd command
  local name=$1 cwd=$2; shift 2
  n=$((n+1))
  if [ -n "${FILTER:-}" ] && ! [[ $name =~ $FILTER ]]; then return; fi
  local dir; dir=$(printf '/results/%03d-%s' "$n" "$name"); mkdir -p "$dir"
  printf '%s\n' "$*" > "$dir/cmd"
  (cd "$cwd" && eval "$*") > "$dir/stdout" 2> "$dir/stderr" < /dev/null
  echo $? > "$dir/exit"
}
step() { (eval "$*") >/dev/null 2>&1 || true; }
. /harness/cases.sh
