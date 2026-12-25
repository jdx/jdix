#!/usr/bin/env bash
# Prints why Bubblewrap can or can't make a sandbox for the user that runs this.
# Changes nothing and never fails. The log is public, so it prints only what it
# names below, and never the environment.
set -uo pipefail

# Run a command and print whether it worked, or the start of its error.
try() {
  local what=$1 output status=0
  shift
  output=$(timeout 20 "$@" 2>&1 </dev/null) || status=$?
  if ((status == 0)); then
    echo "  works: $what"
  else
    echo "  fails: $what: $(head -c 300 <<<"$output" | tr '\n' ' ')(exit $status)"
  fi
}
show() {
  [[ -r $1 ]] && echo "  $1: $(tr '\0\n\t' '   ' <"$1")"
}

echo "Sandbox diagnosis for user $(id -u), kernel $(uname -r), $(bwrap --version 2>&1)"
grep -E '^(Cap(Prm|Eff|Bnd)|NoNewPrivs|Seccomp|Seccomp_filters):' /proc/self/status | sed 's/^/  /'
show /proc/self/attr/current
show /proc/self/uid_map
show /proc/self/setgroups
for limit in user mnt pid net ipc uts cgroup; do
  show "/proc/sys/user/max_${limit}_namespaces"
done
show /proc/sys/kernel/unprivileged_userns_clone
show /proc/sys/kernel/apparmor_restrict_unprivileged_userns
show /proc/sys/kernel/yama/ptrace_scope
# A proc mounted over in part can't be mounted anew in a user namespace.
awk '$5 == "/" || $5 ~ "^/(proc|sys|dev)(/|$)" {
  for (i = 7; $i != "-"; i++);
  print "  mounted: " $5 " (" $(i + 1) ", " $6 ")"
}' /proc/self/mountinfo
# shellcheck disable=SC2012
echo "  $(ls -l /dev/net/tun 2>&1)"

base=(bwrap --unshare-user --ro-bind / /)
try "a user namespace" unshare --user true
try "a user namespace that maps root" unshare --user --map-root-user true
try "mounts in one" unshare --user --map-root-user --mount true
try "Bubblewrap with a user namespace" "${base[@]}" true
try "Bubblewrap with every namespace" "${base[@]}" --unshare-all true
try "Bubblewrap with its own /dev" "${base[@]}" --unshare-all --dev /dev true
try "Bubblewrap with its own /proc" "${base[@]}" --unshare-all --proc /proc true
if [[ $(id -u) == 0 ]]; then
  try "mounts in a mount namespace" unshare --mount true
  try "a new /proc in a PID namespace" unshare --mount --pid --fork --mount-proc true
  # A way to start the tests: root mounts a whole /proc for them first.
  try "Bubblewrap for another user below such a /proc" \
    unshare --mount --pid --fork --mount-proc \
    setpriv --reuid tester --regid tester --init-groups \
    "${base[@]}" --unshare-all --dev /dev --proc /proc true
fi
exit 0
