//! Programs of the host that also run from another place. macOS kills a copied
//! platform binary at exec unless it is signed again, and an ad hoc signature
//! is part of the bytes, so the copy can move anywhere.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::Command;

pub(crate) fn signed_copy(source: &str) -> Vec<u8> {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("program");
    // Only the bytes belong in the fixture. Do not copy the host's
    // extended attributes or permissions into the signing input.
    fs::write(&path, as_arm64(fs::read(source).unwrap())).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    let output = Command::new("/usr/bin/codesign")
        .env_clear()
        .args(["--force", "--sign", "-", "--timestamp=none"])
        .args(["--identifier", "jdix-test"])
        .arg(&path)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "codesign {source} failed: {output:?}"
    );
    fs::read(path).unwrap()
}

/// The part for Apple Silicon of a host program, marked as plain arm64. The
/// host's own are arm64e, which macOS 15 runs only with Apple's signature.
/// Any other program stays as it is.
fn as_arm64(program: Vec<u8>) -> Vec<u8> {
    const CPU_ARM64: u32 = 0x0100_000c;
    let big = |at: usize| u32::from_be_bytes(program[at..at + 4].try_into().unwrap());
    // A universal file starts with a table: CPU, subtype, offset, size, alignment.
    let mut thin = match big(0) {
        0xcafe_babe if cfg!(target_arch = "aarch64") => (0..big(4) as usize)
            .map(|part| 8 + part * 20)
            .find(|&part| big(part) == CPU_ARM64)
            .map(|part| (big(part + 8) as usize, big(part + 12) as usize))
            .map(|(start, size)| program[start..start + size].to_vec())
            .unwrap_or(program),
        _ => program,
    };
    if thin[..8] == [0xcf, 0xfa, 0xed, 0xfe, 0x0c, 0, 0, 1] {
        thin[8..12].fill(0);
    }
    thin
}
