use super::*;
use mise_pkg_store::source::{LargeSource, nar_hash};
use std::io::{Cursor, Write};
use zip::{ZipWriter, write::SimpleFileOptions};

const MODULE: &str = "github.com/Example/Lib";
const VERSION: &str = "v1.2.3";
const FILE_API: &str = "github.com/!example/!lib/@v/v1.2.3";
const MOD: &[u8] = b"module github.com/Example/Lib\n";
const LIB: &[u8] = b"package lib\n";
const METADATA_MOD: &[u8] = b"module example.org/metadata\n";

// Independent Go h1 values for the synthetic fixture.
const SUM: &str = "\
github.com/Example/Lib v1.2.3 h1:SNaVG1s5Ps3hy6vfCDFMFAIcnnVngameNHa0NfJVb7U=
github.com/Example/Lib v1.2.3/go.mod h1:Tc1x7sPsCqbk8m9eah2e/HXvqnuWrQLvmBzytAmWb/w=
";
const METADATA_SUM: &str =
    "example.org/metadata v1.0.0/go.mod h1:pIABgBWF5LhLmIh/OkbRQEe9OP9AZMkf+uxcWiwwsaY=\n";

fn archive(name: &str, code: &[u8]) -> Vec<u8> {
    let mut archive = ZipWriter::new(Cursor::new(Vec::new()));
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
    archive
        .start_file(format!("{MODULE}@{VERSION}/{name}"), options)
        .unwrap();
    archive.write_all(code).unwrap();
    archive
        .start_file(format!("{MODULE}@{VERSION}/go.mod"), options)
        .unwrap();
    archive.write_all(MOD).unwrap();
    archive.finish().unwrap().into_inner()
}

#[test]
fn writes_an_exact_version_proxy_with_escaped_paths_and_verified_bodies() {
    let policy =
        PublicGoProxy::new([(MODULE, VERSION), ("example.org/metadata", "v1.0.0")]).unwrap();
    let zip = archive("lib.go", LIB);
    let mut requests = Vec::new();
    let proxy = policy
        .prepare_offline(
            &format!("{SUM}\n{METADATA_SUM}"),
            GoProxyLimits::default(),
            |url| {
                requests.push(url.to_owned());
                match url.strip_prefix(PROXY).unwrap() {
                    "github.com/!example/!lib/@v/v1.2.3.mod" => Ok(MOD),
                    "github.com/!example/!lib/@v/v1.2.3.zip" => Ok(zip.as_slice()),
                    "example.org/metadata/@v/v1.0.0.mod" => Ok(METADATA_MOD),
                    _ => panic!("unexpected request {url}"),
                }
            },
        )
        .unwrap();
    assert_eq!(requests.len(), 3);
    let files = LargeSource::verify(proxy.nar(), &nar_hash(proxy.nar())).unwrap();
    assert_eq!(files.file(&format!("{FILE_API}.mod")).unwrap(), MOD);
    assert_eq!(files.file(&format!("{FILE_API}.zip")).unwrap(), zip);
    assert_eq!(
        files.file(&format!("{FILE_API}.info")).unwrap(),
        br#"{"Version":"v1.2.3"}"#
    );
    assert_eq!(
        files.file("example.org/metadata/@v/v1.0.0.mod").unwrap(),
        METADATA_MOD
    );
    assert!(files.file("example.org/metadata/@v/v1.0.0.zip").is_err());
}

#[test]
fn validates_every_pin_and_approval_before_sending_requests() {
    let policy = PublicGoProxy::new([(MODULE, VERSION)]).unwrap();
    let never =
        |_: &str| -> io::Result<io::Empty> { panic!("lock must be rejected before fetching") };
    let malformed = format!("{SUM}{MODULE} {VERSION}/go.mod h1:invalid\n");
    assert!(matches!(
        policy.prepare_offline(&malformed, GoProxyLimits::default(), never),
        Err(BuildError::Invalid(reason)) if reason.contains("invalid go.sum")
    ));
    let private = METADATA_SUM.replace("example.org/metadata", "private.example/secret");
    assert!(matches!(
        policy.prepare_offline(&format!("{SUM}{private}"), GoProxyLimits::default(), never),
        Err(BuildError::Unsupported(reason)) if reason.contains("without host approval")
    ));
}

#[test]
fn rejects_modified_bodies_unsafe_zip_paths_and_excess_checksum_work() {
    let policy = PublicGoProxy::new([(MODULE, VERSION)]).unwrap();
    for (module_file, zip, limits, reason) in [
        (
            b"changed".as_slice(),
            archive("lib.go", LIB),
            GoProxyLimits::default(),
            "checksum mismatch",
        ),
        (
            MOD,
            archive("lib.go", b"package other\n"),
            GoProxyLimits::default(),
            "checksum mismatch",
        ),
        (
            MOD,
            archive("../lib.go", LIB),
            GoProxyLimits::default(),
            "invalid Go module ZIP path",
        ),
        (
            MOD,
            archive("lib.go", LIB),
            GoProxyLimits {
                zip_contents_bytes: 1,
                ..GoProxyLimits::default()
            },
            "aggregate checksum byte limit",
        ),
        (
            MOD,
            archive("lib.go", LIB),
            GoProxyLimits {
                nar_bytes: 24,
                ..GoProxyLimits::default()
            },
            "snapshot exceeds byte limit",
        ),
    ] {
        let result = policy.prepare_offline(SUM, limits, |url| {
            if url.ends_with(".mod") {
                Ok(module_file)
            } else {
                Ok(zip.as_slice())
            }
        });
        let message = result.unwrap_err().to_string();
        assert!(message.contains(reason), "{message}");
    }
}

#[test]
fn parses_single_element_module_paths() {
    // gomod2nix 6df2d275f3b204b528f41ae9679b30e08e183a70 go.sum line 81.
    let sum = METADATA_SUM.replace("example.org/metadata v1.0.0", "go.opencensus.io v0.22.5");
    let module = GoModule::new("go.opencensus.io", "v0.22.5").unwrap();
    let pins = PublicGoProxy::parse_pins(&format!("{SUM}{sum}"), |_| true).unwrap();
    assert!(pins[&module].module.is_some() && pins[&module].zip.is_none());
    let policy = PublicGoProxy::new([(MODULE, VERSION), ("go.opencensus.io", "v0.22.5")]).unwrap();
    assert!(policy.offline_pins(&format!("{SUM}{sum}")).is_ok());
}

#[test]
fn escaped_proxy_paths_are_checked_before_any_download() {
    for name in [
        format!("example.org/{}", "A".repeat(130)),
        format!("example.org/{}pkg", "x/".repeat(63)),
    ] {
        let prefix = METADATA_SUM.replace("example.org/metadata", &name);
        let policy = PublicGoProxy::new([(&*name, "v1.0.0"), (MODULE, VERSION)]).unwrap();
        let result = policy.prepare_offline::<io::Empty>(
            &format!("{SUM}{prefix}"),
            GoProxyLimits::default(),
            |_| panic!("invalid snapshot layout must fail before any request"),
        );
        assert!(
            matches!(result, Err(BuildError::Io(err)) if err.kind() == io::ErrorKind::InvalidData)
        );
    }
}

#[test]
fn zip_checksum_work_uses_the_expansion_budget() {
    let module = GoModule::new(MODULE, VERSION).unwrap();
    let bytes = archive("lib.go", LIB);
    let mut expanded = MOD.len() + LIB.len();
    let limits = TarballLimits {
        nar_bytes: 1,
        ..TarballLimits::default()
    };
    let digest = zip_hash(&module, &bytes, limits, &mut expanded).unwrap();
    assert_eq!(
        BASE64_STANDARD.encode(digest),
        "SNaVG1s5Ps3hy6vfCDFMFAIcnnVngameNHa0NfJVb7U="
    );
    assert_eq!(expanded, 0);
}

#[cfg(target_os = "linux")]
#[test]
fn reviewed_sum_checks_the_snapshot_before_parsing() {
    use crate::LocalFlake;
    use std::fs;
    use std::os::unix::fs::symlink;

    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    fs::write(root.join("flake.nix"), "{}").unwrap();
    let snapshot = || LocalFlake::snapshot(root, |_| true).unwrap();
    let file = root.join("go.sum");
    let text = format!("{SUM}{METADATA_SUM}{SUM}");
    let pin = Sha256::digest(text.as_bytes()).into();
    assert!(snapshot().reviewed_go_modules(pin).is_err());
    fs::write(root.join("other"), &text).unwrap();
    symlink("other", &file).unwrap();
    assert!(snapshot().reviewed_go_modules(pin).is_err());
    fs::remove_file(&file).unwrap();
    fs::write(&file, &text).unwrap();
    let approved = snapshot();
    fs::write(&file, text.replace('\n', "\r\n")).unwrap();
    assert!(snapshot().reviewed_go_modules(pin).is_err());
    assert_eq!(
        approved.reviewed_go_modules(pin).unwrap(),
        [
            "example.org/metadata@v1.0.0",
            "github.com/Example/Lib@v1.2.3"
        ]
    );
    for invalid in [b"private.invalid/secret bad token".as_slice(), b"\xff"] {
        fs::write(&file, invalid).unwrap();
        let current = snapshot();
        let error = current.reviewed_go_modules(pin).unwrap_err().to_string();
        assert!(error.contains("does not match"));
        let error = current
            .reviewed_go_modules(Sha256::digest(invalid).into())
            .unwrap_err()
            .to_string();
        assert!(!error.contains("private"));
        assert!(!error.contains("secret"));
    }
}
