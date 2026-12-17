//! Conda archives: the first byte picks `.conda` (odd) or `.tar.bz2` (even).
#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Some((&kind, bytes)) = data.split_first() else {
        return;
    };
    let name = if kind & 1 == 1 {
        "x-1-0.conda"
    } else {
        "x-1-0.tar.bz2"
    };
    let _ = mise_pkg_conda::fuzzing::parse_archive(name, bytes);
});
