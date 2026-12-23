//! URLs with a marked secret, and a check that no error shows it.
use jdix_nix_build::BuildError;
use std::io::{self, Cursor};

/// `host/path` in URLs that no fetcher takes and in ones that it asks for.
pub fn urls(path: &str) -> Vec<String> {
    [
        format!("https://user:SECRET@{path}"),
        format!("https://SECRET@{path}"),
        format!("https://user:pa/SECRET@{path}"),
        format!("https://user%3ASECRET%40{path}"),
        // What is before the space or quote looks like a host.
        format!("https://user:12 SECRET@{path}"),
        format!("https://user:12'SECRET@{path}"),
        format!("https://user:12 SECRET?SECRET@{path}"),
        format!("http://user:SECRET@{path}"),
        format!("ftp://user:SECRET@{path}"),
        format!("https://{path}?private_token=SECRET"),
        format!("https://{path}?X-Amz-Signature=SECRET&x=1"),
    ]
    .into()
}

/// A transport that fails and quotes the URL, as some clients do.
pub fn refuse(url: &str) -> io::Result<Cursor<Vec<u8>>> {
    Err(io::Error::other(format!(
        "cannot GET {url}: HTTP status 403"
    )))
}

/// Check every text of `error`, also those of the errors in it.
pub fn check(error: &BuildError, url: &str) {
    let mut shown = format!("{error} {error:?} {error:#?}");
    let mut next = std::error::Error::source(error);
    while let Some(source) = next {
        shown += &format!(" {source} {source:?}");
        next = source.source();
    }
    assert!(!shown.contains("SECRET"), "{url}: {shown}");
}
