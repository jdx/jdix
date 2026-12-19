#!/usr/bin/env bats

setup() {
  bats_require_minimum_version 1.12.0
  export NO_COLOR=1
  local target="${CARGO_TARGET_DIR:-target}"
  local bin
  bin=$(cd "$target/${CARGO_BUILD_TARGET:+$CARGO_BUILD_TARGET/}debug" && pwd)
  cli="$bin/mise-pkg"
  "$bin/examples/bats_index"
  cd "$BATS_TEST_TMPDIR/lookup fixtures" || return 1
  index="$PWD/local index"
  key="$PWD/trusted key"
  lookup=("$cli" lookup jq 1.8.2 --system x86_64-linux --output bin --index "$index" --key "$key" --now 150)
}

# A successful downstream consumer must not hide a lookup error or receive
# diagnostic bytes. Check the file too, since Bash strips trailing newlines.
reject_lookup() {
  run -1 --separate-stderr bats_pipe "${lookup[@]}" \| tee received
  [[ -f received && ! -s received ]]
  [[ "$stderr" == "mise-pkg: "*"$1"* ]]
}

@test "signed lookup handles spaces and pipes exactly one store path" {
  printf '%s\n' /nix/store/m3y7hqmy20nd1ps6qy8410a326255bf0-jq-1.8.2-bin > expected
  run -0 --separate-stderr bats_pipe "${lookup[@]}" \| cmp expected -
  [ -z "$stderr" ]
}

@test "unknown flags and extra positional arguments are usage errors before any file reads" {
  rm "$key"
  for arg in --unknown unexpected; do
    run -2 --separate-stderr "${lookup[@]}" "$arg"
    [ -z "$output" ]
    [[ "$stderr" == *"$arg"* ]]
    [[ "$stderr" == *"Usage: mise-pkg lookup"* ]]
  done
}

@test "unsupported completion shells cannot feed diagnostics into a shell" {
  run -1 --separate-stderr bats_pipe "$cli" completion nonexistent \| tee received
  [[ -f received && ! -s received ]]
  [[ "$stderr" == *"unsupported shell"* ]]
}

@test "missing files identify the exact path, even when it contains spaces" {
  rm "$key"
  reject_lookup "$key"
  mv "other key" "$key"
  rm "$index/snapshot.sig"
  reject_lookup "$index/snapshot.sig"
}

@test "short raw public keys and signatures are rejected before verification" {
  cp "$key" valid
  printf short > "$key"
  reject_lookup "32-byte public key"
  mv valid "$key"
  printf short > "$index/snapshot.sig"
  reject_lookup "64-byte signature"
}

@test "a trailing byte exceeds the key and signature limits" {
  cp "$key" valid
  printf '\n' >> "$key"
  reject_lookup "$key exceeds 32 bytes"
  mv valid "$key"
  printf '\n' >> "$index/snapshot.sig"
  reject_lookup "$index/snapshot.sig exceeds 64 bytes"
}

@test "oversized root, bucket and shard report the offending file" {
  local bucket shard
  bucket=$(grep -l '"jq"' "$index"/buckets/*)
  shard=$(echo "$index"/shards/*)
  # Deepest first: each oversized file stays in place for the next lookup.
  for entry in "$shard:4194304" "$bucket:1048576" "$index/root.json:32768"; do
    local file=${entry%:*} limit=${entry##*:}
    dd if=/dev/zero of="$file" bs=1 count=1 seek="$limit" 2>/dev/null
    reject_lookup "$file exceeds $limit bytes"
  done
}

@test "malformed JSON is diagnosed only after authentication" {
  mv malformed.json "$index/snapshot.json"
  reject_lookup "signature"
  mv malformed.sig "$index/snapshot.sig"
  reject_lookup "invalid snapshot"
}

@test "the signed snapshot binds the root, bucket and shard by digest" {
  for file in "$index/root.json" "$index"/buckets/* "$index"/shards/*; do
    cp "$file" saved
    printf ' ' >> "$file"
    if [[ $file != */buckets/* ]] || grep -q '"jq"' saved; then
      reject_lookup "SHA-256 mismatch"
    fi
    mv saved "$file"
  done
}

@test "an expired snapshot cannot authorize the index" {
  lookup=("${lookup[@]:0:${#lookup[@]}-1}" 200)
  reject_lookup "validity window"
}

@test "an unrelated public key cannot authorize the index" {
  mv "other key" "$key"
  reject_lookup "signature"
}

@test "catalog stage and verify agree on the signed checkpoint" {
  local fixture="$BATS_TEST_DIRNAME/../tests/fixtures/jq-1.8.2"
  head -c 32 /dev/zero > seed.raw
  cp "$fixture/resolution.json" "resolution row.json"

  run -0 --separate-stderr "$cli" catalog stage-install "staged catalog" 1 100 200 "$fixture/cache" "resolution row.json" < seed.raw
  [ -z "$stderr" ]
  [[ "$output" =~ ^1:[0-9a-f]{64}$ ]]
  local checkpoint="$output"

  run -0 --separate-stderr "$cli" catalog verify "staged catalog/catalog" "staged catalog/public.key" 150 "$checkpoint"
  [ -z "$stderr" ]
  [ "$output" = "$checkpoint" ]
}

@test "catalog validates typed and required arguments before dispatch" {
  run -2 --separate-stderr "$cli" catalog stage-install dest 1 100 200 cache
  [ -z "$output" ]
  [[ "$stderr" == *"<ROWS>"* ]]
  [[ "$stderr" == *"Usage: mise-pkg catalog stage-install"* ]]

  run -2 --separate-stderr "$cli" catalog verify catalog key invalid new
  [ -z "$output" ]
  [[ "$stderr" == *"invalid value 'invalid'"* ]]

  run -2 --separate-stderr "$cli" catalog discover --approved approved.json
  [ -z "$output" ]
  [[ "$stderr" == *"--output"* ]]
}
