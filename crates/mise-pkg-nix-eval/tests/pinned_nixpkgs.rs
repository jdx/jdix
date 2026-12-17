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

    // The changed recipe has the same name and version. Its output path
    // depends on the evaluated recipe and cannot come from a name index.
    let expr = r#"
      let pkgs = import ./. { system = "x86_64-linux"; config = {}; overlays = []; };
          changed = pkgs.hello.overrideAttrs (old: { postPatch = (old.postPatch or "") + "\necho proof\n"; });
      in [
        pkgs.hello.drvPath pkgs.hello.outPath
        pkgs.jq.drvPath pkgs.jq.bin.outPath pkgs.jq.man.outPath pkgs.jq.dev.outPath pkgs.jq.doc.outPath pkgs.jq.out.outPath
        pkgs.zlib.drvPath pkgs.zlib.outPath pkgs.zlib.dev.outPath pkgs.zlib.static.outPath
        changed.drvPath changed.outPath
      ]
    "#;
    let expected = [
        "/nix/store/vlp8xby1jjmif5hdsck5vfdq4fljpvli-hello-2.12.3.drv",
        "/nix/store/wzr035k31pmpn2caabq8qwv1npg571z9-hello-2.12.3",
        "/nix/store/d1h6nfwgqq43drkzzszmryjvcfrs1s5p-jq-1.8.2.drv",
        "/nix/store/xvd6920kffyyshg7mbw5wvfk6lg9wfkl-jq-1.8.2-bin",
        "/nix/store/n36fiv9a8p19bcj6cyjfgmb0l9s55qfn-jq-1.8.2-man",
        "/nix/store/qavm4f7d2wm4s9v1ck90n200y20x95fm-jq-1.8.2-dev",
        "/nix/store/2ga5gcahn4vr0b5fmlinxbz1w2m4qm5g-jq-1.8.2-doc",
        "/nix/store/d91mwgs15hv4ajza7jn6axyiwa07ga7m-jq-1.8.2",
        "/nix/store/z5j3r1vb51v7kcdlnb8kgwxj3m55v8c9-zlib-1.3.2.drv",
        "/nix/store/l3p6y554mkxi4vipnnp8809kxj0g1lyv-zlib-1.3.2",
        "/nix/store/nd34kmibbq6y7qmp78rhw38adsj5ffd0-zlib-1.3.2-dev",
        "/nix/store/s17x7bnrq6yxyq7bczn6z0vqscz3dj42-zlib-1.3.2-static",
        "/nix/store/lr8ibv8z49haic1gfvd6px8jlz9gypxq-hello-2.12.3.drv",
        "/nix/store/x0x6lhxva9fxwnc4a8iq8zzwyx8avxv3-hello-2.12.3",
    ];
    let result = Nix2_36.evaluate_archive_with_profile(expr, &source, ArchiveProfile::Nixpkgs);
    assert_eq!(
        result,
        Ok(Value::List(
            expected
                .into_iter()
                .map(|s| Value::String(s.into()))
                .collect()
        ))
    );
}
