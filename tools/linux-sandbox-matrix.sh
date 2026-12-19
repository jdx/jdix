#!/usr/bin/env bash
# Local-only: record which mise Nix operations work in Linux environments
# that restrict unprivileged user namespaces, and the error a user sees.
#
#   bash tools/linux-sandbox-matrix.sh MISE_BIN [WORK]
#
# MISE_BIN is a mise built with mise-pkg (the Nix stack). WORK holds the
# homes, stores and logs (default /tmp/lsm, kept short so relocated store
# paths fit the private prefix). It must be absent or a directory this user
# owns that no one else can write, and is locked for the run. Results go to
# WORK/results.tsv and WORK/results.md.
#
# ENVS picks the environments (default: every one this host can run):
#   host        this host as it is (on Ubuntu 23.10+ that includes the
#               AppArmor userns restriction and whatever bwrap profile the
#               apparmor package ships)
#   userns-off  inside a Bubblewrap with --disable-userns, which makes any
#               further user namespace fail with ENOSPC, as on a host with
#               user.max_user_namespaces=0 (a simulation; needs a host whose
#               /usr/bin/bwrap works, and assumes a merged /usr)
#   docker-user Docker, default seccomp and AppArmor, --user $(id -u)
#   docker-root Docker, default seccomp and AppArmor, as root
#   podman      rootless Podman, default profile, --userns=keep-id
# Container images come from MATRIX_IMAGE (default ubuntu:26.04, whose glibc
# runs a mise built on Ubuntu 26.04) with bubblewrap, git and CA
# certificates added, and MISE_BIN copied in. Container rows mount no host
# directory: each keeps its state in a named volume. The image and volumes
# are named for this run and removed when it exits, even if interrupted.
#
# The probe section runs the exact namespace request a build makes with
# /usr/bin/bwrap and with a copy of it at another path. On Ubuntu that copy
# shows what an unprofiled bwrap gets under
# kernel.apparmor_restrict_unprivileged_userns=1, as on Ubuntu 24.04, which
# ships no bwrap profile.
#
# The fixture flake pins the nixpkgs revision of mise's e2e tests. Every
# output except packages.local is in cache.nixos.org. The operations
# download and run jq and hello from that cache, and build one shell script
# locally. Run it on a test machine, never in CI.
set -uo pipefail
umask 022

die() {
	echo "$0: $*" >&2
	exit 1
}

mise_bin=$(realpath "${1:?usage: $0 MISE_BIN [WORK]}")
work=${2:-/tmp/lsm}
# WORK, especially the default under /tmp, may have been created by another
# user: its bin directory goes first on PATH. Use it only if it is a real
# directory this user owns that no one else can write.
if [[ ! -e $work && ! -L $work ]]; then
	mkdir -m 755 "$work" || die "can't create $work"
fi
[[ -d $work && ! -L $work ]] || die "$work is not a directory"
[[ $(stat -c %u "$work") == "$(id -u)" ]] || die "$work belongs to another user"
((8#$(stat -c %a "$work") & 8#022)) && die "$work is writable by others"
work=$(realpath "$work")
# One run per WORK: two would reset each other's fixtures and results.
exec 9>"$work/.lock"
flock -n 9 || die "another run is using $work"
# A report from an earlier run must not sit beside this run's partial
# results; this run's is written only once every environment has run.
rm -f "$work/results.md"
image=${MATRIX_IMAGE:-ubuntu:26.04}
system=$(uname -m)-linux
results=$work/results.tsv
# Every environment runs this copy as `mise`, whatever MISE_BIN is called.
# Copy it out first: MISE_BIN may be a previous run's WORK/bin/mise.
staged=$work/.mise-staged
rm -f "$staged"
cp "$mise_bin" "$staged" || die "can't copy $mise_bin"
rm -rf "${work:?}/bin"
mkdir -m 755 "$work/bin"
mv "$staged" "$work/bin/mise"
chmod 755 "$work/bin/mise"
mise_bin=$work/bin/mise

have() { command -v "$1" >/dev/null 2>&1; }

default_envs() {
	local envs=host
	[[ -x /usr/bin/bwrap ]] && /usr/bin/bwrap --unshare-user --disable-userns \
		--dev-bind / / -- true 2>/dev/null && envs+=" userns-off"
	have docker && docker info >/dev/null 2>&1 && envs+=" docker-user docker-root"
	have podman && podman info >/dev/null 2>&1 && envs+=" podman"
	echo "$envs"
}
envs=${ENVS:-$(default_envs)}

fixture() {
	local dir=$1
	mkdir -p "$dir/flake" "$dir/pkgs" "$dir/empty"
	sed "s/SYSTEM/$system/g" >"$dir/flake/flake.nix" <<'NIX'
{
  inputs.nixpkgs.url = "github:NixOS/nixpkgs/dd3cfcafd3168dacca0c76edcb40f60247041ade";
  outputs = { self, nixpkgs }:
    let pkgs = nixpkgs.legacyPackages.SYSTEM;
    in {
      packages.SYSTEM = {
        tool = pkgs.jq;
        # Not in any cache: needs a local, sandboxed build.
        local = pkgs.writeShellScriptBin "matrix-local" "echo matrix-local-ok";
      };
      apps.SYSTEM.jq = { type = "app"; program = "${pkgs.jq}/bin/jq"; };
      devShells.SYSTEM.ci = pkgs.mkShell { packages = [ pkgs.hello ]; };
    };
}
NIX
	cat >"$dir/flake/flake.lock" <<'JSON'
{
  "nodes": {
    "nixpkgs": {
      "locked": {
        "lastModified": 1796288735,
        "narHash": "sha256-T8KUB70oTLD9fjeCP0yS2gNVD4FiVTParnFUtZy42oI=",
        "owner": "NixOS",
        "repo": "nixpkgs",
        "rev": "dd3cfcafd3168dacca0c76edcb40f60247041ade",
        "type": "github"
      },
      "original": {
        "owner": "NixOS",
        "repo": "nixpkgs",
        "rev": "dd3cfcafd3168dacca0c76edcb40f60247041ade",
        "type": "github"
      }
    },
    "root": { "inputs": { "nixpkgs": "nixpkgs" } }
  },
  "root": "root",
  "version": 7
}
JSON
	git -C "$dir/flake" init -q
	git -C "$dir/flake" add flake.nix flake.lock
	git -C "$dir/flake" -c user.name=matrix -c user.email=matrix@example.invalid \
		commit -q -m flake
	cat >"$dir/pkgs/mise.toml" <<'TOML'
[settings]
lockfile = true

[packages]
"nix:zlib" = "*"
TOML
}

# This run's image and volumes, named for it alone, so concurrent runs
# can't remove or replace each other's. The tag doesn't depend on
# MATRIX_IMAGE, which may be a digest reference.
run_id=$(date +%s)-$$
image_tag=mise-pkg-matrix-run:$run_id
# Engines this run built its image with, and those it may have left one
# in, which cleanup covers even if the build failed partway.
built_images=""
image_engines=""
created_volumes=""
# Setup containers, removed before their volumes, which they would keep.
created_containers=""

# Remove this run's containers, volumes and images on any exit. The base
# image stays.
cleanup() {
	local item engine
	# Anything still there that can't be removed is named, so it can be
	# removed by hand.
	for item in $created_containers; do
		engine=${item%%/*}
		"$engine" container inspect "${item#*/}" >/dev/null 2>&1 || continue
		"$engine" rm -f "${item#*/}" >/dev/null 2>&1 ||
			echo "$0: could not remove $engine container ${item#*/}" >&2
	done
	for item in $created_volumes; do
		engine=${item%%/*}
		"$engine" volume inspect "${item#*/}" >/dev/null 2>&1 || continue
		"$engine" volume rm -f "${item#*/}" >/dev/null 2>&1 ||
			echo "$0: could not remove $engine volume ${item#*/}" >&2
	done
	for item in $image_engines; do
		"$item" image inspect "$image_tag" >/dev/null 2>&1 || continue
		"$item" rmi -f "$image_tag" >/dev/null 2>&1 ||
			echo "$0: could not remove $item image $image_tag" >&2
	done
	rm -rf "$work/image"
}
trap cleanup EXIT
trap 'exit 130' INT TERM

# build_image ENGINE: build this run's matrix image once: MATRIX_IMAGE with
# bubblewrap, git and CA certificates, and the mise binary copied in. The
# build context is the only way the binary reaches a container. Call it in
# the main shell, which records what to remove at the end.
build_image() {
	[[ " $built_images " == *" $1 "* ]] && return
	local context=$work/image
	rm -rf "$context"
	mkdir -p "$context"
	cp "$mise_bin" "$context/mise"
	printf 'FROM %s\nRUN apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends bubblewrap ca-certificates git && rm -rf /var/lib/apt/lists/*\nCOPY mise /opt/mise-bin/mise\n' \
		"$image" >"$context/Dockerfile"
	image_engines+=" $1"
	"$1" build -q -t "$image_tag" "$context" >/dev/null || return 1
	rm -rf "$context"
	built_images+=" $1"
}

# Container rows keep their homes, stores and fixture in a named volume at
# /lsm, owned by the container's user. No host directory is mounted.
volume() { echo "mise-pkg-matrix-$run_id-$1"; }

# in_env ENV DIR HOME CWD LOG COMMAND...: run COMMAND in ENV with a clean
# environment. stdout and stderr go to LOG.out and LOG.err.
in_env() {
	local env=$1 dir=$2 home=$3 cwd=$4 log=$5 nix_root=$2/root
	shift 5
	# Containers see the env's volume at /lsm and the binary in the image.
	local bin_dir=$work/bin
	if [[ $env != host && $env != userns-off ]]; then
		cwd=/lsm${cwd#"$dir"} dir=/lsm home=/lsm/home nix_root=/lsm/root
		bin_dir=/opt/mise-bin
	fi
	local -a vars=(
		"HOME=$home" "PATH=$bin_dir:/usr/bin:/bin" "LANG=C.UTF-8" "TERM=dumb"
		"MISE_EXPERIMENTAL=1" "MISE_YES=1" "MISE_TRUSTED_CONFIG_PATHS=$dir"
		"MISE_CEILING_PATHS=$dir" "MISE_NIX_ROOT=$nix_root"
		"XDG_CONFIG_HOME=$home/.config" "XDG_CACHE_HOME=$home/.cache"
		"XDG_DATA_HOME=$home/.local/share" "XDG_STATE_HOME=$home/.local/state"
	)
	case $env in
	host)
		(cd "$cwd" && env -i "${vars[@]}" "$@") ;;
	userns-off)
		# A fresh root owned by this user: host directories owned by root
		# show up as nobody in the namespace, which mise refuses as a parent
		# of its store. The network is the host's.
		env -i "${vars[@]}" /usr/bin/bwrap --unshare-user --disable-userns \
			--die-with-parent --ro-bind /usr /usr --ro-bind /etc /etc \
			--ro-bind-try /run/systemd/resolve /run/systemd/resolve \
			--symlink usr/bin /bin --symlink usr/sbin /sbin --symlink usr/lib /lib \
			--symlink usr/lib64 /lib64 --dev /dev --proc /proc --dir /tmp \
			--bind "$work" "$work" --ro-bind "$bin_dir" "$bin_dir" \
			--chdir "$cwd" -- "$@" ;;
	docker-user | docker-root | podman)
		local engine=docker
		local -a extra=()
		case $env in
		docker-user) extra=(--user "$(id -u):$(id -g)") ;;
		podman) engine=podman extra=(--userns=keep-id) ;;
		esac
		local e args=()
		for e in "${vars[@]}"; do args+=(-e "$e"); done
		"$engine" run --rm "${extra[@]}" -v "$(volume "$env"):/lsm" -w "$cwd" \
			"${args[@]}" "$image_tag" "$@" ;;
	esac >"$log.out" 2>"$log.err"
}

# The line a user would read first: mise's error report, else a sandbox
# message, else the last line.
first_error() {
	local plain line
	plain=$(sed -e 's/\x1b\[[0-9;]*m//g' "$1")
	# mise prints its context as "0: …" and the underlying cause last.
	line=$(grep -E '^ *[0-9]+: ' <<<"$plain" | sed -E 's/^ *[0-9]+: //' | paste -sd'|' |
		sed 's/|/: /g')
	[[ -n $line ]] || line=$(grep -m1 -E 'bwrap:|Bubblewrap|sandbox|[Ee]rror' <<<"$plain" ||
		tail -n1 <<<"$plain")
	# Mask the per-run directory and collapse whitespace for the table.
	line=${line//"$work"/WORK}
	echo "$line" | sed -e 's/|/\\|/g' |
		tr -s ' \t' ' ' | cut -c1-900
}

# op ENV DIR NAME CWD EXPECT COMMAND...: run, then require EXPECT in stdout.
op() {
	local env=$1 dir=$2 name=$3 cwd=$4 expect=$5
	shift 5
	local log=$dir/logs/$name result detail
	local -a cmd=("$@") approvals=()
	local tries=0
	while true; do
		in_env "$env" "$dir" "$dir/home" "$cwd" "$log" "${cmd[@]}" "${approvals[@]}"
		local status=$?
		if [[ $status -eq 0 ]] && grep -q -- "$expect" "$log.out"; then
			result=pass detail=""
			break
		fi
		# A local build names each dependency builder it wants approved.
		local drv
		drv=$(grep -o -m1 -- '--build-dependency [^ `'"'"']*' "$log.err" | awk '{print $2}')
		if [[ -n $drv && $tries -lt 8 ]]; then
			approvals+=(--build-dependency "$drv")
			tries=$((tries + 1))
			continue
		fi
		result=fail detail=$(first_error "$log.err")
		[[ $status -eq 0 ]] && detail="exit 0 but no '$expect' in output"
		break
	done
	[[ ${#approvals[@]} -gt 0 ]] && detail="${detail:+$detail; }approved $tries builders"
	printf '%s\t%s\t%s\t%s\n' "$env" "$name" "$result" "$detail" | tee -a "$results"
}

engine_of() { [[ $1 == podman ]] && echo podman || echo docker; }

# fill_volume ENV DIR: a fresh volume for ENV holding DIR's fixture, home and
# store directories. A Docker root row gets them owned by root, as Git
# refuses a repository another user owns; the others keep this user.
fill_volume() {
	local env=$1 dir=$2 engine vol cid d
	engine=$(engine_of "$env")
	build_image "$engine" || return 1
	vol=$(volume "$env")
	"$engine" volume create "$vol" >/dev/null || return 1
	created_volumes+=" $engine/$vol"
	# Named and recorded before it exists: a signal during create runs
	# cleanup before an ID returned by create could be recorded.
	cid=$vol-setup
	created_containers+=" $engine/$cid"
	"$engine" create --name "$cid" -v "$vol:/lsm" "$image_tag" true >/dev/null || return 1
	for d in flake pkgs empty home root; do
		if ! "$engine" cp -a "$dir/$d" "$cid:/lsm/$d" >/dev/null; then
			"$engine" rm "$cid" >/dev/null 2>&1
			return 1
		fi
	done
	"$engine" rm "$cid" >/dev/null || return 1
	if [[ $env == docker-root ]]; then
		local chown=$vol-chown
		created_containers+=" docker/$chown"
		docker run --rm --name "$chown" -v "$vol:/lsm" "$image_tag" chown -R 0:0 /lsm || return 1
	fi
}

run_env() {
	local env=$1 dir=$work/$1
	[[ ! -d $dir ]] || chmod -R u+w "$dir"
	rm -rf "$dir"
	mkdir -p "$dir/logs" "$dir/home" "$dir/root"
	chmod 700 "$dir/home" "$dir/root"
	# A fixture that failed to write would show up as the environment's
	# failure. set -e is ignored anywhere in a condition or a || list, even
	# in a subshell, so the subshell runs alone and its status is read after.
	local status
	(
		set -e
		fixture "$dir"
	)
	status=$?
	if ((status)); then
		printf '%s\t%s\t%s\t%s\n' "$env" setup fail "could not write the fixture" |
			tee -a "$results"
		return
	fi
	if [[ $env != host && $env != userns-off ]]; then
		fill_volume "$env" "$dir" || {
			printf '%s\t%s\t%s\t%s\n' "$env" setup fail "could not prepare the volume" |
				tee -a "$results"
			return
		}
	fi
	local flake=$dir/flake pkgs=$dir/pkgs
	op "$env" "$dir" a1-install-tool "$dir/empty" "jq-1.8" \
		sh -c 'mise install nix:jq@1.8.2 && mise x nix:jq@1.8.2 -- jq --version'
	op "$env" "$dir" a2-packages "$pkgs" packages-ok \
		sh -c 'mise install && mise x -- sh -c '\''test -e "${PKG_CONFIG_PATH%%:*}/zlib.pc"'\'' && echo packages-ok'
	op "$env" "$dir" b1-cached-app "$flake" "jq-1.8" mise flake run '.#jq' -- --version
	op "$env" "$dir" b2-cached-build "$flake" /root/ mise flake build '.#tool'
	op "$env" "$dir" c-local-build "$flake" /root/ mise flake build --build-local '.#local'
	printf '%s\t%s\t%s\t%s\n' "$env" d-capture-env skip \
		"DevShellPlan::capture_env (mise-pkg#480) not merged" | tee -a "$results"
	op "$env" "$dir" e1-develop "$flake" "Hello, world" mise flake develop '.#ci' -- hello
	op "$env" "$dir" e2-run-sandbox "$flake" "jq-1.8" mise flake run --sandbox '.#jq' -- --version
}

probe() {
	local -a iso=(--die-with-parent --new-session --unshare-all --unshare-user
		--uid 1000 --gid 100 --hostname localhost --cap-drop ALL --dev /dev
		--proc /proc --ro-bind-try /usr /usr --ro-bind-try /bin /bin
		--ro-bind-try /lib /lib --ro-bind-try /lib64 /lib64 --remount-ro /)
	local copy=$work/probe/bwrap out
	mkdir -p "$work/probe"
	cp /usr/bin/bwrap "$copy"
	for bin in /usr/bin/bwrap "$copy"; do
		out=$(env -i "$bin" "${iso[@]}" -- /usr/bin/true 2>&1) &&
			result=pass || result=fail
		printf 'probe\t%s\t%s\t%s\n' "${bin/$work/WORK}" "$result" "$out" | tee -a "$results"
	done
}

{
	echo "host: $(uname -srm); $(grep -m1 PRETTY_NAME /etc/os-release | cut -d= -f2-)"
	for s in kernel/apparmor_restrict_unprivileged_userns kernel/unprivileged_userns_clone \
		user/max_user_namespaces; do
		echo "$s=$(cat /proc/sys/$s 2>/dev/null || echo absent)"
	done
	echo "bwrap: $(/usr/bin/bwrap --version 2>&1)"
	echo "apparmor bwrap profile: $(ls /etc/apparmor.d/bwrap-userns-restrict 2>/dev/null || echo none)"
	echo "mise: $("$mise_bin" --version 2>&1)"
	echo "envs: $envs"
} | tee "$work/host.txt"

printf 'env\toperation\tresult\tfirst error\n' >"$results"
[[ -x /usr/bin/bwrap ]] && probe
for env in $envs; do
	run_env "$env"
done

{
	echo '| env | operation | result | first error |'
	echo '|---|---|---|---|'
	tail -n +2 "$results" | awk -F'\t' '{ printf "| %s | %s | %s | %s |\n", $1, $2, $3, ($4 == "" ? "" : "`" $4 "`") }'
} >"$work/results.md.tmp"
mv "$work/results.md.tmp" "$work/results.md"
echo "wrote $work/results.md"
