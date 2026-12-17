use mise_pkg_nix_build::{FetchedSources, FlakeSources};
use sha2::{Digest, Sha256};
use std::io;
use std::process::Command;

// The flake-utils and systems nodes of a real lock written by Nix, with its
// large nixpkgs input removed. Both pins are unchanged.
const LOCK: &str = r#"{
  "nodes": {
    "flake-utils": {
      "inputs": {
        "systems": "systems"
      },
      "locked": {
        "lastModified": 1731533236,
        "narHash": "sha256-l0KFg5HjrsfsO/JpG+r7fRrqm12kzFHyUHqHCVpMMbI=",
        "owner": "numtide",
        "repo": "flake-utils",
        "rev": "11707dc2f618dd54ca8739b309ec4fc024de578b",
        "type": "github"
      },
      "original": {
        "owner": "numtide",
        "repo": "flake-utils",
        "type": "github"
      }
    },
    "root": {
      "inputs": {
        "flake-utils": "flake-utils"
      }
    },
    "systems": {
      "locked": {
        "lastModified": 1681028828,
        "narHash": "sha256-Vy1rq5AaRuLzOxct8nz4T6wlgyUR7zLU309k9mBC768=",
        "owner": "nix-systems",
        "repo": "default",
        "rev": "da67096a3b9bf56a91d16901293e51ba5b49a27e",
        "type": "github"
      },
      "original": {
        "owner": "nix-systems",
        "repo": "default",
        "type": "github"
      }
    }
  },
  "root": "root",
  "version": 7
}
"#;

// Downloads from github.com with curl, HTTPS only, and no credentials.
fn curl(url: &str) -> io::Result<io::Cursor<Vec<u8>>> {
    let output = Command::new("curl")
        .args(["--silent", "--show-error", "--fail", "--location"])
        .args([
            "--proto",
            "=https",
            "--proto-redir",
            "=https",
            "--max-time",
            "120",
        ])
        .args([
            "--max-filesize",
            "67108864",
            "--netrc-file",
            "/dev/null",
            "--",
        ])
        .arg(url)
        .env_clear()
        .output()?;
    if !output.status.success() {
        return Err(io::Error::other(
            String::from_utf8_lossy(&output.stderr).into_owned(),
        ));
    }
    Ok(io::Cursor::new(output.stdout))
}

#[test]
#[ignore = "downloads from github.com"]
fn real_github_inputs_match_published_nar_hashes() {
    let lock_sha256 = Sha256::digest(LOCK).into();
    let fetched = FetchedSources::fetch(LOCK, lock_sha256, curl).unwrap();
    assert_eq!(fetched.downloads(), 2);
    let sources = FlakeSources::verify(LOCK, lock_sha256, &fetched.archives()).unwrap();
    let utils = sources.source("flake-utils").unwrap();
    assert!(utils.flake_nix().unwrap().contains("systems"));
    assert!(
        sources
            .source("systems")
            .unwrap()
            .file("default.nix")
            .is_ok()
    );
}
