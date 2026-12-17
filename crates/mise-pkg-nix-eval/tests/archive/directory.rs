use super::{Error, LargeSource, Nix2_36, Value, entry, file, link, tokens};

// Independent SHA-256 SRI pins for synthetic NARs.
pub(super) const PIN: &str = "sha256-dNt4LyZvIZtH9z1fPcO0dCG7YkWTGMWRk/SKXLXLq8Y=";

fn root() -> Vec<u8> {
    let mut nar = Vec::new();
    tokens(&mut nar, &[b"nix-archive-1", b"(", b"type", b"directory"]);
    nar
}

pub(super) fn fixture() -> Vec<u8> {
    let mut nar = root();
    link(&mut nar, "alias", b"lib/version");
    file(&mut nar, "bad", b"\xff");
    link(&mut nar, "dangling", b"absent");
    entry(&mut nar, "empty", b"directory");
    tokens(&mut nar, &[b")", b")"]);
    link(&mut nar, "escape", b"../outside");
    entry(&mut nar, "lib", b"directory");
    file(&mut nar, "version", b"test");
    tokens(&mut nar, &[b")", b")"]);
    link(&mut nar, "loop", b"loop");
    link(&mut nar, "modules", b"lib");
    file(&mut nar, "é", b"x");
    tokens(&mut nar, &[b")"]);
    nar
}

#[test]
fn list_direct_children_without_reading_contents_or_following_child_links() {
    let nar = fixture();
    let source = LargeSource::verify(&nar, PIN).unwrap();
    let expr = r#"
      builtins.readDir ./. == {
        alias = "symlink"; bad = "regular"; dangling = "symlink";
        empty = "directory"; escape = "symlink"; lib = "directory";
        loop = "symlink"; modules = "symlink"; "é" = "regular";
      } && __readDir ./modules == { version = "regular"; }
        && builtins.readDir ./empty == {}
    "#;
    assert_eq!(
        Nix2_36.evaluate_archive(expr, &source),
        Ok(Value::Bool(true))
    );
    for path in ["./bad", "./absent", "./dangling", "./escape", "./loop"] {
        assert!(
            Nix2_36
                .evaluate_archive(&format!("builtins.readDir {path}"), &source)
                .is_err()
        );
    }
}

#[test]
fn existence_checks_only_follow_confined_intermediate_links() {
    let nar = fixture();
    let source = LargeSource::verify(&nar, PIN).unwrap();
    for (expected, paths) in [
        (
            true,
            &[
                "./.",
                "./bad",
                "./dangling",
                "./loop",
                "./escape",
                "./modules/version",
            ][..],
        ),
        (
            false,
            &["./missing", "./dangling/x", "./bad/x", "./alias/x"],
        ),
    ] {
        for path in paths {
            let expr = format!("builtins.pathExists {path}");
            assert_eq!(
                Nix2_36.evaluate_archive(&expr, &source),
                Ok(Value::Bool(expected)),
                "{path}"
            );
        }
    }
    for expr in ["__pathExists ./loop/x", "builtins.pathExists ./escape/x"] {
        assert_eq!(
            Nix2_36.evaluate_archive(expr, &source),
            Err(Error::InvalidSourcePath)
        );
    }
}

#[test]
fn queries_do_not_upgrade_strings_or_absolute_paths_to_file_authority() {
    let nar = fixture();
    let source = LargeSource::verify(&nar, PIN).unwrap();
    for op in [
        "builtins.readDir",
        "builtins.pathExists",
        "__readDir",
        "__pathExists",
    ] {
        for arg in [r#""./lib""#, "(toString ./lib)", "/lib", "../lib"] {
            let expr = format!("{op} {arg}");
            assert!(Nix2_36.evaluate_archive(&expr, &source).is_err(), "{expr}");
        }
        let expr = format!(r#"{op} "/lib""#);
        assert!(Nix2_36.evaluate(&expr).is_err());
        assert!(mise_pkg_nix_eval::evaluate(&expr).is_err());
    }
}

#[test]
fn listing_rejects_non_utf8_keys_and_bounds_large_directories() {
    let mut nar = root();
    tokens(
        &mut nar,
        &[
            b"entry",
            b"(",
            b"name",
            b"\xff",
            b"node",
            b"(",
            b"type",
            b"regular",
            b"contents",
            b"",
            b")",
            b")",
            b")",
        ],
    );
    let source =
        LargeSource::verify(&nar, "sha256-BYTelESzfAY8dGJkBas443R8J7I9j4A4JtuLQTP8DXw=").unwrap();
    assert!(matches!(
        Nix2_36.evaluate_archive("builtins.readDir ./.", &source),
        Err(Error::Unsupported(_))
    ));

    let mut nar = root();
    for n in 0..40_000 {
        file(&mut nar, &format!("{n:064}"), b"");
    }
    tokens(&mut nar, &[b")"]);
    let source =
        LargeSource::verify(&nar, "sha256-vyyP0no1hJBH/mZwnNH7l15Zk98t0qWW16L3sTI2Foc=").unwrap();
    assert_eq!(
        Nix2_36.evaluate_archive("builtins.seq (builtins.readDir ./.) 1", &source),
        Err(Error::Limit)
    );
}
