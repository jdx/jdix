//! Inspect a local, uncompressed nixpkgs NAR against an independently trusted pin.
//! `cargo run -p mise-pkg-store --example inspect_source -- source.nar sha256-...`
use mise_pkg_store::source::{LargeSource, TarballLimits};
use std::fs::File;
use std::io;

fn main() -> io::Result<()> {
    let mut args = std::env::args().skip(1);
    let (Some(path), Some(pin), None) = (args.next(), args.next(), args.next()) else {
        return Err(io::Error::other("expected a NAR path and SHA-256 SRI"));
    };
    let limits = TarballLimits {
        nar_bytes: LargeSource::MAX_NAR,
        ..Default::default()
    };
    let source = limits
        .inspect_nar(File::open(path)?, &pin, None)
        .map_err(io::Error::other)?;
    println!("{} ({} bytes)", source.nar_hash(), source.nar_size());
    println!("root entries: {}", source.directory_len("")?);
    println!(
        "pkgs/by-name entries: {}",
        source.directory_len("pkgs/by-name")?
    );
    for file in [".version", "default.nix", "lib/default.nix", "flake.nix"] {
        let (resolved, len) = source.file_info(file)?;
        println!("{file} -> {resolved:?} ({len} bytes)");
    }
    Ok(())
}
