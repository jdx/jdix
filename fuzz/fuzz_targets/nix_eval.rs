//! Nix source: tokenize, parse and evaluate within the evaluator's limits.
#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|source: &str| {
    let _ = jdix_nix_eval::evaluate(source);
});
