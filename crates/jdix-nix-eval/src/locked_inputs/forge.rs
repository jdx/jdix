//! The path of a `github:`, `gitlab:` or `sourcehut:` URL.

/// The host of a forge that a URL without one names. None for another scheme.
pub fn forge_host(forge: &str) -> Option<&'static str> {
    match forge {
        "github" => Some("github.com"),
        "gitlab" => Some("gitlab.com"),
        "sourcehut" => Some("git.sr.ht"),
        _ => None,
    }
}

/// The components of a forge URL's path, without its query, as Nix 2.36 reads it.
/// It ignores the empty ones, so `github:/OWNER/REPO` and `github:OWNER//REPO/` both
/// name `github:OWNER/REPO`. Percent-escapes stay as they are.
///
/// After `//` comes a host, which Nix ignores: `github://OWNER/REPO/REF` is
/// repository REF of REPO. Only no host and the forge's own are accepted, since
/// another one would name a source that is never used. The error is that host.
pub fn forge_path<'a>(forge: &str, path: &'a str) -> Result<Vec<&'a str>, &'a str> {
    let path = match path.strip_prefix("//") {
        None => path,
        Some(rest) => {
            let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
            if !host.is_empty() && forge_host(forge) != Some(host) {
                return Err(host);
            }
            path
        }
    };
    Ok(path.split('/').filter(|part| !part.is_empty()).collect())
}
