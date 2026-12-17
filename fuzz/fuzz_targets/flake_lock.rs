//! flake.lock files: resolve the pinned input graph and follows.
#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|lock: &str| {
    let _ = mise_pkg_nix_eval::locked_inputs::resolve(lock);
});
