use super::store::{LIB, TOOL, sources, store_dir};
use super::*;
use crate::paths::Paths;
use crate::purity::accept_canonical;
use crate::{StoreObject, relocate_store};
use std::process::Command;

/// Refuses what is not in the store, as the function of nixpkgs' wrappers does.
const UTILS: &str = r#"other() {
    return 0
}

badPath() {
    local p=$1
    test "${p#"${NIX_STORE}"}" = "$p"
}
"#;

fn paths(store: &str, physical: &str) -> Paths {
    let object = StoreObject {
        store_path: TOOL.into(),
        nar_hash: format!("sha256:{}", "0".repeat(52)),
    };
    Paths::store_at(Path::new(store), Path::new(physical), &[object]).unwrap()
}

/// Whether the function in `utils` refuses `path` in a build in `store`.
fn refuses(utils: &str, store: &str, path: &str) -> bool {
    let status = Command::new("bash")
        .args([
            "-euc",
            &format!("{utils}\nif badPath \"$1\"; then exit 7; fi"),
        ])
        .args(["bash", path])
        .env("NIX_STORE", store)
        .status()
        .unwrap();
    assert!(matches!(status.code(), Some(0 | 7)), "{status}");
    status.code() == Some(7)
}

#[test]
fn compiler_wrappers_accept_the_canonical_store_directory() {
    let (store, physical) = ("/tmp/abcde", "/private/tmp/abcde");
    let paths = paths(store, physical);
    let mut data = UTILS.as_bytes().to_vec();
    let input = Path::new("/x/wrapper/nix-support/utils.bash");
    assert!(accept_canonical(input, &mut data, 2, &paths));
    let changed = String::from_utf8(data).unwrap();
    let header = format!("{physical}/a-headers/include");
    assert!(refuses(UTILS, store, &header));
    assert!(!refuses(&changed, store, &header));
    assert!(!refuses(&changed, store, "/tmp/abcde/a-headers/include"));
    for other in [
        "/usr/include",
        "/private/tmp/other/include",
        "/private/tmp/abcdef/include",
        "/private/usr/include",
    ] {
        assert!(refuses(&changed, store, other), "{other}");
    }
}

#[test]
fn only_the_function_of_a_wrapper_changes() {
    let macos = || paths("/tmp/abcde", "/private/tmp/abcde");
    let unchanged = |input: &str, text: &str, depth, paths: &Paths| {
        let mut data = text.as_bytes().to_vec();
        assert!(!accept_canonical(Path::new(input), &mut data, depth, paths));
        assert_eq!(data, text.as_bytes());
    };
    let file = "/x/wrapper/nix-support/utils.bash";
    // The source that new wrappers are made from, and a file elsewhere.
    unchanged("/x/hash-utils.bash", UTILS, 0, &macos());
    unchanged("/x/wrapper/share/utils.bash", UTILS, 2, &macos());
    unchanged(
        "/x/wrapper/share/nix-support/utils.bash",
        UTILS,
        3,
        &macos(),
    );
    unchanged(file, "skip() {\n    :\n}\n", 2, &macos());
    // Both spellings are the same, or the other can't go into a script.
    unchanged(file, UTILS, 2, &paths("/tmp/abcde", "/tmp/abcde"));
    unchanged(file, UTILS, 2, &paths("/tmp/abcde", "/a\"b/tmp/abcde"));
}

/// The copy in the store directory has the change where `/tmp` is a link, as on macOS.
#[test]
fn store_relocation_changes_the_wrapper() {
    let source = tempfile::tempdir().unwrap();
    let trees = sources(source.path());
    fs::create_dir(trees[1].1.join("nix-support")).unwrap();
    fs::write(trees[1].1.join("nix-support/utils.bash"), UTILS).unwrap();
    let store = store_dir();
    let report = relocate_store(&trees, store.path()).unwrap();
    let lib = store.path().join(&LIB["/nix/store/".len()..]);
    let copy = fs::read_to_string(lib.join("nix-support/utils.bash")).unwrap();
    let linked = store.path().canonicalize().unwrap() != store.path();
    assert_eq!(copy != UTILS, linked);
    assert_eq!(report.text_files_changed, 1 + usize::from(linked));
    let header = lib.canonicalize().unwrap().join("include");
    let text = store.path().to_str().unwrap();
    assert!(!refuses(&copy, text, header.to_str().unwrap()));
}
