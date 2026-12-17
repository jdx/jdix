//! Source tarballs fetched for a flake lock: decompress, unpack in memory and
//! serialize as a NAR. The pin never matches, so every input is rejected
//! after the full conversion and digest check.
#![no_main]

use libfuzzer_sys::fuzz_target;
use mise_pkg_store::source::{TarballLimits, nar_from_tarball};

fuzz_target!(|archive: &[u8]| {
    let limits = TarballLimits {
        nar_bytes: 1 << 20,
        entries: 1024,
    };
    let pin = "sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";
    let _ = nar_from_tarball(archive, pin, limits);
});
