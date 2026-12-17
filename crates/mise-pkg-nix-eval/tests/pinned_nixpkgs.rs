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

    // Test larger graphs separately so the profile's budget applies per
    // package. The source NAR remains shared and read-only.
    for (attribute, drv, out) in [
        (
            "tilt",
            "/nix/store/i27ga7m2kmpb66l9wfqrjvvqqf0vsii6-tilt-0.37.6.drv",
            "/nix/store/41ydpm4hq4zwkka8crjyvxx5sjz6z5iw-tilt-0.37.6",
        ),
        (
            "age-plugin-yubikey",
            "/nix/store/3xigs1nvj34j3lmbv07apcbx7s3rqcjx-age-plugin-yubikey-0.5.1.drv",
            "/nix/store/ybp7y2swjdky27879n8l8qd4f2j389b0-age-plugin-yubikey-0.5.1",
        ),
        (
            "cargo",
            "/nix/store/y1zg3wvkz7q4l1fd57ldkam9l5idl6k3-cargo-1.97.1.drv",
            "/nix/store/dv55qwamlq68hdiprg1v104ymwh1c27r-cargo-1.97.1",
        ),
        (
            "clang",
            "/nix/store/70qjrwmcvk8czx98hgjp1mi3fk64m0qm-clang-wrapper-21.1.8.drv",
            "/nix/store/w021fbcg4z6vxihnp6gb6vijyifl051f-clang-wrapper-21.1.8",
        ),
        (
            "curl",
            "/nix/store/zfdrn807xnm4dlapzrxmn45laa7606f7-curl-8.21.0.drv",
            "/nix/store/969dkwnqy7cr2nyw1mzvbf890q68qjv6-curl-8.21.0-bin",
        ),
        (
            "fd",
            "/nix/store/9szlrldyjvakgxki3c4581h21ykvx7g3-fd-10.5.0.drv",
            "/nix/store/fl2j6xik28qg8vjwy4n7cz779y0zdai0-fd-10.5.0",
        ),
        (
            "fzf",
            "/nix/store/hhbb68xb32pk45xac05hddazq1l3345s-fzf-0.74.3.drv",
            "/nix/store/a6yq1vjmqhwy5vw11mn3mrh9crzg7jxf-fzf-0.74.3",
        ),
        (
            "git",
            "/nix/store/w1rqkj3sd9z542x1zv474rkh1186ysxm-git-2.55.0.drv",
            "/nix/store/8yjpgadavqdwphcd2kw4dfvxmgdp5sb3-git-2.55.0",
        ),
        (
            "nodejs",
            "/nix/store/azflkcvc103gq1ddlc5if1r8qpd1xk6c-nodejs-24.19.0.drv",
            "/nix/store/lfaydgacdyngci7p60s8wwvgdm74fjkx-nodejs-24.19.0",
        ),
        (
            "postgresql",
            "/nix/store/pqbvifjgz5r7i29mdrbkawvzvr4l5lpf-postgresql-18.6.drv",
            "/nix/store/h9aczmrkpcmm9z47648m5n9sg67vi5gw-postgresql-18.6",
        ),
        (
            "ripgrep",
            "/nix/store/5yah9509pg683sy1brayjlpwxl13qwqi-ripgrep-15.2.0.drv",
            "/nix/store/zc6fy62c341aibk36p4ywff7rf9wn4wx-ripgrep-15.2.0",
        ),
        (
            "ruby",
            "/nix/store/s73j4n2g6czxzx8l992lkk1g2i1a7fgc-ruby-3.4.9.drv",
            "/nix/store/wvg8wpsa52867glcdjrmm3pvaq2mwmvy-ruby-3.4.9",
        ),
        (
            "rustc",
            "/nix/store/ws46bp68ih8hf9661myqyf8ssq32fzba-rustc-wrapper-1.97.1.drv",
            "/nix/store/yaa1sq5g4jar7rvlspy7kk2wd98nj6qh-rustc-wrapper-1.97.1",
        ),
    ] {
        let expr = format!(
            r#"let pkgs = import ./. {{ system = "x86_64-linux"; config = {{}}; overlays = []; }};
                in [ pkgs.{attribute}.drvPath pkgs.{attribute}.outPath ]"#
        );
        assert_eq!(
            Nix2_36.evaluate_archive_with_profile(&expr, &source, ArchiveProfile::Nixpkgs),
            Ok(Value::List(vec![
                Value::String(drv.into()),
                Value::String(out.into())
            ])),
            "{attribute}"
        );
    }
}
