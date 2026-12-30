//! Lets nixpkgs' compiler wrappers accept the canonical spelling of a private store
//! directory.
//!
//! In a build, `cc` and `ld` of nixpkgs drop `-I`, `-L` and `-rpath` with a path outside of
//! `$NIX_STORE` and the build directory. In `/nix/store`, a program that resolves a path
//! gets the same one. The private store directory on macOS is behind the link `/tmp`, so
//! such a program, like R for the headers of another package, gets `/private/tmp/...`, and
//! the wrapper would drop that. `NIX_STORE` can only have one spelling, and without the
//! check the wrappers would keep paths of the host, too. So the copy that a build gets of
//! the wrappers' `badPath` accepts the store directory in both.
use crate::paths::Paths;
use memchr::memmem;
use std::path::Path;

/// Where a wrapper has the function, below its object.
const FILE: &str = "nix-support/utils.bash";
const FUNCTION: &[u8] = b"\nbadPath() {\n";

/// Change `data`, the file at `input`, `depth` levels below the root of its object, if it
/// has the function. Returns whether it did.
///
/// The derivations that make wrappers copy the function from a source that is a file
/// itself. That one stays, so the wrappers they make are the same as Nix's.
pub(crate) fn accept_canonical(
    input: &Path,
    data: &mut Vec<u8>,
    depth: usize,
    paths: &Paths,
) -> bool {
    let Some(before) = paths.before_store() else {
        return false;
    };
    if depth != 2 || !input.ends_with(FILE) {
        return false;
    }
    let Some(start) = memmem::find(data, FUNCTION) else {
        return false;
    };
    let at = start + FUNCTION.len();
    let line = format!("    case $1 in \"{before}$NIX_STORE\"/*) return 1 ;; esac\n");
    data.splice(at..at, line.into_bytes());
    true
}
