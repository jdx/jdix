//! Inspect a local, uncompressed nixpkgs NAR against an independently trusted pin.
//! `cargo run -p mise-pkg-store --example inspect_source -- source.nar sha256-...`
use mise_pkg_store::source::LargeSource;
use std::fs::File;
use std::io::{self, Read};

fn main() -> io::Result<()> {
    let mut args = std::env::args().skip(1);
    let (Some(path), Some(pin), None) = (args.next(), args.next(), args.next()) else {
        return Err(io::Error::other("expected a NAR path and SHA-256 SRI"));
    };
    let input = File::open(path)?;
    let mut nar = Vec::new();
    input
        .take(LargeSource::MAX_NAR as u64 + 1)
        .read_to_end(&mut nar)?;
    let source = LargeSource::verify(&nar, &pin)?;
    println!("{} ({} bytes)", source.nar_hash(), nar.len());
    println!("root entries: {}", source.read_dir("")?.count());
    println!(
        "pkgs/by-name entries: {}",
        source.read_dir("pkgs/by-name")?.count()
    );
    for file in [".version", "default.nix", "lib/default.nix", "flake.nix"] {
        let (resolved, _) = source.resolve(file)?;
        println!(
            "{file} -> {resolved:?} ({} bytes)",
            source.file(file)?.len()
        );
    }
    Ok(())
}
