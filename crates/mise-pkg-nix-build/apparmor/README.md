# AppArmor profile for Bubblewrap on Ubuntu 24.04

mise-pkg runs local builds, development shells and sandboxed apps in Bubblewrap at `/usr/bin/bwrap`, which needs an unprivileged user namespace. Ubuntu 23.10 and later set `kernel.apparmor_restrict_unprivileged_userns = 1`. A program can then create a user namespace only if an AppArmor profile allows it. Otherwise the namespace is created without capabilities, and Bubblewrap fails with:

```
bwrap: loopback: Failed RTM_NEWADDR: Operation not permitted
```

mise-pkg refuses with the `AppArmor` hint. Installs from a binary cache need no sandbox and work without this profile.

| Ubuntu | Profile for `/usr/bin/bwrap` | What to do |
|---|---|---|
| 22.04 and earlier | not needed: no restriction | nothing |
| 24.04, 24.10 | none shipped | install [`mise-pkg-bwrap`](mise-pkg-bwrap), below |
| 25.04 and later | `bwrap-userns-restrict` in the `apparmor` package | nothing; don't install this one |

## Trade-off

The profile lets every program started through `/usr/bin/bwrap` create a user namespace with full capabilities inside it, as on a host without the restriction. Any local user can run `/usr/bin/bwrap`, so on this host the restriction no longer stops a local user from reaching the kernel interfaces that need those capabilities. That attack surface is what the restriction exists to reduce. The exposure is the same as on Fedora, Debian or Ubuntu before 23.10. It is narrower than turning the sysctl off, which lifts the restriction for every program. Ubuntu's own profile in 25.04 and later is stricter: it also confines the programs that Bubblewrap starts.

If you don't need local builds or development shells on this host, leave the restriction alone and install from the binary cache.

## Install

As an administrator, from this directory:

```sh
sudo install -m 0644 mise-pkg-bwrap /etc/apparmor.d/mise-pkg-bwrap
sudo apparmor_parser -r /etc/apparmor.d/mise-pkg-bwrap
```

The profile loads again at boot from `/etc/apparmor.d`. To check it as the user who builds:

```sh
/usr/bin/bwrap --unshare-all --unshare-user --ro-bind / / -- true && echo ok
```

## Remove

Remove it before or after upgrading to Ubuntu 25.04 or later, whose own profile attaches to the same path:

```sh
sudo apparmor_parser -R /etc/apparmor.d/mise-pkg-bwrap
sudo rm /etc/apparmor.d/mise-pkg-bwrap
```

Packaging this profile with mise's `.deb` is a separate change in mise.
