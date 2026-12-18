use mise_pkg_nix_build::{FetchedSources, FlakeSources, Request, SourceCache};
use sha2::{Digest, Sha256};
use std::io::{self, Write};
use std::process::{Command, Stdio};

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
    let archives = fetched.archives().unwrap();
    let archives = archives
        .iter()
        .map(|(label, nar)| (label.clone(), nar.as_ref()))
        .collect();
    let sources = FlakeSources::verify(LOCK, lock_sha256, &archives).unwrap();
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

// Two git nodes copied unchanged from real locks written by Nix: a shallow
// one (felix-andreas/ry) and one with a revCount (DLR-FT/a653rs-linux).
const GIT_LOCK: &str = r#"{
  "nodes": {
    "root": {
      "inputs": {
        "systems": "systems",
        "utils": "utils"
      }
    },
    "systems": {
      "locked": {
        "lastModified": 1681028828,
        "narHash": "sha256-Vy1rq5AaRuLzOxct8nz4T6wlgyUR7zLU309k9mBC768=",
        "rev": "da67096a3b9bf56a91d16901293e51ba5b49a27e",
        "shallow": true,
        "type": "git",
        "url": "https://github.com/nix-systems/default"
      },
      "original": {
        "shallow": true,
        "type": "git",
        "url": "https://github.com/nix-systems/default"
      }
    },
    "utils": {
      "locked": {
        "lastModified": 1710146030,
        "narHash": "sha256-SZ5L6eA7HJ/nmkzGG7/ISclqe6oZdOZTNoesiInkXPQ=",
        "ref": "refs/heads/main",
        "rev": "b1d9ab70662946ef0850d488da1c9019f3a9752a",
        "revCount": 92,
        "type": "git",
        "url": "https://github.com/numtide/flake-utils.git"
      },
      "original": {
        "type": "git",
        "url": "https://github.com/numtide/flake-utils.git"
      }
    }
  },
  "root": "root",
  "version": 7
}
"#;

// Sends GETs and POSTs with curl, HTTPS only, and no credentials.
fn curl_request(request: &Request<'_>) -> io::Result<io::Cursor<Vec<u8>>> {
    let mut command = Command::new("curl");
    command
        .args(["--silent", "--show-error", "--fail", "--location"])
        .args(["--proto", "=https", "--proto-redir", "=https"])
        .args(["--max-time", "120", "--netrc-file", "/dev/null"])
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (name, value) in request.headers {
        command.arg("--header").arg(format!("{name}: {value}"));
    }
    if request.body.is_some() {
        command.args(["--data-binary", "@-"]);
    }
    command.arg("--").arg(request.url);
    let mut child = command.spawn()?;
    let mut stdin = child.stdin.take().expect("piped stdin");
    stdin.write_all(request.body.unwrap_or_default())?;
    drop(stdin);
    let output = child.wait_with_output()?;
    if !output.status.success() {
        return Err(io::Error::other(
            String::from_utf8_lossy(&output.stderr).into_owned(),
        ));
    }
    Ok(io::Cursor::new(output.stdout))
}

struct NoCache;

impl SourceCache for NoCache {
    fn open(&self, _: &str) -> io::Result<Option<Box<dyn io::Read + '_>>> {
        Ok(None)
    }

    fn store(&self, _: &str, _: &[u8]) -> io::Result<()> {
        Ok(())
    }
}

#[test]
#[ignore = "fetches from github.com over git smart HTTP"]
fn real_git_inputs_match_published_nar_hashes() {
    let lock_sha256 = Sha256::digest(GIT_LOCK).into();
    let fetched =
        FetchedSources::fetch_with(GIT_LOCK, lock_sha256, &NoCache, curl_request).unwrap();
    assert_eq!(fetched.downloads(), 2);
    let utils = fetched.git_source_info("utils").unwrap();
    assert_eq!(
        (utils.last_modified, utils.rev_count),
        (Some(1710146030), Some(92))
    );
    let systems = fetched.git_source_info("systems").unwrap();
    assert!(systems.shallow && systems.rev_count.is_none());
    // The same tree as the github archive pinned in LOCK.
    assert!(
        fetched
            .nar("systems")
            .unwrap()
            .unwrap()
            .windows(11)
            .any(|w| w == b"default.nix")
    );
}
