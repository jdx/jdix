#![doc = include_str!("../README.md")]
#![forbid(unsafe_code)]

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod group;
pub mod nix;

pub use mise_pkg_core::{
    Availability, PackageEnvironment, PackageRequest, Provider, Selection, select_group,
};

/// Return the relative binary cache metadata path for a store object.
///
/// Accepts a direct child of `/nix/store` with a 32-character Nix base32
/// hash and a nonempty name. This only derives a lookup key. Callers must
/// check the returned metadata against the full requested store path.
#[must_use]
pub fn narinfo_path(store_path: &str) -> Option<String> {
    const NIX_BASE32: &[u8] = b"0123456789abcdfghijklmnpqrsvwxyz";
    let (hash, name) = store_path.strip_prefix("/nix/store/")?.split_once('-')?;
    if hash.len() != 32 || !hash.bytes().all(|b| NIX_BASE32.contains(&b)) {
        return None;
    }
    if name.is_empty() || name.contains('/') || name.contains('\0') {
        return None;
    }
    Some(format!("{hash}.narinfo"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_malformed_keys_and_nested_paths() {
        for path in [
            "/tmp/m3y7hqmy20nd1ps6qy8410a326255bf0-jq",
            "/nix/store/short-jq",
            "/nix/store/e3y7hqmy20nd1ps6qy8410a326255bf0-jq",
            "/nix/store/m3y7hqmy20nd1ps6qy8410a326255bf0-",
            "/nix/store/m3y7hqmy20nd1ps6qy8410a326255bf0-jq/bin/jq",
        ] {
            assert_eq!(narinfo_path(path), None, "{path}");
        }
    }
}
