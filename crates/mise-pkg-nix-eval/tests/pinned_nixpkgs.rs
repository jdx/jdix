#![cfg(feature = "verified-sources")]

use mise_pkg_nix_eval::{ArchiveProfile, CompatibilityTarget::Nix2_36, Value};
use mise_pkg_store::source::LargeSource;
use std::fs::File;
use std::io::Read;

// Stock Nix 2.36, nixpkgs 42f17a57f4f6e33b3de3dca0a2a5ea5233169d02.
// Use a locally prepared, uncompressed source NAR. This test never fetches
// the source, invokes Nix, or requires the store or a builder.
#[test]
#[ignore = "set NIXPKGS_NAR to the pinned source archive"]
fn enumerate_and_override_packages_offline() {
    let mut nar = Vec::new();
    File::open(std::env::var_os("NIXPKGS_NAR").unwrap())
        .unwrap()
        .take(LargeSource::MAX_NAR as u64 + 1)
        .read_to_end(&mut nar)
        .unwrap();
    let source =
        LargeSource::verify(&nar, "sha256-RaKngusl5I8pNi8RfrVvsHq3NZe7eFWzDlb01+hEVqY=").unwrap();
    let expr = r#"
      let
        pkgs = import ./. { system = "x86_64-linux"; config = {}; overlays = []; };
        changed = pkgs.hello.overrideAttrs (_: { version = "1.0-local"; });
      in [
        (builtins.length (builtins.attrNames pkgs))
        pkgs.hello.name pkgs.jq.name pkgs.zlib.name changed.name pkgs.hello.name
      ]
    "#;
    let result = Nix2_36.evaluate_archive_with_profile(expr, &source, ArchiveProfile::Nixpkgs);
    assert_eq!(
        result,
        Ok(Value::List(vec![
            Value::Int(28097),
            Value::String("hello-2.12.3".into()),
            Value::String("jq-1.8.2".into()),
            Value::String("zlib-1.3.2".into()),
            Value::String("hello-1.0-local".into()),
            Value::String("hello-2.12.3".into()),
        ]))
    );
}
