//! `jdix self-update`: download, verify, and atomically replace the running `jdix` binary.
use super::update_check::is_newer;
use super::{Context, Error, Result};
use flate2::read::GzDecoder;
use jdix_flake::http::{self, Http};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{Cursor, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Stdio};
use tar::Archive;

const REPO_API: &str = "https://api.github.com/repos/jdx/jdix/releases";
const MAX_METADATA_BYTES: u64 = 1024 * 1024;
const MAX_CHECKSUMS_BYTES: u64 = 256 * 1024;
const MAX_ARCHIVE_BYTES: u64 = 256 * 1024 * 1024;

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct Asset {
    name: String,
    browser_download_url: String,
}

pub fn run(ctx: &Context, version: Option<&str>, check: bool, yes: bool) -> Result<()> {
    let target = target(
        std::env::consts::OS,
        std::env::consts::ARCH,
        cfg!(target_env = "musl"),
    )?;
    let current = env!("CARGO_PKG_VERSION");
    let client = Http {
        offline: ctx.globals.offline,
        connect_timeout: ctx.config.connect_timeout,
        proxy: super::proxy(|name| std::env::var(name).ok()),
    };

    let release_url = match version {
        Some(ver) => {
            let tag = normalize_tag(ver)?;
            format!("{REPO_API}/tags/{tag}")
        }
        None => format!("{REPO_API}/latest"),
    };

    let release_body = client
        .send(
            &release_url,
            &[("Accept", "application/vnd.github+json")],
            None,
        )
        .map_err(|err| Error::msg(format!("failed to fetch release metadata: {err}")))?;
    let release_bytes = http::read_limited(release_body, MAX_METADATA_BYTES)
        .map_err(|err| Error::msg(format!("failed to read release metadata: {err}")))?;
    let release: Release = serde_json::from_slice(&release_bytes)
        .map_err(|err| Error::msg(format!("invalid release metadata JSON: {err}")))?;

    let target_version = release.tag_name.trim().trim_start_matches('v');
    if target_version.is_empty() {
        return Err(Error::msg("release metadata had an empty tag_name"));
    }

    if version.is_none() && !is_newer(target_version, current) {
        println!("jdix {current} is already up to date");
        return Ok(());
    }

    if check {
        println!("jdix {target_version} is available (current: {current})");
        return Ok(());
    }

    let archive_asset = find_archive_asset(&release.assets, target).ok_or_else(|| {
        Error::msg(format!(
            "release {} does not provide a binary archive for target '{target}'",
            release.tag_name
        ))
    })?;
    let checksums_asset = find_checksums_asset(&release.assets).ok_or_else(|| {
        Error::msg(format!(
            "release {} is missing SHA256SUMS; refusing unverified update",
            release.tag_name
        ))
    })?;

    let prompt_msg = format!("Update jdix from {current} to {target_version}?");
    if !super::prompter().confirm_destructive(&prompt_msg, yes, "jdix self-update")? {
        return Err(Error::msg(
            "cancelled; nothing was changed. Pass --yes to update without prompting",
        ));
    }

    let checksums_body = client
        .get(&checksums_asset.browser_download_url)
        .map_err(|err| Error::msg(format!("failed to download SHA256SUMS: {err}")))?;
    let checksums_bytes = http::read_limited(checksums_body, MAX_CHECKSUMS_BYTES)
        .map_err(|err| Error::msg(format!("failed to read SHA256SUMS: {err}")))?;
    let checksums_text = std::str::from_utf8(&checksums_bytes)
        .map_err(|_| Error::msg("SHA256SUMS is not valid UTF-8"))?;

    let expected_sha256 = lookup_sha256(checksums_text, &archive_asset.name).ok_or_else(|| {
        Error::msg(format!(
            "SHA256SUMS does not contain a checksum for '{}'; refusing unverified update",
            archive_asset.name
        ))
    })?;

    let archive_body = client
        .get(&archive_asset.browser_download_url)
        .map_err(|err| Error::msg(format!("failed to download {}: {err}", archive_asset.name)))?;
    let archive_bytes = http::read_limited(archive_body, MAX_ARCHIVE_BYTES)
        .map_err(|err| Error::msg(format!("failed to read {}: {err}", archive_asset.name)))?;

    verify_sha256(&archive_bytes, &expected_sha256, &archive_asset.name)?;

    let binary_bytes = extract_jdix_binary(&archive_bytes)?;
    let exe_path = std::env::current_exe()
        .map_err(|err| Error::msg(format!("cannot locate running jdix binary: {err}")))?;
    let exe_path = fs::canonicalize(&exe_path).unwrap_or(exe_path);

    replace_executable(&exe_path, &binary_bytes)?;
    println!("updated jdix to {target_version} ({})", exe_path.display());
    Ok(())
}

/// The release file of the same kind as this program. The one for glibc
/// doesn't start on a system without it, such as Alpine.
fn target(os: &str, arch: &str, musl: bool) -> Result<&'static str> {
    match (os, arch, musl) {
        ("linux", "x86_64", false) => Ok("x86_64-unknown-linux-gnu"),
        ("linux", "x86_64", true) => Ok("x86_64-unknown-linux-musl"),
        ("linux", "aarch64", false) => Ok("aarch64-unknown-linux-gnu"),
        ("linux", "aarch64", true) => Ok("aarch64-unknown-linux-musl"),
        ("macos", "x86_64", _) => Ok("x86_64-apple-darwin"),
        ("macos", "aarch64", _) => Ok("aarch64-apple-darwin"),
        (os, arch, _) => Err(Error::Unsupported(format!("self-update on {arch}-{os}"))),
    }
}

fn normalize_tag(version: &str) -> Result<String> {
    let trimmed = version.trim();
    if trimmed.is_empty()
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'+'))
    {
        return Err(Error::Usage(format!("invalid version '{version}'")));
    }
    if trimmed.starts_with('v') {
        Ok(trimmed.to_owned())
    } else {
        Ok(format!("v{trimmed}"))
    }
}

fn find_archive_asset<'a>(assets: &'a [Asset], target: &str) -> Option<&'a Asset> {
    assets.iter().find(|asset| {
        asset.name.starts_with("jdix-")
            && asset.name.contains(target)
            && asset.name.ends_with(".tar.gz")
    })
}

fn find_checksums_asset(assets: &[Asset]) -> Option<&Asset> {
    assets.iter().find(|asset| asset.name == "SHA256SUMS")
}

fn lookup_sha256(checksums: &str, filename: &str) -> Option<String> {
    for line in checksums.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.split_whitespace();
        let Some(digest) = parts.next() else {
            continue;
        };
        let Some(name) = parts.next() else {
            continue;
        };
        if digest.len() != 64 || !digest.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        // GNU sha256sum may prefix binary mode with `*` or path with `./`.
        let normalized = name.trim_start_matches('*').trim_start_matches("./");
        if normalized == filename {
            return Some(digest.to_ascii_lowercase());
        }
    }
    None
}

fn verify_sha256(bytes: &[u8], expected_hex: &str, name: &str) -> Result<()> {
    let actual = hex::encode(Sha256::digest(bytes));
    if actual != expected_hex.to_ascii_lowercase() {
        return Err(Error::msg(format!(
            "SHA-256 mismatch for '{name}': expected {expected_hex}, got {actual}"
        )));
    }
    Ok(())
}

fn extract_jdix_binary(archive_bytes: &[u8]) -> Result<Vec<u8>> {
    let decoder = GzDecoder::new(Cursor::new(archive_bytes));
    let mut archive = Archive::new(decoder);
    let entries = archive
        .entries()
        .map_err(|err| Error::msg(format!("invalid release archive: {err}")))?;
    for entry in entries {
        let mut entry = entry.map_err(|err| Error::msg(format!("invalid archive entry: {err}")))?;
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let path = entry
            .path()
            .map_err(|err| Error::msg(format!("invalid archive entry path: {err}")))?;
        if path.file_name().and_then(|n| n.to_str()) == Some("jdix") {
            let mut buf = Vec::new();
            entry
                .read_to_end(&mut buf)
                .map_err(|err| Error::msg(format!("reading jdix from archive: {err}")))?;
            if buf.is_empty() {
                return Err(Error::msg("extracted jdix binary is empty"));
            }
            return Ok(buf);
        }
    }
    Err(Error::msg(
        "release archive does not contain a 'jdix' binary",
    ))
}

/// Replace the program at `dest`, unless the new one doesn't start here.
fn replace_executable(dest: &Path, bytes: &[u8]) -> Result<()> {
    let parent = dest.parent().ok_or_else(|| {
        Error::msg(format!(
            "cannot determine parent directory for {}",
            dest.display()
        ))
    })?;
    let mut temp = tempfile::Builder::new()
        .prefix(".jdix-self-update-")
        .tempfile_in(parent)
        .map_err(|err| {
            Error::msg(format!(
                "cannot create temporary file in {}: {err}",
                parent.display()
            ))
        })?;
    temp.write_all(bytes)?;
    temp.as_file()
        .set_permissions(fs::Permissions::from_mode(0o755))?;
    temp.as_file().sync_all()?;
    // Linux runs no file that is open for writing.
    let temp = temp.into_temp_path();
    check_starts(&temp).map_err(|reason| {
        Error::msg(format!(
            "the downloaded jdix does not start on this system ({reason}); kept {}",
            dest.display()
        ))
    })?;
    temp.persist(dest)
        .map_err(|err| Error::msg(format!("cannot replace {}: {}", dest.display(), err.error)))?;
    Ok(())
}

fn check_starts(program: &Path) -> std::result::Result<(), String> {
    let output = Command::new(program)
        .arg("--version")
        .stdin(Stdio::null())
        .output()
        .map_err(|err| err.to_string())?;
    if output.status.success() {
        return Ok(());
    }
    // The dynamic loader names a missing library or version here.
    let stderr = String::from_utf8_lossy(&output.stderr);
    let reason = stderr.lines().next().unwrap_or_default().trim();
    Err(if reason.is_empty() {
        output.status.to_string()
    } else {
        format!("{}: {reason}", output.status)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::Compression;
    use flate2::write::GzEncoder;

    fn make_tar_gz(entry_name: &str, content: &[u8]) -> Vec<u8> {
        let mut gz = GzEncoder::new(Vec::new(), Compression::default());
        {
            let mut builder = tar::Builder::new(&mut gz);
            let mut header = tar::Header::new_gnu();
            header.set_size(content.len() as u64);
            header.set_mode(0o755);
            header.set_cksum();
            builder
                .append_data(&mut header, entry_name, content)
                .unwrap();
            builder.finish().unwrap();
        }
        gz.finish().unwrap()
    }

    #[test]
    fn checksum_lookup_and_verification_fail_closed() {
        let payload = b"fake-archive-bytes";
        let digest = hex::encode(Sha256::digest(payload));
        let sums = format!(
            "# comment\n{digest}  jdix-v0.1.0-x86_64-unknown-linux-gnu.tar.gz\n\
             deadbeef  invalid-short-hash.tar.gz\n\
             {digest} *./jdix-v0.1.0-aarch64-apple-darwin.tar.gz\n"
        );
        assert_eq!(
            lookup_sha256(&sums, "jdix-v0.1.0-x86_64-unknown-linux-gnu.tar.gz").as_deref(),
            Some(digest.as_str())
        );
        assert_eq!(
            lookup_sha256(&sums, "jdix-v0.1.0-aarch64-apple-darwin.tar.gz").as_deref(),
            Some(digest.as_str())
        );
        assert_eq!(lookup_sha256(&sums, "missing.tar.gz"), None);
        assert_eq!(lookup_sha256(&sums, "invalid-short-hash.tar.gz"), None);

        verify_sha256(payload, &digest, "test.tar.gz").unwrap();
        assert!(verify_sha256(b"tampered", &digest, "test.tar.gz").is_err());
    }

    /// Linux runs no file that is open for writing. A process that another test is just
    /// starting can still share the new program that way. So a test that replaces one runs
    /// in a process of its own: this runs the test `name` there, and is true in it.
    fn alone(name: &str) -> bool {
        const CHILD: &str = "JDIX_TEST_SELF_UPDATE_CHILD";
        if std::env::var_os(CHILD).is_some() {
            return true;
        }
        let (_, module) = module_path!().split_once("::").unwrap();
        let out = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &format!("{module}::{name}"), "--test-threads=1"])
            .env(CHILD, "1")
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&out.stdout);
        let passed = out.status.success() && said.contains("1 passed");
        assert!(passed, "{said}{}", String::from_utf8_lossy(&out.stderr));
        false
    }

    #[test]
    fn extracts_binary_and_replaces_executable_atomically() {
        if !alone("extracts_binary_and_replaces_executable_atomically") {
            return;
        }
        let archive = make_tar_gz("jdix-v0.1.0/bin/jdix", b"#!/bin/sh\necho new\n");
        let extracted = extract_jdix_binary(&archive).unwrap();
        assert_eq!(extracted, b"#!/bin/sh\necho new\n");

        let no_jdix = make_tar_gz("README.md", b"hello");
        assert!(extract_jdix_binary(&no_jdix).is_err());

        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("jdix");
        fs::write(&dest, b"old").unwrap();
        replace_executable(&dest, &extracted).unwrap();
        assert_eq!(fs::read(&dest).unwrap(), extracted);
        let mode = fs::metadata(&dest).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o755);
    }

    #[test]
    fn a_program_that_does_not_start_replaces_nothing() {
        if !alone("a_program_that_does_not_start_replaces_nothing") {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("jdix");
        fs::write(&dest, b"old").unwrap();
        for (program, reason) in [
            // As with a missing dynamic loader.
            ("#!/missing/loader\n", "No such file or directory"),
            (
                "#!/bin/sh\necho 'GLIBC_9.9 not found' >&2\nexit 1\n",
                "GLIBC_9.9 not found",
            ),
            ("#!/bin/sh\nexit 3\n", "3"),
        ] {
            let error = replace_executable(&dest, program.as_bytes())
                .unwrap_err()
                .to_string();
            assert!(error.contains("does not start"), "{error}");
            assert!(error.contains(reason), "{error}");
            assert_eq!(fs::read(&dest).unwrap(), b"old");
            assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
        }
    }

    #[test]
    fn an_update_keeps_the_kind_of_the_installed_program() {
        let assets: Vec<Asset> = [
            "aarch64-apple-darwin",
            "aarch64-unknown-linux-gnu",
            "aarch64-unknown-linux-musl",
            "x86_64-unknown-linux-gnu",
            "x86_64-unknown-linux-musl",
        ]
        .map(|target| Asset {
            name: format!("jdix-{target}.tar.gz"),
            browser_download_url: String::new(),
        })
        .into();
        for (os, arch, musl, expected) in [
            ("linux", "x86_64", false, "jdix-x86_64-unknown-linux-gnu"),
            ("linux", "x86_64", true, "jdix-x86_64-unknown-linux-musl"),
            ("linux", "aarch64", false, "jdix-aarch64-unknown-linux-gnu"),
            ("linux", "aarch64", true, "jdix-aarch64-unknown-linux-musl"),
            ("macos", "aarch64", false, "jdix-aarch64-apple-darwin"),
        ] {
            let asset = find_archive_asset(&assets, target(os, arch, musl).unwrap()).unwrap();
            assert_eq!(asset.name, format!("{expected}.tar.gz"));
        }
        assert!(target("freebsd", "x86_64", false).is_err());
    }

    #[test]
    fn normalizes_and_validates_version_tags() {
        assert_eq!(normalize_tag("0.1.0").unwrap(), "v0.1.0");
        assert_eq!(normalize_tag("v0.1.0").unwrap(), "v0.1.0");
        assert!(normalize_tag("").is_err());
        assert!(normalize_tag("../evil").is_err());
    }
}
