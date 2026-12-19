//! HTTPS through the system `curl`, run with argv only, never a shell.
//! jdix links no TLS stack: rustls brings ISC-licensed crypto, which the
//! workspace's license policy does not allow. Every download is checked
//! afterwards against a signature or a pinned hash by mise-pkg.
use std::fs::File;
use std::io::{self, Read, Write};
use std::process::{Command, Stdio};

#[derive(Clone, Debug)]
pub struct Http {
    pub offline: bool,
    pub connect_timeout: u64,
}

/// An HTTP status that was not a success.
#[derive(Debug)]
pub struct Status(pub u16);

impl std::fmt::Display for Status {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "HTTP status {}", self.0)
    }
}

impl std::error::Error for Status {}

/// Whether an error is a definite 404.
pub fn is_not_found(err: &io::Error) -> bool {
    err.get_ref()
        .and_then(|e| e.downcast_ref::<Status>())
        .is_some_and(|s| s.0 == 404)
}

impl Http {
    /// GET `url` and return the body. Non-2xx statuses are errors carrying [Status].
    pub fn get(&self, url: &str) -> io::Result<File> {
        self.send(url, &[], None)
    }

    pub fn send(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
    ) -> io::Result<File> {
        if self.offline {
            return Err(io::Error::other(format!(
                "cannot download '{url}' in offline mode"
            )));
        }
        if !url.starts_with("https://") {
            return Err(io::Error::other(format!("refusing non-HTTPS URL '{url}'")));
        }
        let out = tempfile::NamedTempFile::new()?;
        let mut cmd = Command::new("curl");
        // -q must come first: it stops curl from reading ~/.curlrc.
        cmd.args([
            "-q",
            "--silent",
            "--show-error",
            "--globoff",
            "--location",
            "--proto",
            "=https",
            "--proto-redir",
            "=https",
            "--max-redirs",
            "5",
            "--connect-timeout",
        ])
        .arg(self.connect_timeout.to_string())
        .arg("--output")
        .arg(out.path())
        .args(["--write-out", "%{http_code}"]);
        for (name, value) in headers {
            cmd.arg("--header").arg(format!("{name}: {value}"));
        }
        let mut body_file = None;
        if let Some(body) = body {
            let mut file = tempfile::NamedTempFile::new()?;
            file.write_all(body)?;
            file.flush()?;
            cmd.arg("--data-binary")
                .arg(format!("@{}", file.path().display()));
            body_file = Some(file);
        }
        cmd.arg("--").arg(url);
        let output = cmd
            .stdin(Stdio::null())
            .stderr(Stdio::piped())
            .output()
            .map_err(|err| {
                io::Error::new(
                    err.kind(),
                    format!("running curl to download '{url}': {err}"),
                )
            })?;
        drop(body_file);
        let status: u16 = String::from_utf8_lossy(&output.stdout)
            .trim()
            .parse()
            .unwrap_or(0);
        if !output.status.success() && status == 0 {
            return Err(io::Error::other(format!(
                "unable to download '{url}': {}",
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
        if !(200..300).contains(&status) {
            return Err(io::Error::other(Status(status)));
        }
        let file = out.reopen()?;
        Ok(file)
    }
}

/// Read a whole body with a limit.
pub fn read_limited(mut r: impl Read, limit: u64) -> io::Result<Vec<u8>> {
    let mut buf = Vec::new();
    r.by_ref().take(limit + 1).read_to_end(&mut buf)?;
    if buf.len() as u64 > limit {
        return Err(io::Error::other("response is too large"));
    }
    Ok(buf)
}
