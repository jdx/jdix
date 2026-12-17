//! Binary cache metadata, parsed before its signature is checked.
#![no_main]

use libfuzzer_sys::fuzz_target;
use mise_pkg_store::Client;
use std::io::Cursor;

// A synthetic key (Ed25519 seed [7; 32]) and a root whose narinfo is the input.
const KEY: &str = "test:6kpsY+KcUgq+9VB7Ey7F+ZVHdq6+vnuSQh7qaRRG0iw=";
const ROOT: &str = "/nix/store/00000000000000000000000000000000-demo";

fuzz_target!(|info: &[u8]| {
    let client = Client::new(KEY).unwrap();
    let _ = client.resolve(ROOT, |_| {
        Ok::<_, std::io::Error>(Cursor::new(info.to_vec()))
    });
});
