use mise_pkg_store::{Client, Error, Object};
use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::Path;

const ROOT: &str = "/nix/store/m3y7hqmy20nd1ps6qy8410a326255bf0-jq-1.8.2-bin";
const FIXTURES: &str = "tests/cache";

fn resolve(
    mut edit: impl FnMut(&str, &mut String) -> io::Result<()>,
) -> Result<Vec<Object>, Error> {
    let mut fetched = HashSet::new();
    Client::default().resolve(ROOT, |key| {
        assert!(fetched.insert(key.to_owned()), "repeated request for {key}");
        let mut text = fs::read_to_string(Path::new(FIXTURES).join(key))?;
        edit(key, &mut text)?;
        Ok(io::Cursor::new(text))
    })
}

#[test]
fn verifies_the_full_closure_including_self_references() {
    let objects = resolve(|_, _| Ok(())).unwrap();
    assert_eq!(objects.len(), 7);
    assert_eq!(objects[0].store_path, ROOT);
    assert_eq!(objects[0].nar_size, 35680);
    assert_eq!(
        objects[0].nar_hash,
        "sha256:1r821bamgkk0zcd0f2p4r2zh3qwrk7xxq49k5gg1lfvss8crmam6"
    );
    assert_eq!(
        objects
            .iter()
            .filter(|o| o.references.contains(&o.store_path))
            .count(),
        6
    );
    for reference in objects.iter().flat_map(|o| &o.references) {
        assert!(objects.iter().any(|o| &o.store_path == reference));
    }
}

#[test]
fn missing_transitive_reference_is_fatal() {
    let result = resolve(|key, _| {
        if key == "jp8ql2fnd61xhvb4vsfp0bqwrzf16qrp.narinfo" {
            return Err(io::ErrorKind::NotFound.into());
        }
        Ok(())
    });
    assert!(
        matches!(result, Err(Error::Fetch { source, .. }) if source.kind() == io::ErrorKind::NotFound)
    );
}

#[test]
fn rejects_tampered_transitive_signature_and_signed_fields() {
    for (before, after) in [
        ("Sig: cache.nixos.org-1:0+", "Sig: cache.nixos.org-1:A+"),
        ("NarSize: 372320", "NarSize: 372321"),
        ("References: jp8ql", "References: kp8ql"),
    ] {
        let result = resolve(|key, text| {
            if key == "q0lbdx5yv93a3md74kjhm0v2kljjii89.narinfo" {
                let changed = text.replace(before, after);
                assert_ne!(*text, changed);
                *text = changed;
            }
            Ok(())
        });
        let Err(Error::Metadata { path, reason }) = result else {
            panic!("expected signature rejection for {before}");
        };
        assert_eq!(
            path,
            "/nix/store/q0lbdx5yv93a3md74kjhm0v2kljjii89-libidn2-2.3.8"
        );
        assert!(reason.contains("signature"));
    }
}

#[test]
fn rejects_unsafe_transport_and_ambiguous_metadata() {
    for (before, after) in [
        ("URL: nar/", "URL: https://example.invalid/"),
        ("URL: nar/", "URL: nar/../"),
        ("Compression: zstd", "Compression: xz"),
        ("FileSize: 12569", "FileSize: 18446744073709551615"),
        ("NarSize: 35680", "NarSize: 35680\nNarSize: 35680"),
        ("jq-1.8.2-bin", "jq-1.8.2-bin2"),
    ] {
        let result = resolve(|_, text| {
            *text = text.replace(before, after);
            Ok(())
        });
        assert!(matches!(result, Err(Error::Metadata { .. })));
    }
    assert!(matches!(
        Client::default().resolve(ROOT, |_| Ok(io::repeat(b'x'))),
        Err(Error::Limit)
    ));
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
#[ignore = "set JQ_CACHE to a local cache containing the seven nar/ files"]
fn install_real_jq_without_running_it() {
    use std::os::unix::fs::PermissionsExt;
    fn writable(dir: &Path) {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_dir() {
                writable(&entry.path());
            }
        }
    }

    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join("store");
    let cache = std::env::var_os("JQ_CACHE").unwrap();
    let installed = Client::default()
        .install(ROOT, &store, |key| {
            let source = if key.starts_with("nar/") {
                Path::new(&cache)
            } else {
                Path::new(FIXTURES)
            };
            fs::File::open(source.join(key))
        })
        .unwrap();
    assert_eq!(installed.len(), 7);
    let exe = installed[0].path.join("bin/jq");
    assert_eq!(exe.metadata().unwrap().permissions().mode() & 0o777, 0o555);
    let again = Client::default()
        .install(ROOT, &store, |key| {
            fs::File::open(Path::new(FIXTURES).join(key))
        })
        .unwrap();
    assert_eq!(again, installed);
    writable(&store);
}
