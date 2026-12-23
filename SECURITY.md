# Security policy

## Reporting a vulnerability

Report suspected vulnerabilities through
[GitHub's private reporting form](https://github.com/jdx/jdix/security/advisories/new). Please don't open a public
issue, discussion or pull request. If the form is not available, open an issue that asks only for a private way to
send a report, and leave the details out.

Include:

- the jdix version (`jdix --version`), or the crate and its version, and your operating system
- the steps to reproduce, with a minimal flake, lock file or archive if one is involved
- what an attacker must control, and what they gain

Remove access tokens, private cache URLs and other secrets from logs and configuration first.

## Supported versions

Only the latest release is supported. The CLI and all `jdix-*` crates share one version, so upgrade them together.
Report a vulnerability in mise, including how it calls jdix, under
[mise's security policy](https://github.com/jdx/mise/blob/main/SECURITY.md).

## What is in scope

The [security and trust model](https://jdix.jdx.dev/architecture/security) describes what jdix verifies, sandboxes and
asks you to approve. A way around one of those protections is a vulnerability. For example:

- **Verification:** jdix accepts a binary cache object, fixed-output download, locked input or catalog snapshot whose
  signature or hash does not match, or accepts a catalog older than one it has already seen.
- **Trust grants:** a project runs its `shellHook`, or adds a binary cache or public key, without the grant it needs.
- **Sandbox:** a sandboxed build reads or changes host files it was not given, or gets network access it should not
  have.
- **File handling:** an archive, source tree, lock file or package makes jdix write outside its store, its build
  directories or the requested destination.
- **System store:** `jdix store setup` or `teardown` runs a privileged command it did not show, or leaves `/nix`
  writable by another user.
- **Credentials:** an access token is sent to the wrong host, or ends up in a lock file, log or build.
- **Resource exhaustion:** a cache response, remote metadata or downloaded archive makes jdix hang, crash, or use
  unbounded memory, disk or CPU.

## What is out of scope

- **Code you chose to run.** Dev shells, flake apps and installed programs run as your user, with your access. The build
  sandbox does not apply to them.
- **Malicious software from a source you trust.** A signature shows which key signed a package, not that the package is
  safe. Report problems in a package to its own project or to nixpkgs.
- **Access you granted.** This covers trust grants, caches and keys in your own configuration, and flags such as
  `--accept-flake-config`, when they do what they are documented to do.
- **Documented limits.** Examples are builds that a library caller runs with `without_sandbox`, and the macOS limit on
  tracking detached build processes.
- **An attacker who already runs code as your user or as root.** jdix stores belong to one user and are not a boundary
  between users who share one.
- **Expensive Nix code.** A flake you evaluate or build can loop or use a lot of memory. Report that as an ordinary bug
  if jdix handles it badly.
- **A vulnerability in a dependency** that can't be exploited through jdix.

Reports that don't show an impact on jdix, such as raw scanner output, may be closed.
