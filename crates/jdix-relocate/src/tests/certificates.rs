use super::{Paths, Report, StoreObject, binary, jq, support};
use std::path::Path;

const PROFILE: &str = "/nix/var/nix/profiles/default/etc/ssl/certs/ca-bundle.crt";
const SYSTEM: &str = "/etc/ssl/cert.pem";

/// An image that names `base`, with `text` in its data.
fn image(base: &str, text: &[u8]) -> Vec<u8> {
    let mut bytes = support::macho(&format!("{base}/lib/libjq.dylib"), &format!("{base}/lib"));
    bytes.extend(text);
    bytes
}

/// What of `text` is left in an image that is relocated.
fn relocated(objects: &[StoreObject], text: &[u8]) -> Vec<u8> {
    let paths = Paths::new(Path::new("/Users/test/.p"), objects).unwrap();
    let source = &objects[0].store_path;
    let mut bytes = image(source, text);
    let before = bytes.len();
    assert!(binary::rewrite(&mut bytes, &paths, &mut Report::default()).unwrap());
    assert_eq!(bytes.len(), before);
    let local = paths.by_source[source].to_str().unwrap();
    assert!(bytes.starts_with(&image(local, b"")));
    bytes.split_off(before - text.len())
}

/// `path` as C strings in a field as long as [PROFILE], among others.
fn strings(path: &str) -> Vec<u8> {
    let nuls = "\0".repeat(PROFILE.len() - path.len());
    let first = "/etc/ssl/certs/ca-certificates.crt";
    format!("\0SSL_CERT_FILE\0{first}\0{path}{nuls}\0next\0{path}{nuls}\0").into_bytes()
}

#[test]
fn openssl_on_macos_falls_back_to_the_file_of_the_system() {
    assert_eq!(relocated(&jq(), &strings(PROFILE)), strings(SYSTEM));
}

#[test]
fn only_a_whole_c_string_changes() {
    for text in [
        format!("\0{PROFILE}.old\0"),
        format!("\0file:{PROFILE}\0"),
        format!("\0{PROFILE}"),
        "\0/nix/var/nix/profiles/default/etc/ssl/certs\0".into(),
    ] {
        assert_eq!(relocated(&jq(), text.as_bytes()), text.as_bytes());
    }
}

#[test]
fn linux_programs_keep_the_path() {
    let objects = jq();
    let paths = Paths::new(Path::new("/home/test/.p"), &objects).unwrap();
    let base = &objects[0].store_path;
    let mut bytes = support::elf(&format!("{base}/lib/ld.so"), &format!("{base}/lib"));
    bytes.extend(strings(PROFILE));
    binary::rewrite(&mut bytes, &paths, &mut Report::default()).unwrap();
    assert!(bytes.ends_with(&strings(PROFILE)));
}

// The outputs of a build go to other machines and into other builds.
#[test]
fn a_build_sees_the_original_path() {
    let objects = jq();
    let paths = Paths::store(Path::new("/tmp/abcde"), &objects).unwrap();
    let mut bytes = image(&objects[0].store_path, &strings(PROFILE));
    assert!(binary::rewrite(&mut bytes, &paths, &mut Report::default()).unwrap());
    assert!(bytes.ends_with(&strings(PROFILE)));
}
