use mise_pkg_index::{Flake, Manifest};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use tempfile::tempdir;

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/jq-1.8.2")
}

fn stage(dest: &Path, cache: &Path) -> std::process::Output {
    let (input, mut writer) = std::io::pipe().unwrap();
    writer.write_all(&[7; 32]).unwrap();
    drop(writer);
    Command::new(env!("CARGO_BIN_EXE_mise-pkg-catalog"))
        .arg("stage-install")
        .arg(dest)
        .args(["1", "100", "200"])
        .arg(cache)
        .arg(fixture().join("resolution.json"))
        .stdin(input)
        .output()
        .unwrap()
}

#[test]
fn stage_install_authenticates_and_selects_jq() {
    let fixture = fixture();
    let temp = tempdir().unwrap();
    let dest = temp.path().join("staged");
    let output = stage(&dest, &fixture.join("cache"));
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let catalog = dest.join("catalog");
    let key: [u8; 32] = fs::read(dest.join("public.key"))
        .unwrap()
        .try_into()
        .unwrap();
    let manifest_bytes = fs::read(catalog.join("manifest.json")).unwrap();
    let signature: [u8; 64] = fs::read(catalog.join("manifest.sig"))
        .unwrap()
        .try_into()
        .unwrap();
    let manifest = Manifest::verify(&manifest_bytes, &signature, &key).unwrap();
    let digest = manifest.digest("jq", "x86_64-linux").unwrap();
    let shard_bytes = fs::read(catalog.join("shards").join(digest)).unwrap();
    let shard = manifest.open("jq", "x86_64-linux", &shard_bytes).unwrap();
    let record = shard
        .select_install("jq", ["absent", "1.8.2"], "bin")
        .unwrap()
        .unwrap();
    assert_eq!(record.resolution.tool, "jq");
    assert_eq!(record.resolution.version, "1.8.2");
    assert_eq!(record.resolution.system, "x86_64-linux");
    assert_eq!(record.resolution.attr, "jq");
    assert_eq!(record.resolution.output, "bin");
    assert_eq!(
        record.resolution.flake,
        Flake::Github {
            owner: "NixOS".into(),
            repo: "nixpkgs".into(),
            rev: "39ad350a0602fa0a58a544344e3e9187526ea45c".into(),
        }
    );
    assert_eq!(
        record.resolution.store_path,
        "/nix/store/m3y7hqmy20nd1ps6qy8410a326255bf0-jq-1.8.2-bin"
    );
    let narinfo = fs::read(fixture.join("cache/m3y7hqmy20nd1ps6qy8410a326255bf0.narinfo")).unwrap();
    assert!(record.matches_narinfo(&narinfo));
    assert!(!record.matches_narinfo(narinfo.strip_suffix(b"\n").unwrap()));
    assert_eq!(
        record.narinfo_sha256,
        "a5eb58bdb04e11ea5282252fa870c658e968b069d8ba739f8f12af201499f292"
    );
    assert_eq!(record.max_prefix_bytes, 50);

    let mut corrupted = shard_bytes;
    corrupted[0] ^= 1;
    assert!(manifest.open("jq", "x86_64-linux", &corrupted).is_err());
}

fn copy_cache(dest: &Path) {
    for entry in fs::read_dir(fixture().join("cache")).unwrap() {
        let entry = entry.unwrap();
        fs::copy(entry.path(), dest.join(entry.file_name())).unwrap();
    }
}

#[test]
fn reject_invalid_transitive_metadata_before_staging() {
    let tmp = tempdir().unwrap();
    let dest = tmp.path().join("output");
    copy_cache(tmp.path());
    let dep = tmp.path().join("042fq58lpkzcshky0g3ccyaw49q067q7.narinfo");
    let bytes = fs::read_to_string(&dep).unwrap();
    let corrupt = bytes.replace("NarSize: ", "NarSize: 1");
    assert_ne!(bytes, corrupt);
    fs::write(&dep, corrupt).unwrap();
    assert!(!stage(&dest, tmp.path()).status.success());
    assert!(!dest.exists());
    fs::remove_file(dep).unwrap();
    assert!(!stage(&dest, tmp.path()).status.success());
    assert!(!dest.exists());
}

#[test]
fn preflight_rejects_a_valid_but_different_transport_record() {
    let tmp = tempdir().unwrap();
    let dest = tmp.path().join("output");
    copy_cache(tmp.path());
    let root = tmp.path().join("m3y7hqmy20nd1ps6qy8410a326255bf0.narinfo");
    let bytes = fs::read_to_string(&root).unwrap();
    fs::write(root, bytes.replace("FileSize: 12569", "FileSize: 12570")).unwrap();
    let staged = stage(&dest, tmp.path());
    assert!(staged.status.success());

    let preflight = |cache: &Path| {
        Command::new(env!("CARGO_BIN_EXE_mise-pkg-catalog"))
            .arg("verify-install")
            .arg(dest.join("catalog"))
            .arg(dest.join("public.key"))
            .args(["150", "new"])
            .arg(cache)
            .arg(fixture().join("resolution.json"))
            .output()
            .unwrap()
    };
    let matching = preflight(tmp.path());
    assert!(matching.status.success());
    assert_eq!(matching.stdout, staged.stdout);
    let serving = preflight(&fixture().join("cache"));
    assert!(!serving.status.success());
    assert!(serving.stdout.is_empty());
    assert!(String::from_utf8_lossy(&serving.stderr).contains("catalog differs"));
}
