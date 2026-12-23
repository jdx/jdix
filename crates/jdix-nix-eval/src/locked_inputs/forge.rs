//! The path of a `github:`, `gitlab:` or `sourcehut:` URL.

use std::fmt;

/// The host of a forge that a URL without one names. None for another scheme.
pub fn forge_host(forge: &str) -> Option<&'static str> {
    match forge {
        "github" => Some("github.com"),
        "gitlab" => Some("gitlab.com"),
        "sourcehut" => Some("git.sr.ht"),
        _ => None,
    }
}

/// A forge URL names a host after `//` that is not the forge's own.
///
/// It does not have the text of the URL, because what looks like the host can be
/// a part of a password or token.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForeignHost {
    /// The scheme, such as `github`.
    pub forge: String,
}

impl fmt::Display for ForeignHost {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let forge = &self.forge;
        write!(f, "a host follows '//'; write '{forge}:OWNER/REPO'")?;
        match forge_host(forge) {
            Some(host) => write!(f, ", or use the host '{host}'"),
            None => Ok(()),
        }
    }
}

impl std::error::Error for ForeignHost {}

/// The components of a forge URL's path, without its query, as Nix 2.36 reads it.
/// It ignores the empty ones, so `github:/OWNER/REPO` and `github:OWNER//REPO/` both
/// name `github:OWNER/REPO`. Percent-escapes stay as they are.
///
/// After `//` comes a host, which Nix ignores: `github://OWNER/REPO/REF` is
/// repository REF of REPO. Only no host and the forge's own are accepted, since
/// another one would name a source that is never used.
pub fn forge_path<'a>(forge: &str, path: &'a str) -> Result<Vec<&'a str>, ForeignHost> {
    let path = match path.strip_prefix("//") {
        None => path,
        Some(rest) => {
            let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
            if !host.is_empty() && forge_host(forge) != Some(host) {
                return Err(ForeignHost {
                    forge: forge.to_owned(),
                });
            }
            path
        }
    };
    Ok(path.split('/').filter(|part| !part.is_empty()).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_error_for_another_host_has_no_text_of_the_url() {
        for path in [
            "//SECRET/x@github.com/o/r",
            "//user:SECRET/x@github.com/o/r",
            "//SECRET@github.com/o/r",
            "//[SECRET::1]/o/r",
            "//SECRET",
        ] {
            let err = forge_path("github", path).unwrap_err();
            assert!(!format!("{err} {err:?}").contains("SECRET"), "{err:?}");
            assert_eq!(
                err.to_string(),
                "a host follows '//'; write 'github:OWNER/REPO', or use the host 'github.com'"
            );
        }
    }
}
