[script]#!<program>
blacklist=(/nix /dev /proc /etc)
ro_mounts=()
symlinks=()
for i in <root>/*; do
  path="/${i##*/}"
  if [[ $path == '/etc' ]]; then
    :
  elif [[ -L $i ]]; then
    symlinks+=(--symlink "$(<coreutils>/bin/readlink "$i")" "$path")
    blacklist+=("$path")
  else
    ro_mounts+=(--ro-bind "$i" "$path")
    blacklist+=("$path")
  fi
done

if [[ -d <root>/etc ]]; then
  for i in <root>/etc/*; do
    path="/${i##*/}"
    # NOTE: we're binding /etc/fonts and /etc/ssl/certs from the host so we
    # don't want to override it with a path from the FHS environment.
    if [[ $path == '/fonts' || $path == '/ssl' ]]; then
      continue
    fi
    ro_mounts+=(--ro-bind "$i" "/etc$path")
  done
fi

declare -a auto_mounts
# loop through all directories in the root
for dir in /*; do
  # if it is a directory and it is not in the blacklist
  if [[ -d "$dir" ]] && [[ ! "${blacklist[@]}" =~ "$dir" ]]; then
    # add it to the mount list
    auto_mounts+=(--bind "$dir" "$dir")
  fi
done

cmd=(
  <bwrap>/bin/bwrap
  --dev-bind /dev /dev
  --proc /proc
  --chdir "$(pwd)"
  [--unshare-user]
  [--unshare-ipc]
  [--unshare-pid]
  [--unshare-net]
  [--unshare-uts]
  [--unshare-cgroup]
  [--die-with-parent]
  <bind> /nix /nix
  # Our glibc will look for the cache in its own path in `/nix/store`.
  # As such, we need a cache to exist there, because pressure-vessel
  # depends on the existence of an ld cache. However, adding one
  # globally proved to be a bad idea (see #100655), the solution we
  # settled on being mounting one via bwrap.
  # Also, the cache needs to go to both 32 and 64 bit glibcs, for games
  # of both architectures to work.
  --tmpfs <glibc>/etc \
  --symlink /etc/ld.so.conf <glibc>/etc/ld.so.conf \
  --symlink /etc/ld.so.cache <glibc>/etc/ld.so.cache \
  --ro-bind <glibc>/etc/rpc <glibc>/etc/rpc \
  --remount-ro <glibc>/etc \
[32-bit]  --tmpfs <glibc32>/etc \
[32-bit]  --symlink /etc/ld.so.conf <glibc32>/etc/ld.so.conf \
[32-bit]  --symlink /etc/ld.so.cache <glibc32>/etc/ld.so.cache \
[32-bit]  --ro-bind <glibc32>/etc/rpc <glibc32>/etc/rpc \
[32-bit]  --remount-ro <glibc32>/etc \
  --ro-bind-try $(<coreutils>/bin/readlink -m /etc/static) /etc/static
  --ro-bind-try $(<coreutils>/bin/readlink -m /etc/nix) /etc/nix
  --ro-bind-try $(<coreutils>/bin/readlink -m /etc/shells) /etc/shells
  --ro-bind-try $(<coreutils>/bin/readlink -m /etc/bashrc) /etc/bashrc
  --ro-bind-try $(<coreutils>/bin/readlink -m /etc/zshenv) /etc/zshenv
  --ro-bind-try $(<coreutils>/bin/readlink -m /etc/zshrc) /etc/zshrc
  --ro-bind-try $(<coreutils>/bin/readlink -m /etc/zinputrc) /etc/zinputrc
  --ro-bind-try $(<coreutils>/bin/readlink -m /etc/zprofile) /etc/zprofile
  --ro-bind-try $(<coreutils>/bin/readlink -m /etc/passwd) /etc/passwd
  --ro-bind-try $(<coreutils>/bin/readlink -m /etc/group) /etc/group
  --ro-bind-try $(<coreutils>/bin/readlink -m /etc/shadow) /etc/shadow
  --ro-bind-try $(<coreutils>/bin/readlink -m /etc/hosts) /etc/hosts
  --ro-bind-try $(<coreutils>/bin/readlink -m /etc/resolv.conf) /etc/resolv.conf
  --ro-bind-try $(<coreutils>/bin/readlink -m /etc/nsswitch.conf) /etc/nsswitch.conf
  --ro-bind-try $(<coreutils>/bin/readlink -m /etc/profiles) /etc/profiles
  --ro-bind-try $(<coreutils>/bin/readlink -m /etc/login.defs) /etc/login.defs
  --ro-bind-try $(<coreutils>/bin/readlink -m /etc/sudoers) /etc/sudoers
  --ro-bind-try $(<coreutils>/bin/readlink -m /etc/sudoers.d) /etc/sudoers.d
  --ro-bind-try $(<coreutils>/bin/readlink -m /etc/localtime) /etc/localtime
  --ro-bind-try $(<coreutils>/bin/readlink -m /etc/zoneinfo) /etc/zoneinfo
  --ro-bind-try $(<coreutils>/bin/readlink -m /etc/machine-id) /etc/machine-id
  --ro-bind-try $(<coreutils>/bin/readlink -m /etc/os-release) /etc/os-release
  --ro-bind-try $(<coreutils>/bin/readlink -m /etc/pam.d) /etc/pam.d
  --ro-bind-try $(<coreutils>/bin/readlink -m /etc/fonts) /etc/fonts
  --ro-bind-try $(<coreutils>/bin/readlink -m /etc/alsa) /etc/alsa
  --ro-bind-try $(<coreutils>/bin/readlink -m /etc/asound.conf) /etc/asound.conf
  --ro-bind-try $(<coreutils>/bin/readlink -m /etc/ssl/certs) /etc/ssl/certs
  --ro-bind-try $(<coreutils>/bin/readlink -m /etc/ca-certificates) /etc/ca-certificates
  --ro-bind-try $(<coreutils>/bin/readlink -m /etc/pki) /etc/pki
  "${ro_mounts[@]}"
  "${symlinks[@]}"
  "${auto_mounts[@]}"
  <args>
[script]  <program> "$@"
[hook]  <program> 
)
exec "${cmd[@]}"
[script]
