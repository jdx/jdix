//! Evaluate plain data from a local NAR with an independently trusted pin.
//! cargo run -p mise-pkg-nix-eval --features verified-sources --example evaluate_archive -- source.nar sha256-... '(import ./lib/minfeatures.nix).missing'
use mise_pkg_nix_eval::{ArchiveProfile, CompatibilityTarget};
use mise_pkg_store::source::LargeSource;
use std::fs::File;
use std::io::Read;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let (Some(path), Some(pin), Some(expression), None) =
        (args.next(), args.next(), args.next(), args.next())
    else {
        return Err("expected a NAR path, SHA-256 SRI and Nix expression".into());
    };
    let mut nar = Vec::new();
    File::open(path)?
        .take(LargeSource::MAX_NAR as u64 + 1)
        .read_to_end(&mut nar)?;
    let source = LargeSource::verify(&nar, &pin)?;
    let value = CompatibilityTarget::Nix2_36.evaluate_archive_with_profile(
        &expression,
        &source,
        ArchiveProfile::Nixpkgs,
    )?;
    println!("{value:?}");
    Ok(())
}
