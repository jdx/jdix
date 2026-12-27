#!@libc@/bin/sh
ignored=(/nix /dev /proc /etc )
ro_mounts=()
symlinks=()
etc_ignored=()

for i in @libc@/*; do
  path="/${i##*/}"
  if [[ $path == '/etc' ]]; then
    :
  elif [[ -L $i ]]; then
    symlinks+=(--symlink "$(@libc@/bin/readlink "$i")" "$path")
    ignored+=("$path")
  else
    ro_mounts+=(--ro-bind "$i" "$path")
    ignored+=("$path")
  fi
done

declare -a auto_mounts
# loop through all directories in the root
for dir in /*; do
  if [[ -d "$dir" ]] && [[ ! "${ignored[@]}" =~ "$dir" ]]; then
    auto_mounts+=(--bind "$dir" "$dir")
  fi
done

cmd=(
  @libc@/bin/bwrap
  --dev-bind /dev /dev
  --proc /proc
  --chdir "$(pwd)"
  
  --die-with-parent
  --bind /nix /nix
  
  # Our glibc will look for the cache in its own path in `/nix/store`.
  --tmpfs @libc@/etc \
  --tmpfs /etc \
  --symlink /etc/ld.so.conf @libc@/etc/ld.so.conf \
  --symlink /etc/ld.so.cache @libc@/etc/ld.so.cache \
  --ro-bind @libc@/etc/rpc @libc@/etc/rpc \
  --remount-ro @libc@/etc \
  --symlink @libc@/init /init \
  "${ro_mounts[@]}"
  "${symlinks[@]}"
  "${auto_mounts[@]}"
  "${x11_args[@]}"
  
  @libc@/container-init "$@"
)
exec "${cmd[@]}"
