//! A changed image whose signature is plain ad hoc is signed in place,
//! without codesign: its code pages are hashed again. The result is what
//! codesign makes for the same flags, codesign's strict verification
//! accepts it, and it runs.
use super::{StoreObject, existing::check_reuse, fs, input, private, relocate};
use crate::binary::{self, adhoc};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

const MARKER: &str = "/nix/store/eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee-marker/share";

/// MARKER rewritten at the same length, as relocation does.
fn relocated() -> String {
    MARKER.replace("/nix/store/", "/opt/store/")
}

/// Compile a program printing MARKER into `dir/name`, with `cc` arguments.
pub(super) fn build(dir: &Path, name: &str, args: &[&str]) -> PathBuf {
    fs::create_dir_all(dir).unwrap();
    let source = dir.join("main.c");
    fs::write(
        &source,
        format!("#include <stdio.h>\nint main(void) {{ puts(\"{MARKER}\"); return 0; }}\n"),
    )
    .unwrap();
    let image = dir.join(name);
    // ld64 signs arm64 images by default and x86_64 ones only when asked.
    let built = Command::new("/usr/bin/cc")
        .args(args)
        .arg("-Wl,-adhoc_codesign")
        .arg(&source)
        .arg("-o")
        .arg(&image)
        .status()
        .unwrap();
    assert!(built.success());
    fs::remove_file(source).unwrap();
    image
}

fn codesign(path: &Path, args: &[&str]) -> std::process::Output {
    Command::new("/usr/bin/codesign")
        .args(args)
        .arg(path)
        .output()
        .unwrap()
}

/// Rewrite MARKER in every slice.
fn rewrite(bytes: &mut [u8]) {
    let found: Vec<usize> = memchr::memmem::find_iter(bytes, MARKER.as_bytes()).collect();
    assert!(!found.is_empty());
    for at in found {
        bytes[at..at + MARKER.len()].copy_from_slice(relocated().as_bytes());
    }
}

fn write(dir: &Path, name: &str, bytes: &[u8]) -> PathBuf {
    fs::create_dir_all(dir).unwrap();
    let path = dir.join(name);
    fs::write(&path, bytes).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}

/// codesign's description of the signature, without the path.
fn describe(path: &Path) -> String {
    let output = codesign(path, &["-dvvv"]);
    assert!(output.status.success());
    String::from_utf8(output.stderr)
        .unwrap()
        .lines()
        .filter(|line| !line.starts_with("Executable="))
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn signs_as_codesign_does_and_runs() {
    let dir = tempfile::tempdir().unwrap();
    let entitlements = dir.path().join("entitlements.plist");
    fs::write(
        &entitlements,
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict><key>com.apple.security.get-task-allow</key><true/></dict></plist>
"#,
    )
    .unwrap();
    let entitlements = entitlements.to_str().unwrap();
    let universal: &[&str] = &["-arch", "arm64", "-arch", "x86_64"];
    // How the image is built and then signed: as the linker signs it, or
    // by codesign with these arguments.
    type Case<'a> = (&'a str, &'a [&'a str], Option<&'a [&'a str]>);
    let cases: [Case; 5] = [
        ("linker-signed", &[], None),
        ("ad hoc", &[], Some(&["-s", "-"])),
        (
            "entitlements",
            &[],
            Some(&["-s", "-", "--entitlements", entitlements]),
        ),
        ("hardened runtime", &[], Some(&["-s", "-", "-o", "runtime"])),
        ("universal", universal, Some(&["-s", "-"])),
    ];
    for (case, cc, sign) in cases {
        let root = dir.path().join(case);
        let image = build(&root.join("built"), "fixture", cc);
        if let Some(args) = sign {
            let signed = codesign(&image, &[&["-f"], args].concat());
            assert!(signed.status.success(), "{case}: {signed:?}");
        }
        let mut ours = fs::read(&image).unwrap();
        rewrite(&mut ours);
        let unsigned = ours.clone();
        assert!(adhoc::resign(&mut ours), "{case}");
        assert_eq!(ours.len(), unsigned.len(), "{case}");
        let path = write(&root.join("ours"), "fixture", &ours);
        let verified = codesign(
            &path,
            &["--verify", "--strict", "--all-architectures", "-vv"],
        );
        assert!(verified.status.success(), "{case}: {verified:?}");
        let ran = Command::new(&path).output().unwrap();
        assert!(ran.status.success(), "{case}: {ran:?}");
        assert_eq!(
            String::from_utf8(ran.stdout).unwrap().trim(),
            relocated(),
            "{case}"
        );
        // codesign signing the same rewritten image with the same flags
        // writes the same bytes, so the same CDHash.
        match sign {
            Some(args) => {
                let theirs = write(&root.join("theirs"), "fixture", &unsigned);
                let signed = codesign(&theirs, &[&["-f"], args].concat());
                assert!(signed.status.success(), "{case}: {signed:?}");
                assert_eq!(describe(&theirs), describe(&path), "{case}");
                assert!(fs::read(&theirs).unwrap() == ours, "{case}");
            }
            None => assert!(
                describe(&path).contains("flags=0x20002(adhoc,linker-signed)"),
                "{case}"
            ),
        }
    }
}

#[test]
fn relocation_signs_in_place_and_reuse_needs_no_codesign() {
    let objects: [StoreObject; 2] = ['5', '6'].map(|id| StoreObject {
        store_path: format!("/nix/store/{}-signed", id.to_string().repeat(32)),
        nar_hash: format!("sha256:{}", "0".repeat(52)),
    });
    let [program, library] = &objects;
    let source = private();
    let rpath = format!("-Wl,-rpath,{}/lib", library.store_path);
    let image = build(&source.path().join("build"), "image", &[&rpath]);
    let tree = input(source.path(), program);
    for path in ["bin/tool", "libexec/helper", "lib/deep/a/b/image"] {
        let path = tree.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::copy(&image, path).unwrap();
    }
    fs::remove_dir_all(source.path().join("build")).unwrap();
    fs::write(input(source.path(), library), b"inert").unwrap();
    let prefix = private();
    binary::CODESIGN_RUNS.set(0);
    let report = relocate(source.path(), prefix.path(), prefix.path(), &objects).unwrap();
    assert_eq!(report.macho_files_signed, 3);
    // One strict verification of all three, and no signing.
    assert_eq!(binary::CODESIGN_RUNS.get(), 1);
    report.verify_at(prefix.path()).unwrap();
    let tool = report.objects[0].path.join("bin/tool");
    assert!(describe(&tool).contains("flags=0x20002(adhoc,linker-signed)"));
    assert!(Command::new(&tool).status().unwrap().success());
    // Reuse signs the expected bytes in memory too.
    binary::CODESIGN_RUNS.set(0);
    let verified = crate::verify_relocated(source.path(), prefix.path(), &objects);
    check_reuse(prefix.path(), verified, &report);
    assert_eq!(binary::CODESIGN_RUNS.get(), 0);
}

#[test]
fn keeps_the_original_entitlements() {
    // An original whose entitlements name MARKER, but whose special slot
    // already hashes the relocated entitlements. Nothing authenticates
    // the hashes a source carries, so only a comparison with the original
    // catches relocation changing its entitlements.
    let dir = tempfile::tempdir().unwrap();
    let entitlements = dir.path().join("entitlements.plist");
    fs::write(
        &entitlements,
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict><key>com.example.path</key><string>{}</string></dict></plist>
"#,
            relocated()
        ),
    )
    .unwrap();
    let image = build(&dir.path().join("built"), "fixture", &[]);
    let args = [
        "-f",
        "-s",
        "-",
        "--entitlements",
        entitlements.to_str().unwrap(),
    ];
    assert!(codesign(&image, &args).status.success());
    let consistent = fs::read(&image).unwrap();
    // Undo the relocation in the code and in both entitlement blobs.
    let mut original = consistent.clone();
    let found: Vec<usize> = memchr::memmem::find_iter(&original, relocated().as_bytes()).collect();
    assert!(found.len() >= 2);
    for at in found {
        original[at..at + MARKER.len()].copy_from_slice(MARKER.as_bytes());
    }
    let input = write(&dir.path().join("input"), "fixture", &original);
    let mut data = original.clone();
    rewrite(&mut data);
    // The image alone signs: its hashes match what it carries.
    assert!(adhoc::resign(&mut data.clone()));
    // Against the original it does not, and codesign's output is then
    // checked against the original's entitlements as well.
    let before = data.clone();
    assert!(!binary::sign_in_place(&input, &mut data).unwrap());
    assert_eq!(data, before);
    let stage = tempfile::tempdir().unwrap();
    let output = write(&dir.path().join("output"), "fixture", &data);
    assert!(binary::sign(&input, &output, stage.path()).is_err());
    // An image whose entitlements relocation left alone signs in place.
    let mut same = consistent.clone();
    let input = write(&dir.path().join("same"), "fixture", &consistent);
    assert!(binary::sign_in_place(&input, &mut same).unwrap());
}

// An image codesign must sign is compared only once its group is signed.
// When a later sibling fails while the group is still being built, the
// staged image's own mismatch, earlier in walk order, is still the one
// reported.
#[test]
fn a_staged_mismatch_is_reported_before_a_later_one_in_its_group() {
    let objects: [StoreObject; 2] = ['7', '8'].map(|id| StoreObject {
        store_path: format!("/nix/store/{}-staged", id.to_string().repeat(32)),
        nar_hash: format!("sha256:{}", "0".repeat(52)),
    });
    let [program, library] = &objects;
    let source = private();
    let rpath = format!("-Wl,-rpath,{}/lib", library.store_path);
    let image = build(&source.path().join("build"), "image", &[&rpath]);
    let tree = input(source.path(), program);
    fs::create_dir_all(tree.join("bin")).unwrap();
    fs::copy(&image, tree.join("bin/a")).unwrap();
    std::os::unix::fs::symlink("a", tree.join("bin/c")).unwrap();
    fs::remove_dir_all(source.path().join("build")).unwrap();
    fs::write(input(source.path(), library), b"inert").unwrap();
    let prefix = private();
    let report = relocate(source.path(), prefix.path(), prefix.path(), &objects).unwrap();
    if !super::existing::supports_reuse(prefix.path()) {
        return;
    }
    let bin = report.objects[0].path.join("bin");
    let mode =
        |path: &Path, mode| fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    mode(&bin, 0o755);
    // The image keeps its size, with its last byte changed.
    let a = bin.join("a");
    mode(&a, 0o755);
    let mut bytes = fs::read(&a).unwrap();
    *bytes.last_mut().unwrap() ^= 1;
    fs::write(&a, &bytes).unwrap();
    mode(&a, 0o555);
    // The link, later in walk order, points elsewhere.
    fs::remove_file(bin.join("c")).unwrap();
    std::os::unix::fs::symlink("b", bin.join("c")).unwrap();
    mode(&bin, 0o555);
    binary::CODESIGN_RUNS.set(0);
    let _codesign = binary::force_codesign();
    let error = crate::verify_relocated(source.path(), prefix.path(), &objects).unwrap_err();
    assert!(error.to_string().ends_with("bin/a"), "{error}");
    assert!(binary::CODESIGN_RUNS.get() > 0, "the image was not staged");
}
