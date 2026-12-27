[script]#!<program>
[privateTmp]ignored=(/nix /dev /proc /etc /tmp)
[no privateTmp]ignored=(/nix /dev /proc /etc )
ro_mounts=()
symlinks=()
etc_ignored=()

<extra>

# loop through all entries of root in the fhs environment, except its /etc.
for i in <root>/*; do
  path="/${i##*/}"
  if [[ $path == '/etc' ]]; then
    :
  elif [[ -L $i ]]; then
    symlinks+=(--symlink "$(<coreutils>/bin/readlink "$i")" "$path")
    ignored+=("$path")
  else
    ro_mounts+=(--ro-bind "$i" "$path")
    ignored+=("$path")
  fi
done

# loop through the entries of /etc in the fhs environment.
if [[ -d <root>/etc ]]; then
  for i in <root>/etc/*; do
    path="/${i##*/}"
    # NOTE: we're binding /etc/fonts and /etc/ssl/certs from the host so we
    # don't want to override it with a path from the FHS environment.
    if [[ $path == '/fonts' || $path == '/ssl' ]]; then
      continue
    fi
    if [[ -L $i ]]; then
      symlinks+=(--symlink "$i" "/etc$path")
    else
      ro_mounts+=(--ro-bind "$i" "/etc$path")
    fi
    etc_ignored+=("/etc$path")
  done
fi

# propagate /etc from the actual host if nested
if [[ -e /.host-etc ]]; then
  ro_mounts+=(--ro-bind /.host-etc /.host-etc)
else
  ro_mounts+=(--ro-bind /etc /.host-etc)
fi

declare -A etc_ignored_set
for ign in "${etc_ignored[@]}"; do
  etc_ignored_set[$ign]=1
done

# link selected etc entries from the actual root
for i in <etc>; do
  if [[ -n "${etc_ignored_set[$i]:-}" ]]; then
    continue
  fi
  if [[ -e $i ]]; then
    symlinks+=(--symlink "/.host-etc/${i#/etc/}" "$i")
  fi
done

declare -A ignored_set
for ign in "${ignored[@]}"; do
  ignored_set[$ign]=1
done

declare -a auto_mounts
# loop through all directories in the root
for dir in /*; do
  # if it is a directory and not already provided by the FHS env or
  # explicitly ignored, bind-mount it into the chroot. Use exact match
  # via associative array because regex substring matching incorrectly
  # skips prefixes (e.g. /sb would match /sbin and never get mounted,
  # breaking --chdir when CWD is on a custom mount like /sb/project).
  # https://github.com/NixOS/nixpkgs/issues/241151
  if [[ -d "$dir" ]] && [[ -z "${ignored_set[$dir]:-}" ]]; then
    # add it to the mount list
    auto_mounts+=(--bind "$dir" "$dir")
  fi
done

declare -a x11_args
# Always mount a tmpfs on /tmp/.X11-unix
# Rationale: https://github.com/flatpak/flatpak/blob/be2de97e862e5ca223da40a895e54e7bf24dbfb9/common/flatpak-run.c#L277
x11_args+=(--tmpfs /tmp/.X11-unix)

# Try to guess X socket path. This doesn't cover _everything_, but it covers some things.
if [[ "$DISPLAY" == *:* ]]; then
  # recover display number from $DISPLAY formatted [host]:num[.screen]
  display_nr=${DISPLAY/#*:} # strip host
  display_nr=${display_nr/%.*} # strip screen
  local_socket=/tmp/.X11-unix/X$display_nr
  x11_args+=(--ro-bind-try "$local_socket" "$local_socket")
fi

[privateTmp]# sddm places XAUTHORITY in /tmp
[privateTmp]if [[ "$XAUTHORITY" == /tmp/* ]]; then
[privateTmp]  x11_args+=(--ro-bind-try "$XAUTHORITY" "$XAUTHORITY")
[privateTmp]fi
[privateTmp]
[privateTmp]# dbus-run-session puts the socket in /tmp
[privateTmp]IFS=";" read -ra addrs <<<"$DBUS_SESSION_BUS_ADDRESS"
[privateTmp]for addr in "${addrs[@]}"; do
[privateTmp]  [[ "$addr" == unix:* ]] || continue
[privateTmp]  IFS="," read -ra parts <<<"${addr#unix:}"
[privateTmp]  for part in "${parts[@]}"; do
[privateTmp]    printf -v part '%s' "${part//\\/\\\\}"
[privateTmp]    printf -v part '%b' "${part//%/\\x}"
[privateTmp]    [[ "$part" == path=/tmp/* ]] || continue
[privateTmp]    x11_args+=(--ro-bind-try "${part#path=}" "${part#path=}")
[privateTmp]  done
[privateTmp]done
[privateTmp]
[no privateTmp]

cmd=(
  <bwrap>/bin/bwrap
  --dev-bind /dev /dev
  --proc /proc
  [--chdir "$(pwd)"]
  [--unshare-user]
  [--unshare-ipc]
  [--unshare-pid]
  [--unshare-net]
  [--unshare-uts]
  [--unshare-cgroup]
  [--die-with-parent]
  <bind> /nix /nix
[privateTmp]  --tmpfs /tmp
[no privateTmp]  
  # Our glibc will look for the cache in its own path in `/nix/store`.
  # As such, we need a cache to exist there, because pressure-vessel
  # depends on the existence of an ld cache. However, adding one
  # globally proved to be a bad idea (see #100655), the solution we
  # settled on being mounting one via bwrap.
  # Also, the cache needs to go to both 32 and 64 bit glibcs, for games
  # of both architectures to work.
  --tmpfs <glibc>/etc \
  --tmpfs /etc \
  --symlink /etc/ld.so.conf <glibc>/etc/ld.so.conf \
  --symlink /etc/ld.so.cache <glibc>/etc/ld.so.cache \
  --ro-bind <glibc>/etc/rpc <glibc>/etc/rpc \
  --remount-ro <glibc>/etc \
  --symlink <init> /init \
[32-bit]  --tmpfs <glibc32>/etc \
[32-bit]  --symlink /etc/ld.so.conf <glibc32>/etc/ld.so.conf \
[32-bit]  --symlink /etc/ld.so.cache <glibc32>/etc/ld.so.cache \
[32-bit]  --ro-bind <glibc32>/etc/rpc <glibc32>/etc/rpc \
[32-bit]  --remount-ro <glibc32>/etc \
  "${ro_mounts[@]}"
  "${symlinks[@]}"
  "${auto_mounts[@]}"
  "${x11_args[@]}"
  <args>
[script]  <program> "$@"
[hook]  <program> 
)
exec "${cmd[@]}"
[script]
